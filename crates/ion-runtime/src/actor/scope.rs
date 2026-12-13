use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ion_core::{CommitPlan, Entry, JournalError, OccurrenceId, SessionId, ToolStatus, TurnId};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    CloseMode, Disk, SessionActor,
    store::{Lease, Port},
    work,
};
use crate::{
    CatalogHandle, ChildOutcome, ChildSession, PreToolCall, RuntimeError, RuntimeProfile,
    ToolContext, ToolError, ToolOutput,
};

const CHILD_PREFIX: &str = "child-";

impl ChildSession {
    /// Recognizes generated filenames for session listings, not proof of parentage.
    pub fn is_journal_path(path: &Path) -> bool {
        let Some((parent, id)) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|name| name.strip_prefix(CHILD_PREFIX))
            .and_then(|name| name.strip_suffix(".db"))
            .and_then(|name| name.split_once('-'))
        else {
            return false;
        };
        parent.len() == 64
            && parent.bytes().all(|b| b.is_ascii_hexdigit())
            && id.len() == 36
            && Uuid::parse_str(id).is_ok()
    }
}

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
        let mut state = self
            .state
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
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

    pub(super) async fn join(&self) {
        {
            let mut state = self
                .state
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            state.closed = true;
            if state.active == 0 {
                return;
            }
        }
        self.state.idle.notified().await;
    }
}

impl Drop for EffectGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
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
    pub(super) tracker: EffectTracker,
    pub(super) port: Port,
    pub(super) profile: Arc<RuntimeProfile>,
    pub(super) catalog: CatalogHandle,
    pub(super) context: Option<Arc<ion_wire::ModelContext>>,
    pub(super) path: Option<PathBuf>,
    pub(super) session: SessionId,
    pub(super) children: Arc<Semaphore>,
    pub(super) session_depth: u8,
    pub(super) tool_depth: u8,
    pub(super) turn: TurnId,
    pub(super) generation: u64,
    pub(super) occ: OccurrenceId,
    pub(super) cancel: CancellationToken,
    pub(super) budget: Arc<Mutex<usize>>,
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

    pub(crate) fn capture_limit(&self) -> usize {
        self.port.capture_limit
    }

    pub(crate) fn catalog(&self) -> &CatalogHandle {
        &self.catalog
    }

    pub(crate) fn nested(&self, name: &str) -> bool {
        self.context.as_ref().is_some_and(|c| c.is_nested(name))
    }

    pub(crate) fn profile(&self) -> &RuntimeProfile {
        &self.profile
    }

    pub(crate) async fn invoke(&self, name: String, args: Value) -> Result<ToolOutput, ToolError> {
        if name == "compact" {
            return Err(ToolError::InvalidArgs(
                "compact must be called directly by the model".into(),
            ));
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
                (n < 128).then_some(n + 1)
            })
            .map_err(|_| ToolError::InvalidArgs("nested tool call limit reached".into()))?;
        let mut ctx = ToolContext::new(
            self.profile.cwd.clone(),
            self.cancel.child_token(),
            *self.budget.lock().unwrap_or_else(|err| err.into_inner()),
        );
        ctx.policy = self.profile.policy.clone();
        scope.cancel = ctx.cancel.clone();
        scope.calls = Arc::default();
        scope.tool_depth += 1;
        let task = tokio::spawn(async move {
            let _guard = guard;
            scope.invoke_owned(i as u16, ctx, name, args).await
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
        let args = work::authorize(
            &self.profile,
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
            .call(move |s| {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled.into());
                }
                let head = s.journal().head()?;
                let (_, records) = s.commit(CommitPlan {
                    expected_rev: head.rev,
                    entries: vec![entry],
                })?;
                let seq = records
                    .first()
                    .ok_or_else(|| {
                        JournalError::InvalidTransition("missing child intent record".into())
                    })?
                    .seq;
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
        let call = work::Call {
            generation,
            occ,
            call_id,
            tool,
            admission: work::Admission::Approved,
        };
        let mut done = work::run_scoped(self.profile.clone(), &call, args, turn, ctx).await;
        {
            let mut room = self.budget.lock().unwrap_or_else(|err| err.into_inner());
            let n = done.admit_images((*room).min(crate::TOOL_IMAGE_BYTES));
            work::bound(&mut done.out, room.saturating_sub(n));
            *room = room.saturating_sub(work::view_bytes(&done.out));
        }
        let raw = done.out.raw.take();
        let capture = done.out.capture.take();
        let complete = done.status != ToolStatus::Unknown && !done.out.raw_truncated;
        let status = done.status;
        let model_view = done.out.model_view.clone();
        let result = self
            .port
            .call(move |s| {
                let artifact = s.seal(raw, capture, complete)?;
                let head = s.journal().head()?;
                s.commit(CommitPlan {
                    expected_rev: head.rev,
                    entries: vec![Entry::ChildToolObserved {
                        turn,
                        occ,
                        status,
                        model_view,
                        artifact,
                    }],
                })?;
                Ok(())
            })
            .await;
        self.custody(result)?;
        if let Some(err) = done.cleanup {
            return Err(ToolError::Cleanup(err));
        }
        if status == ToolStatus::Unknown {
            return Err(ToolError::Unknown(done.out.model_view));
        }
        Ok(done.out)
    }

    fn custody<T>(&self, result: Result<T, RuntimeError>) -> Result<T, ToolError> {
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

    pub(crate) async fn child(&self, spec: ChildSession) -> Result<ChildOutcome, RuntimeError> {
        if self.session_depth >= MAX_DEPTH {
            return Err(RuntimeError::InvalidConfig(
                "child session depth limit reached".into(),
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled.into());
        }
        let mut profile = (*self.profile).clone();
        profile.restorer = None;
        profile.reserved.clear();
        let narrowed = if let Some(tools) = spec.tools {
            let subset = profile.tools.subset(tools)?;
            let narrowed = subset.specs().len() != profile.tools.specs().len();
            profile.tools = subset;
            narrowed
        } else {
            false
        };
        if narrowed || spec.cwd.is_some() {
            let path = spec
                .cwd
                .map_or_else(|| profile.cwd.clone(), |cwd| profile.cwd.join(cwd));
            profile = tokio::task::spawn_blocking(move || profile.with_cwd(path))
                .await
                .map_err(super::join_error)??;
        }
        if profile.policy.permissions != crate::HostPermissions::Unsandboxed
            && !profile.cwd.starts_with(&self.profile.cwd)
        {
            return Err(RuntimeError::InvalidConfig(
                "child workspace exceeds its parent policy".into(),
            ));
        }
        if let Some(prefix) = spec.system_prefix {
            profile.system.insert(0, prefix);
        }
        if let Some((provider, model)) = spec.model {
            if model.provider.0.is_empty() || model.model.0.is_empty() {
                return Err(RuntimeError::InvalidConfig("invalid child model".into()));
            }
            profile.provider = provider;
            profile.model = model;
        }
        let max = spec.max_steps.map(u64::from).unwrap_or(profile.max_steps);
        if max == 0 {
            return Err(RuntimeError::InvalidConfig(
                "child max_steps must be positive".into(),
            ));
        }
        profile.max_steps = max.min(profile.max_steps);
        let parent = self.path.as_ref().filter(|_| !spec.memory);
        let (id, create) = match spec.resume {
            Some(id) => {
                if parent.is_none() {
                    return Err(RuntimeError::InvalidConfig(
                        "child resume requires a persisted parent and child".into(),
                    ));
                }
                let id = Uuid::parse_str(&id)
                    .map_err(|_| RuntimeError::InvalidConfig("invalid child resume ID".into()))?;
                (id.to_string(), false)
            }
            None => (Uuid::now_v7().to_string(), true),
        };
        let path = parent.map(|path| {
            let parent = Sha256::digest(self.session.0.as_bytes());
            let path = path.with_file_name(format!("{CHILD_PREFIX}{parent:x}-{id}.db"));
            if create {
                Disk::New(path)
            } else {
                Disk::Existing(path)
            }
        });
        let children = self.children.clone();
        let permit = children.clone().try_acquire_owned().map_err(|_| {
            RuntimeError::InvalidConfig("active child session limit reached".into())
        })?;
        let guard = self.tracker.register()?;
        let cancel = self.cancel.child_token();
        let depth = self.session_depth + 1;
        let signal = cancel.clone();
        let task = tokio::spawn(async move {
            let _guard = guard;
            let _permit = permit;
            let child =
                SessionActor::open_scoped(Arc::new(profile), path, cancel, children, depth).await?;
            let journal = child.history_path().map(PathBuf::from);
            let result = tokio::select! {
                biased;
                () = signal.cancelled() => Err(ToolError::Cancelled.into()),
                result = async {
                    if !create && let Some(proof) = child.recovery().await? {
                        let turn = child.resume(proof, signal.clone()).await?
                            .ok_or(ion_core::MachineError::NoActiveTurn)?;
                        child.wait_task(turn).await?;
                    }
                    child.prompt(spec.prompt).await
                } => result,
            };
            let report = child.close_with(CloseMode::StopAndJoin).await?;
            if !report.cleanup_errors.is_empty() {
                return Err(ToolError::Cleanup(report.cleanup_errors.join(", ")).into());
            }
            Ok(ChildOutcome {
                child_id: id,
                summary: result?,
                journal,
            })
        });
        task.await.map_err(super::join_error)?
    }
}
