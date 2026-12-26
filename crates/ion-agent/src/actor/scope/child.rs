use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{MAX_DEPTH, Scope};
use crate::{
    ChildCompletion, ChildOutcome, ChildSession, CloseReport, Notice, Observer, RuntimeError,
    RuntimeProfile, SessionClient, ToolError, TurnOutcome,
    actor::{CloseMode, Disk, Progress, SessionActor, join_error},
};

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

fn finish_child<T>(
    result: Result<T, RuntimeError>,
    close: Result<CloseReport, RuntimeError>,
    record: impl FnOnce(String),
) -> Result<(T, CloseReport), RuntimeError> {
    let cleanup = match close {
        Ok(report) if report.cleanup_errors.is_empty() => {
            return result.map(|value| (value, report));
        }
        Ok(report) => {
            let message = report.cleanup_errors.join("; ");
            record(message.clone());
            // A task join already reports the same cleanup failures that
            // close collects for the entire child session.
            if matches!(&result, Err(RuntimeError::Tool(ToolError::Cleanup(err))) if *err == message)
            {
                return result.map(|value| (value, report));
            }
            ToolError::Cleanup(message).into()
        }
        Err(err) => {
            record(err.to_string());
            err
        }
    };
    finish(
        result.map(|value| (value, CloseReport::default())),
        Err(cleanup),
    )
}

pub(in crate::actor) fn finish<T>(
    result: Result<T, RuntimeError>,
    cleanup: Result<(), RuntimeError>,
) -> Result<T, RuntimeError> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(err)) => Err(err),
        (Err(primary), Err(cleanup)) => Err(RuntimeError::ChildCleanup {
            primary: Box::new(primary),
            cleanup: Box::new(cleanup),
        }),
    }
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
    let err = finish_child::<()>(
        Err(uncertain()),
        Ok(CloseReport {
            commands: Vec::new(),
            cleanup_errors: vec!["join failed".into()],
        }),
        |msg| assert_eq!(msg, "join failed"),
    )
    .unwrap_err();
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

    let err = finish_child::<()>(Err(ToolError::Cancelled.into()), Err(uncertain()), |msg| {
        assert!(msg.contains("lost ack"))
    })
    .unwrap_err();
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
    pub(crate) async fn child(
        &self,
        spec: ChildSession,
        progress: Option<Progress>,
    ) -> Result<ChildOutcome, RuntimeError> {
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
            profile.provider = route.provider;
            profile.model = route.model;
            profile.effort = route.effort;
            profile.compaction.context_window = route.context_window;
        }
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
        let cancel = self.cancel.child_token();
        let depth = self.session_depth + 1;
        let signal = cancel.clone();
        let task = tokio::spawn(async move {
            let (_permit, guard) = custody;
            let child = SessionActor::open_scoped(
                Arc::new(profile),
                path,
                Some(session),
                children_dir,
                cancel,
                children,
                depth,
                inheritance,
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
                    child.prompt(spec.prompt).await
                } => result,
            };
            if let Some(forward) = forward {
                forward.abort();
            }
            let close = child.close_with(CloseMode::StopAndJoin).await;
            // A cancelled caller may already have dropped the child future.
            // Record shutdown failures while the parent still owns this lease.
            // Once a persisted child journal opened, preserve its ID even on cancellation.
            let result = match result {
                Ok(summary) => Ok(ChildCompletion::Finished(summary)),
                Err(RuntimeError::Tool(ToolError::Cancelled)) if journal.is_some() => {
                    Ok(ChildCompletion::Cancelled)
                }
                Err(err) => Err(err),
            };
            let (completion, close) = finish_child(result, close, |err| guard.record_cleanup(err))?;
            Ok(ChildOutcome {
                child_id: id,
                completion,
                journal,
                close,
            })
        });
        task.await.map_err(join_error)?
    }
}
