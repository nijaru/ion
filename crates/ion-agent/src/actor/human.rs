//! The host owns the inbox. Tools only get a weak posting capability.
//! Each waiting future owns exactly one live registration, not a reusable grant.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use ion_session::{OccurrenceId, SessionId, TurnId};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    Approval, ApprovalRequest, HookError, HookFuture, PreToolCall, ToolContext, ToolError,
};

const CAP: usize = 64;
const NOTES: usize = 32;
const TEXT: usize = 4096;

#[derive(Debug)]
pub struct HumanRequest {
    pub id: Uuid,
    pub session: SessionId,
    pub cwd: PathBuf,
    pub turn: TurnId,
    pub kind: RequestKind,
}

#[derive(Debug)]
pub enum RequestKind {
    Question { at: OccurrenceId, text: String },
    Note { at: OccurrenceId, text: String },
    Approval { call: PreToolCall, reason: String },
}

#[derive(Debug)]
pub enum Decision {
    Answer(String),
    Decline,
    Dismiss,
    AllowOnce,
    Deny,
}

struct Entry {
    request: Arc<HumanRequest>,
    wait: Option<(CancellationToken, oneshot::Sender<Decision>)>,
}

#[derive(Default)]
struct State {
    entries: Mutex<Vec<Entry>>,
    changed: watch::Sender<()>,
}

impl State {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One trusted host can serve several runtimes. Dropping its last handle
/// releases blocked calls without authorizing them. Views need not own waits.
#[derive(Clone, Default)]
pub struct DecisionInbox(Arc<State>);

#[derive(Clone)]
pub struct Human(Weak<State>);

impl DecisionInbox {
    pub fn sender(&self) -> Human {
        Human(Arc::downgrade(&self.0))
    }

    /// Subscribe before reading the initial snapshot. Changes coalesce.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.0.changed.subscribe()
    }

    pub fn pending(&self) -> Vec<Arc<HumanRequest>> {
        self.0.lock().iter().map(|e| e.request.clone()).collect()
    }

    /// Delivery to this waiter only. Neither a committed result nor proof
    /// that an approved action passed the remaining checks and ran.
    pub fn respond(&self, id: Uuid, decision: Decision) -> Result<(), &'static str> {
        let mut entries = self.0.lock();
        let stale = "Request is no longer pending";
        let index = entries
            .iter()
            .position(|e| e.request.id == id)
            .ok_or(stale)?;
        match (&entries[index].request.kind, &decision) {
            (RequestKind::Note { .. }, Decision::Dismiss)
            | (RequestKind::Question { .. }, Decision::Decline)
            | (RequestKind::Approval { .. }, Decision::AllowOnce | Decision::Deny) => {}
            (RequestKind::Question { .. }, Decision::Answer(text)) if valid(text) => {}
            _ => return Err("Invalid decision for this request"),
        }
        let entry = entries.remove(index);
        drop(entries);
        self.0.changed.send_replace(());
        if let Some((cancel, tx)) = entry.wait {
            if cancel.is_cancelled() {
                return Err(stale);
            }
            tx.send(decision).map_err(|_| stale)?;
        }
        Ok(())
    }
}

fn valid(text: &str) -> bool {
    text.len() <= TEXT && !text.trim().is_empty()
}

struct Registration<'a> {
    state: &'a Weak<State>,
    id: Uuid,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut entries = state.lock();
            if let Some(index) = entries.iter().position(|e| e.request.id == self.id) {
                entries.remove(index);
                drop(entries);
                state.changed.send_replace(());
            }
        }
    }
}

impl Human {
    async fn post(
        &self,
        session: &SessionId,
        cwd: &Path,
        turn: TurnId,
        cancel: &CancellationToken,
        kind: RequestKind,
    ) -> Result<Option<Decision>, ToolError> {
        let id = Uuid::now_v7();
        let note = matches!(kind, RequestKind::Note { .. });
        let rx = {
            let state = self
                .0
                .upgrade()
                .ok_or_else(|| ToolError::Denied("No human inbox".into()))?;
            let mut entries = state.lock();
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if entries.len() >= CAP
                || (note && entries.iter().filter(|e| e.wait.is_none()).count() >= NOTES)
            {
                return Err(ToolError::Failed("Human inbox full".into()));
            }
            let (wait, rx) = if note {
                (None, None)
            } else {
                let (tx, rx) = oneshot::channel();
                (Some((cancel.clone(), tx)), Some(rx))
            };
            entries.push(Entry {
                request: Arc::new(HumanRequest {
                    id,
                    session: session.clone(),
                    cwd: cwd.into(),
                    turn,
                    kind,
                }),
                wait,
            });
            drop(entries);
            state.changed.send_replace(());
            rx
        };
        let Some(rx) = rx else { return Ok(None) };
        // Do not retain the inbox across this wait. Closing the host drops tx.
        let _registration = Registration { state: &self.0, id };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ToolError::Cancelled),
            result = rx => result.map(Some).map_err(|_| ToolError::Denied("Human inbox closed".into())),
        }
    }

    async fn send(
        &self,
        ctx: &ToolContext,
        text: String,
        note: bool,
    ) -> Result<Option<Decision>, ToolError> {
        let scope = ctx
            .scope
            .as_ref()
            .ok_or_else(|| ToolError::Denied("No active tool call".into()))?;
        // SDK children can inherit tools directly. Only the main session may
        // initiate human contact; policy approvals go through approve separately.
        if scope.session_depth != 0 {
            return Err(ToolError::Denied(
                "Report questions and updates to the parent agent".into(),
            ));
        }
        let _guard = scope.tracker.register()?;
        if !valid(&text) {
            return Err(ToolError::InvalidArgs(
                "Expected nonempty text up to 4096 bytes".into(),
            ));
        }
        let at = scope.occ;
        let kind = if note {
            RequestKind::Note { at, text }
        } else {
            RequestKind::Question { at, text }
        };
        self.post(
            &scope.session,
            scope.profile.cwd(),
            scope.turn,
            &scope.cancel,
            kind,
        )
        .await
    }

    /// None means the operator explicitly declined to answer.
    pub async fn ask(&self, ctx: &ToolContext, text: String) -> Result<Option<String>, ToolError> {
        match self.send(ctx, text, false).await? {
            Some(Decision::Answer(text)) => Ok(Some(text)),
            _ => Ok(None),
        }
    }

    pub async fn notify(&self, ctx: &ToolContext, text: String) -> Result<(), ToolError> {
        self.send(ctx, text, true).await.map(|_| ())
    }
}

impl Approval for Human {
    fn approve<'a>(&'a self, request: ApprovalRequest<'a>) -> HookFuture<'a, bool> {
        Box::pin(async move {
            let ApprovalRequest {
                call,
                session,
                cwd,
                reason,
                cancel,
            } = request;
            // Never seek approval for an abbreviated action.
            if !valid(reason)
                || call.tool.len() > 256
                || call.call_id.len() > TEXT
                || call.args.to_string().len() > 16 * 1024
            {
                return Err(HookError(
                    "Action too large or missing review reason".into(),
                ));
            }
            let kind = RequestKind::Approval {
                call: call.clone(),
                reason: reason.into(),
            };
            let reply = self
                .post(session, cwd, call.turn, cancel, kind)
                .await
                .map_err(|err| HookError(err.to_string()))?;
            Ok(matches!(reply, Some(Decision::AllowOnce)) && !cancel.is_cancelled())
        })
    }
}
