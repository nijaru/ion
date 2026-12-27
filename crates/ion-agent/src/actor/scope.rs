mod child;
pub(super) use child::Inheritance;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ion_session::{
    CommitOutcome, CommitPlan, Entry, JournalError, OccurrenceId, SessionId, ToolStatus, TurnId,
};
use serde_json::Value;
use tokio::sync::{Notify, Semaphore, watch};
use tokio_util::sync::CancellationToken;

use super::{
    execution,
    store::{Lease, Port},
};
use crate::{
    CatalogHandle, PreToolCall, RuntimeError, RuntimeProfile, ToolContext, ToolError, ToolOutput,
};

const MAX_DEPTH: u8 = 8;
pub(super) const MAX_ACTIVE_CHILDREN: usize = 16;

#[derive(Clone)]
pub struct EffectTracker {
    state: Arc<Tracker>,
    port: Port,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Tracker {
    state: Mutex<State>,
    idle: Notify,
}

#[derive(Default)]
struct State {
    closed: bool,
    active: usize,
    cleanup: Vec<String>,
}

impl Tracker {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }
}

pub struct EffectGuard {
    tracker: Arc<Tracker>,
    _lease: Lease,
}

impl EffectTracker {
    pub(super) fn new(port: Port, cancel: CancellationToken) -> Self {
        Self {
            state: Arc::default(),
            port,
            cancel,
        }
    }

    pub fn register(&self) -> Result<EffectGuard, ToolError> {
        let mut state = self.state.lock();
        if state.closed || self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let lease = self.port.retain().ok_or(ToolError::Cancelled)?;
        state.active += 1;
        Ok(EffectGuard {
            tracker: self.state.clone(),
            _lease: lease,
        })
    }

    pub(super) async fn join(&self) -> Vec<String> {
        {
            let mut state = self.state.lock();
            state.closed = true;
            if state.active == 0 {
                return std::mem::take(&mut state.cleanup);
            }
        }
        self.state.idle.notified().await;
        std::mem::take(&mut self.state.lock().cleanup)
    }
}

impl EffectGuard {
    // The waiter can leave or handle the error. Settlement still owns the
    // failure, so record it in the worker before releasing the guard.
    pub(crate) fn finish<T>(self, result: Result<T, ToolError>) -> Result<T, ToolError> {
        if let Err(ToolError::Cleanup(err)) = &result {
            self.record_cleanup(err.clone());
        }
        result
    }

    pub(super) fn record_cleanup(&self, message: String) {
        self.tracker.lock().cleanup.push(message);
    }
}

impl Drop for EffectGuard {
    fn drop(&mut self) {
        let mut state = self.tracker.lock();
        state.active -= 1;
        if state.closed && state.active == 0 {
            self.tracker.idle.notify_one();
        }
    }
}

tokio::task_local! {
    pub(crate) static EFFECT: Scope;
}

#[derive(Clone)]
pub(crate) struct Scope {
    pub(super) commands: super::commands::Commands,
    pub(super) model_bash: Option<String>,
    pub(super) tracker: EffectTracker,
    pub(super) port: Port,
    pub(super) profile: Arc<RuntimeProfile>,
    pub(super) catalog: CatalogHandle,
    pub(super) context: Option<Arc<ion_ai::ModelContext>>,
    pub(super) children_dir: Option<PathBuf>,
    pub(super) session: SessionId,
    pub(super) children: Arc<Semaphore>,
    pub(super) launches: tokio::sync::mpsc::UnboundedSender<super::delegation::Launch>,
    pub(super) roster: super::Roster,
    pub(super) address: Option<super::mail::Address>,
    pub(super) owner_cancel: CancellationToken,
    pub(super) operator: bool,
    pub(super) session_depth: u8,
    pub(super) tool_depth: u8,
    pub(super) turn: TurnId,
    pub(super) generation: u64,
    pub(super) occ: OccurrenceId,
    pub(super) cancel: CancellationToken,
    pub(super) budget: Arc<Mutex<usize>>,
    // All descendants share the root call’s admission budget, just like output bytes.
    pub(super) calls: Arc<AtomicUsize>,
    pub(super) terminal: watch::Sender<Option<RuntimeError>>,
}

impl std::fmt::Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field("turn", &self.turn)
            .field("occ", &self.occ)
            .finish_non_exhaustive()
    }
}

impl Scope {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(crate) fn tracker(&self) -> &EffectTracker {
        &self.tracker
    }

    pub(crate) fn delegations(&self) -> Result<Vec<crate::Delegation>, ToolError> {
        let _guard = self.tracker.register()?;
        Ok(self.roster.list())
    }

    pub(crate) fn capture_limit(&self) -> usize {
        self.port.capture_limit
    }

    pub(crate) fn catalog(&self) -> &CatalogHandle {
        &self.catalog
    }

    pub(crate) fn nested(&self, name: &str) -> bool {
        self.context.as_ref().is_some_and(|c| c.is_nested(name))
    }

    pub(crate) fn direct(&self, name: &str) -> bool {
        self.context
            .as_ref()
            .is_some_and(|c| !c.is_nested(name) && c.active_tools().any(|t| t.name == name))
    }

    pub(crate) fn profile(&self) -> &RuntimeProfile {
        &self.profile
    }

    pub(crate) async fn invoke(&self, name: String, args: Value) -> Result<ToolOutput, ToolError> {
        if self.profile.tools.direct_only(&name) {
            return Err(ToolError::InvalidArgs(format!(
                "{name} must be called directly by the model"
            )));
        }
        if self.tool_depth >= MAX_DEPTH {
            return Err(ToolError::InvalidArgs(
                "nested tool depth limit reached".into(),
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let guard = self.tracker.register()?;
        let mut scope = self.clone();
        let i = self
            .calls
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < ion_session::transcript::MAX_CHILDREN).then_some(n + 1)
            })
            .map_err(|_| ToolError::InvalidArgs("nested tool call limit reached".into()))?;
        let mut ctx = ToolContext::new(
            self.profile.cwd.clone(),
            self.cancel.child_token(),
            *self.budget.lock().unwrap_or_else(|err| err.into_inner()),
        );
        ctx.policy = self.profile.policy.clone();
        scope.cancel = ctx.cancel.clone();
        scope.tool_depth += 1;
        let task = tokio::spawn(async move {
            let result = scope.invoke_owned(i as u16, ctx, name, args).await;
            guard.finish(result)
        });
        task.await
            .map_err(|err| ToolError::Cleanup(err.to_string()))?
    }

    async fn invoke_owned(
        mut self,
        idx: u16,
        mut ctx: ToolContext,
        tool: String,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let call_id = format!("{}/{}/{idx}", self.occ.seq.0, self.occ.idx);
        let call = PreToolCall::new(
            self.turn,
            idx,
            call_id.clone(),
            Some(self.occ),
            tool.clone(),
            args,
        );
        let args = execution::authorize(
            &self.profile,
            &self.session,
            call,
            &ctx.cancel,
            crate::hook::ToolArgs::Fresh,
        )
        .await?;
        let replay = self
            .profile
            .tools
            .replay(&tool)
            .ok_or_else(|| ToolError::InvalidArgs("unknown tool".into()))?;
        let turn = self.turn;
        let generation = self.generation;
        let parent = self.occ;
        let entry = Entry::ChildToolIntent {
            turn,
            generation,
            parent,
            tool: tool.clone(),
            args: args.clone(),
            replay,
        };
        let cancel = ctx.cancel.clone();
        let result = self
            .port
            .commit(move |s| {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled.into());
                }
                let head = s.journal().head()?;
                let out = s.commit(CommitPlan::new(&head, vec![entry]))?;
                let seq = match out {
                    CommitOutcome::Applied(records) => records.first().map(|r| r.seq),
                    CommitOutcome::Existing(_) => None,
                }
                .ok_or_else(|| {
                    JournalError::InvalidTransition("missing child intent record".into())
                })?;
                Ok(OccurrenceId { seq, idx: 0 })
            })
            .await;
        let occ = self.custody(result)?;
        self.occ = occ;
        self.tracker = EffectTracker::new(self.port.clone(), self.cancel.clone());
        self.catalog = self
            .catalog
            .scoped(self.profile.tools.clone(), self.tracker.clone());
        ctx.scope = Some(self.clone());
        let call = execution::CallInfo {
            generation,
            occ,
            call_id,
            tool,
            admission: execution::Admission::Approved,
        };
        let mut done = execution::run_scoped(self.profile.clone(), &call, args, turn, ctx).await;
        {
            let mut room = self.budget.lock().unwrap_or_else(|err| err.into_inner());
            let out = &mut done.out;
            let attached = !out.images.is_empty();
            let (n, truncated) = crate::turn::Room::new(*room).admit(
                &mut done.status,
                &mut out.model_view,
                &mut out.images,
            );
            if attached && out.images.is_empty() {
                out.outcome = crate::ToolOutcome::Failure;
                out.truncated = true;
            }
            out.truncated |= truncated;
            *room = room.saturating_sub(n).saturating_sub(out.model_view.len());
        }
        let raw = done.out.raw.take();
        let capture = done.out.capture.take();
        let complete = done.status != ToolStatus::Unknown && !done.out.raw_truncated;
        let status = done.status;
        let model_view = done.out.model_view.clone();
        // The child observation owns these facts. Returning the same output
        // from a wrapper must not attribute a second publication to its parent.
        let evidence = std::mem::take(&mut done.out.evidence);
        let result = self
            .port
            .commit(move |s| {
                let artifact = s.seal(raw, capture, complete)?;
                let head = s.journal().head()?;
                s.commit(CommitPlan::new(
                    &head,
                    vec![Entry::ChildToolObserved {
                        turn,
                        occ,
                        status,
                        model_view,
                        evidence,
                        artifact,
                    }],
                ))?;
                Ok(())
            })
            .await;
        self.custody(result)?;
        if !done.cleanup.is_empty() {
            return Err(ToolError::Cleanup(done.cleanup.join("; ")));
        }
        if status == ToolStatus::Unknown {
            return Err(ToolError::Unknown(done.out.model_view));
        }
        Ok(done.out)
    }

    pub(super) fn custody<T>(&self, result: Result<T, RuntimeError>) -> Result<T, ToolError> {
        result.map_err(|err| {
            if matches!(
                err,
                RuntimeError::Journal(JournalError::CommitUncertain(_) | JournalError::Fenced)
            ) {
                self.terminal.send_if_modified(|slot| {
                    if slot.is_some() {
                        return false;
                    }
                    *slot = Some(err.clone());
                    true
                });
            }
            match err {
                RuntimeError::Tool(err) => err,
                err => ToolError::Cleanup(err.to_string()),
            }
        })
    }
}
