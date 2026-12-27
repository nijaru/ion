use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{MAX_DEPTH, Scope};
use crate::actor::delegation::{Delegation, Launch, Render};
use crate::{
    ChildCompletion, ChildOutcome, ChildSession, CloseReport, Notice, Observer, RuntimeError,
    RuntimeProfile, SessionClient, ToolError, TurnOutcome,
    actor::{CloseMode, Disk, Progress, SessionActor, join_error},
};
use tokio::sync::oneshot;

impl ChildSession {
    /// Dedicated directory under a root session's parent folder for delegated child journals.
    pub const CHILDREN_DIR: &str = ".ion-children";
}

fn ensure_child_dir(dir: &Path, create: bool) -> io::Result<()> {
    if create {
        match ion_session::sqlite::create_private_dir(dir) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "child session directory must not be a symlink or file",
        ))
    }
}

fn finish_child(
    child_id: String,
    journal: Option<PathBuf>,
    result: Result<ChildCompletion, RuntimeError>,
    close: Result<CloseReport, RuntimeError>,
) -> Result<ChildOutcome, RuntimeError> {
    let (source, close) = match (result, close) {
        (Ok(completion), Ok(close)) if close.cleanup_errors.is_empty() => {
            return Ok(ChildOutcome {
                child_id,
                journal,
                completion,
                close,
            });
        }
        (Err(err), Ok(close)) if close.cleanup_errors.is_empty() => (err, Some(close)),
        (result, Ok(close)) => {
            let message = close.cleanup_errors.join("; ");
            // Task join can already report the same cleanup as close.
            let primary = result.err().filter(|err| {
                !matches!(err, RuntimeError::Tool(ToolError::Cleanup(msg)) if *msg == message)
            });
            (
                RuntimeError::with_cleanup(primary, ToolError::Cleanup(message).into()),
                Some(close),
            )
        }
        (result, Err(err)) => (RuntimeError::with_cleanup(result.err(), err), None),
    };
    // Never attach a caller-supplied resume ID before open_scoped verified it.
    if let Some(journal) = journal {
        let failure = crate::SavedChildError {
            child_id,
            journal,
            source,
            close,
        };
        return Err(RuntimeError::SavedChild(Box::new(failure)));
    }
    Err(source)
}

pub(in crate::actor) struct Inheritance {
    parent: ion_session::SessionId,
    child: ion_session::SessionId,
    model: bool,
    cwd: bool,
    tools: bool,
}

impl Inheritance {
    pub(in crate::actor) fn restore(
        self,
        profile: &mut RuntimeProfile,
        saved: ion_session::sqlite::ReopenState,
    ) -> Result<(), RuntimeError> {
        if saved.head.session != self.child {
            return Err(RuntimeError::InvalidConfig(
                "child journal session ID does not match resume ID".into(),
            ));
        }
        if saved.delegation.as_ref().map(|d| &d.parent) != Some(&self.parent) {
            return Err(RuntimeError::InvalidConfig(
                "child journal does not belong to this parent session".into(),
            ));
        }
        if self.model
            && let Some(model) = saved.model
            && model != profile.model
        {
            return Err(RuntimeError::InvalidConfig(format!(
                "child last used {}/{}; specify model explicitly to resume",
                model.provider.0, model.model.0
            )));
        }
        if self.cwd
            && let Some(cwd) = saved.workspace
            && Path::new(&cwd) != profile.cwd()
        {
            return Err(RuntimeError::InvalidConfig(format!(
                "child last worked in {cwd}; specify cwd explicitly to resume"
            )));
        }
        // Names select current registrations, not historical implementations.
        // Recovery separately checks the entire unfinished turn's authority.
        if self.tools
            && let Some(previous) = saved.last_authority
        {
            profile.tools.retain_saved(&previous);
        }
        Ok(())
    }
}

async fn recover_child(
    child: &SessionClient,
    cancel: CancellationToken,
) -> Result<(), RuntimeError> {
    if let Some(proof) = child.recovery().await? {
        let run = child
            .resume(proof, cancel)
            .await?
            .ok_or(ion_session::MachineError::NoActiveTurn)?;
        let end = run.wait().await?;
        let reason = match end.outcome {
            TurnOutcome::Completed => return Ok(()),
            TurnOutcome::Failed(err) => err,
            TurnOutcome::Stopped => "stopped".into(),
            TurnOutcome::MaxTokens => "token limit reached".into(),
        };
        return Err(ToolError::Failed(format!(
            "child recovery ended before completion ({reason}); follow-up not submitted"
        ))
        .into());
    }
    Ok(())
}

#[test]
fn child_cleanup_keeps_both_typed_errors() {
    use ion_session::JournalError;
    let uncertain = || RuntimeError::Journal(JournalError::CommitUncertain("lost ack".into()));
    let err = finish_child(
        "saved".into(),
        Some("saved.db".into()),
        Err(uncertain()),
        Ok(CloseReport {
            commands: Vec::new(),
            cleanup_errors: vec!["join failed".into()],
        }),
    )
    .unwrap_err();
    let RuntimeError::SavedChild(failure) = err else {
        panic!()
    };
    assert!(failure.uncertain());
    assert_eq!(failure.close.unwrap().cleanup_errors, ["join failed"]);
    let err = failure.source;
    assert!(err.to_string().contains("lost ack"));
    assert!(err.to_string().contains("join failed"));
    let RuntimeError::ChildCleanup { primary, cleanup } = err else {
        panic!()
    };
    assert!(matches!(
        *primary,
        RuntimeError::Journal(JournalError::CommitUncertain(_))
    ));
    assert!(matches!(
        *cleanup,
        RuntimeError::Tool(ToolError::Cleanup(_))
    ));

    let err = finish_child(
        "saved".into(),
        Some("saved.db".into()),
        Err(ToolError::Cancelled.into()),
        Err(uncertain()),
    )
    .unwrap_err();
    let RuntimeError::SavedChild(failure) = err else {
        panic!()
    };
    assert!(failure.uncertain());
    assert!(failure.close.is_none());
    let err = failure.source;
    let RuntimeError::ChildCleanup { primary, cleanup } = err else {
        panic!()
    };
    assert!(matches!(*primary, RuntimeError::Tool(ToolError::Cancelled)));
    assert!(matches!(
        *cleanup,
        RuntimeError::Journal(JournalError::CommitUncertain(_))
    ));
}

fn format_progress(tail: &ion_session::LiveTail) -> Option<String> {
    if !tail.active_tools.is_empty() {
        let mut lines: Vec<&str> = tail
            .active_tools
            .iter()
            .take(3)
            .map(|t| t.label.as_str())
            .collect();
        if let [only] = tail.active_tools.as_slice()
            && let Some(last) = only.output.lines().rev().find(|l| !l.trim().is_empty())
        {
            lines.push(last);
        }
        return Some(lines.join("\n"));
    }
    let lines: Vec<&str> = tail
        .text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(3)
        .collect();
    if !lines.is_empty() {
        return Some(lines.into_iter().rev().collect::<Vec<_>>().join("\n"));
    }
    (!tail.reasoning.is_empty()).then(|| "Thinking…".into())
}

fn forward_progress(mut observer: Observer, progress: Progress) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(notice) = observer.recv().await {
            if let Notice::Live { tail, .. } = notice
                && let Some(preview) = format_progress(&tail)
            {
                progress.report(&preview);
            }
        }
    })
}

impl Scope {
    pub(crate) async fn launch_child(
        &self,
        spec: ChildSession,
        progress: Option<Progress>,
        render: Option<Render>,
    ) -> Result<Delegation, RuntimeError> {
        if render.is_some() && self.operator {
            return Err(RuntimeError::InvalidConfig(
                "background work requires a model turn".into(),
            ));
        }
        if self.session_depth >= MAX_DEPTH {
            return Err(RuntimeError::InvalidConfig(
                "child session depth limit reached".into(),
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled.into());
        }
        let children_dir = self.children_dir.as_ref().filter(|_| !spec.memory).cloned();
        let (id, create) = match spec.resume {
            Some(id) => {
                if children_dir.is_none() {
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
        let session = ion_session::SessionId(id.clone());
        let inheritance = (!create).then(|| Inheritance {
            parent: self.session.clone(),
            child: session.clone(),
            model: spec.model.is_none(),
            cwd: spec.cwd.is_none(),
            tools: spec.tools.is_none(),
        });
        let mut profile = (*self.profile).clone();
        profile.restorer = None;
        if let Some(ceiling) = spec.max_tools {
            profile.reserved.clear();
            profile.tools = profile.tools.subset(ceiling)?;
        }
        if let Some(tools) = spec.tools {
            profile.reserved.clear();
            profile.tools = profile.tools.subset(tools)?;
        }
        if let Some(prefix) = spec.system_prefix {
            profile.system.insert(0, prefix);
        }
        if let Some(route) = spec.model {
            if route.model.provider.0.is_empty() || route.model.model.0.is_empty() {
                return Err(RuntimeError::InvalidConfig("invalid child model".into()));
            }
            // Naming the live route explicitly must not reset a session override.
            if profile.model != route.model
                || profile.provider.execution_identity() != route.provider.execution_identity()
            {
                profile.effort = route.effort;
            }
            profile.provider = route.provider;
            profile.model = route.model;
            profile.compaction.context_window = route.context_window;
        }
        profile.effort = spec.effort.or(profile.effort);
        RuntimeProfile::validate_effort(profile.provider.as_ref(), &profile.model, profile.effort)?;
        let max = spec.max_steps.map(u64::from).unwrap_or(profile.max_steps);
        if max == 0 {
            return Err(RuntimeError::InvalidConfig(
                "child max_steps must be positive".into(),
            ));
        }
        profile.max_steps = max.min(profile.max_steps);
        let path = children_dir
            .as_ref()
            .map(|dir| {
                ensure_child_dir(dir, create)?;
                let path = dir.join(format!("{id}.db"));
                Ok::<_, io::Error>(if create {
                    Disk::NewChild {
                        path,
                        session: session.clone(),
                        delegation: ion_session::DelegationOrigin {
                            parent: self.session.clone(),
                            occurrence: self.occ,
                        },
                    }
                } else {
                    Disk::Existing(path)
                })
            })
            .transpose()?;
        let children = self.children.clone();
        let permit = children.clone().try_acquire_owned().map_err(|_| {
            RuntimeError::InvalidConfig("active child session limit reached".into())
        })?;
        let mut custody = (permit, self.tracker.register()?);
        // Dropping a JoinHandle cannot stop a blocking workspace loader.
        // Keep both the child slot and the parent's lease until it returns,
        // without starting a child if the caller abandons the wait.
        if let Some(cwd) = spec.cwd {
            (profile, custody) = tokio::task::spawn_blocking(move || {
                profile
                    .with_child_cwd(cwd)
                    .map(|profile| (profile, custody))
            })
            .await
            .map_err(join_error)??;
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled.into());
        }
        let cancel = if render.is_some() {
            self.owner_cancel.child_token()
        } else {
            self.cancel.child_token()
        };
        let depth = self.session_depth + 1;
        let signal = cancel.clone();
        let client = Arc::new(std::sync::OnceLock::new());
        let (joined, receipt) = tokio::sync::watch::channel(None);
        let handle = Delegation {
            joined: receipt,
            id: Uuid::now_v7(),
            session: session.clone(),
            label: spec.label.map(Arc::from),
            model: profile.model.clone(),
            background: render.is_some(),
            cancel: signal.clone(),
            client: client.clone(),
        };
        let address = self.address.as_ref().ok_or(RuntimeError::Closed)?;
        let group = address.group.clone();
        let origin = crate::actor::mail::Origin {
            run: handle.id,
            parent: address.run,
            blocking: render.is_none(),
        };
        let (permit, guard) = custody;
        let work = Box::pin(async move {
            let _permit = permit;
            let child = SessionActor::open_scoped(
                Arc::new(profile),
                path,
                Some(session),
                children_dir,
                cancel,
                children,
                depth,
                inheritance,
                group,
                Some(origin),
            )
            .await?;
            let journal = child.history_path().map(PathBuf::from);
            let forward = progress.map(|p| forward_progress(child.observe(), p));
            let result = tokio::select! {
                biased;
                () = signal.cancelled() => Err(ToolError::Cancelled.into()),
                result = async {
                    if !create {
                        recover_child(&child, signal.clone()).await?;
                    }
                    let _ = client.set(child.client());
                    child.prompt(spec.prompt).await
                } => result,
            };
            if let Some(forward) = forward {
                forward.abort();
            }
            let close = child.close_with(CloseMode::StopAndJoin).await;
            let result = match result {
                Ok(summary) => Ok(ChildCompletion::Finished(summary)),
                Err(RuntimeError::Tool(ToolError::Cancelled)) if journal.is_some() => {
                    Ok(ChildCompletion::Cancelled)
                }
                Err(err) => Err(err),
            };
            finish_child(id, journal, result, close)
        });
        let (accepted, rx) = oneshot::channel();
        self.launches
            .send(Launch {
                turn: self.turn,
                occ: self.occ,
                admission: self.cancel.clone(),
                handle,
                guard,
                work,
                render,
                accepted,
                joined,
            })
            .map_err(|_| ToolError::Cancelled)?;
        rx.await.map_err(|_| RuntimeError::Closed)?
    }
}
