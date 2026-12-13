use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{MAX_DEPTH, Scope};
use crate::{
    ChildOutcome, ChildSession, ModelRef, RuntimeError, Session, ToolError, TurnOutcome,
    actor::{CloseMode, Disk, SessionActor, join_error},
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

fn finish_child<T>(
    result: Result<T, RuntimeError>,
    close: Result<crate::CloseReport, RuntimeError>,
) -> Result<T, RuntimeError> {
    let cleanup = close.and_then(|report| {
        if report.cleanup_errors.is_empty() {
            Ok(())
        } else {
            Err(ToolError::Cleanup(report.cleanup_errors.join(", ")).into())
        }
    });
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(err)) => Err(err),
        (Err(primary), Err(cleanup)) => Err(RuntimeError::ChildCleanup {
            primary: Box::new(primary),
            cleanup: Box::new(cleanup),
        }),
    }
}

async fn resume_child(
    child: &Session,
    inherited_model: Option<&ModelRef>,
    inherited_cwd: Option<&Path>,
    inherited_tools: Option<&crate::ToolCatalog>,
    cancel: CancellationToken,
) -> Result<(), RuntimeError> {
    // Check the leased journal before recovery or admitting a new prompt.
    if inherited_model.is_some() || inherited_cwd.is_some() || inherited_tools.is_some() {
        let saved = child.reopen_state().await?;
        if let Some((model, parent)) = saved.model.zip(inherited_model)
            && &model != parent
        {
            return Err(RuntimeError::InvalidConfig(format!(
                "child last used {}/{}; specify model explicitly to resume",
                model.provider.0, model.model.0
            )));
        }
        if let Some((cwd, parent)) = saved.workspace.zip(inherited_cwd)
            && Path::new(&cwd) != parent
        {
            return Err(RuntimeError::InvalidConfig(format!(
                "child last worked in {cwd}; specify cwd explicitly to resume"
            )));
        }
        if let Some((previous, tools)) = saved.last_authority.zip(inherited_tools)
            && !tools.covered_by(&previous)
        {
            return Err(RuntimeError::InvalidConfig(
                "inheriting parent tools would expand child access; specify tools explicitly to resume".into(),
            ));
        }
    }
    if let Some(proof) = child.recovery().await? {
        let turn = child
            .resume(proof, cancel)
            .await?
            .ok_or(ion_core::MachineError::NoActiveTurn)?;
        let end = child.wait_task(turn).await?;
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
    use ion_core::JournalError;
    let uncertain = || RuntimeError::Journal(JournalError::CommitUncertain("lost ack".into()));
    let err = finish_child::<()>(
        Err(uncertain()),
        Ok(crate::CloseReport {
            cleanup_errors: vec!["join failed".into()],
        }),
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

    let err = finish_child::<()>(Err(ToolError::Cancelled.into()), Err(uncertain())).unwrap_err();
    let RuntimeError::ChildCleanup { primary, cleanup } = err else {
        panic!()
    };
    assert!(matches!(*primary, RuntimeError::Tool(ToolError::Cancelled)));
    assert!(matches!(
        *cleanup,
        RuntimeError::Journal(JournalError::CommitUncertain(_))
    ));
}

impl Scope {
    pub(crate) async fn child(&self, spec: ChildSession) -> Result<ChildOutcome, RuntimeError> {
        if self.session_depth >= MAX_DEPTH {
            return Err(RuntimeError::InvalidConfig(
                "child session depth limit reached".into(),
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled.into());
        }
        let inherit_model = spec.model.is_none();
        let inherit_cwd = spec.cwd.is_none();
        let inherit_tools = spec.tools.is_none();
        let mut profile = (*self.profile).clone();
        profile.restorer = None;
        // Preserve toolbox dispatch for inherited active tools, but never
        // advertise inactive reservations or tools outside an explicit subset.
        let narrowed = if let Some(tools) = spec.tools {
            profile.reserved.clear();
            let subset = profile.tools.subset(tools)?;
            let narrowed = subset.specs().len() != profile.tools.specs().len();
            profile.tools = subset;
            narrowed
        } else {
            profile
                .reserved
                .retain(|name, _| profile.tools.spec(name).is_some());
            false
        };
        if narrowed || spec.cwd.is_some() {
            let path = spec
                .cwd
                .map_or_else(|| profile.cwd.clone(), |cwd| profile.cwd.join(cwd));
            profile = tokio::task::spawn_blocking(move || profile.with_cwd(path))
                .await
                .map_err(join_error)??;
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
            let profile = Arc::new(profile);
            let child =
                SessionActor::open_scoped(profile.clone(), path, cancel, children, depth).await?;
            let journal = child.history_path().map(PathBuf::from);
            let result = tokio::select! {
                biased;
                () = signal.cancelled() => Err(ToolError::Cancelled.into()),
                result = async {
                    if !create {
                        resume_child(
                            &child,
                            inherit_model.then_some(&profile.model),
                            inherit_cwd.then_some(profile.cwd()),
                            inherit_tools.then_some(&profile.tools),
                            signal.clone(),
                        ).await?;
                    }
                    child.prompt(spec.prompt).await
                } => result,
            };
            let close = child.close_with(CloseMode::StopAndJoin).await;
            Ok(ChildOutcome {
                child_id: id,
                summary: finish_child(result, close)?,
                journal,
            })
        });
        task.await.map_err(join_error)?
    }
}
