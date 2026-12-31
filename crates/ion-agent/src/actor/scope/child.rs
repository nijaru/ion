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
    RuntimeProfile, ToolError, TurnOutcome,
    actor::{CloseMode, Progress, SessionActor, Source, join_error},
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
    routes: Option<Arc<dyn crate::SubagentRoutes>>,
    inherit_cwd: bool,
    inherit_tools: bool,
    settings: Settings,
}

#[derive(Default)]
struct Settings {
    route: Option<crate::ResolvedModel>,
    effort: Option<ion_ai::Effort>,
    prefix: Option<String>,
    reply: Option<crate::ToolCatalog>,
}

/// The next assignment is withheld until this exact interrupted execution
/// joins successfully. Both are resolved from one leased journal snapshot.
pub(in crate::actor) struct PendingAssignment {
    interrupted: ion_session::ExecutionId,
    needs_reply: bool,
    profile: Arc<RuntimeProfile>,
}

impl Settings {
    /// Model-specific replacements apply only to inherited tools, never
    /// to the assignment's own reply contract.
    fn bind(
        self,
        mut profile: RuntimeProfile,
        previous: Option<&ion_ai::ModelRef>,
    ) -> Result<RuntimeProfile, RuntimeError> {
        if let Some(route) = self.route {
            let changed = profile.model != route.model
                || profile
                    .backend
                    .provider()
                    .is_none_or(|p| p.execution_identity() != route.provider.execution_identity());
            if changed {
                // Narrow before authority is frozen, including on saved child resume.
                profile.tools = profile.tools.for_other_model(&profile.policy)?;
            }
            // Even a switch back to the parent's model starts at its configured default.
            if changed || previous.is_some_and(|model| *model != route.model) {
                profile.effort = route.effort;
            }
            profile.backend = crate::ExecutionBackend::Model(route.provider);
            profile.model = route.model;
            profile.compaction.context_window = route.context_window;
            profile.max_output = route.max_output.unwrap_or(profile.max_output);
        }
        profile.effort = self.effort.or(profile.effort);
        if let Some(prefix) = self.prefix {
            profile.system.insert(0, prefix);
        }
        if let Some(reply) = self.reply {
            profile.system.push(
                "Finish by calling reply once with your structured answer. Do not substitute prose."
                    .into(),
            );
            profile.tools = profile.tools.overlay(reply);
        }
        profile.validate()?;
        Ok(profile)
    }
}

impl Inheritance {
    pub(in crate::actor) fn restore(
        self,
        mut profile: RuntimeProfile,
        saved: ion_session::sqlite::ReopenState,
    ) -> Result<(RuntimeProfile, Option<PendingAssignment>), RuntimeError> {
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
        let mut settings = self.settings;
        if settings.route.is_none()
            && let Some(model) = &saved.model
        {
            settings.route = resolve_saved(self.routes.as_deref(), &profile, model)?;
        }
        // A worker can select a configured model, but cannot authorize sending
        // an existing child's history to a replacement connection.
        if saved.model.is_some() {
            let destination = match &settings.route {
                Some(route) => crate::ExecutionBackend::Model(route.provider.clone()),
                None => profile.backend.clone(),
            }
            .destinations(&profile.compaction);
            if !saved
                .destination
                .as_ref()
                .is_some_and(|old| old.permits(&destination))
            {
                return Err(RuntimeError::InvalidConfig(
                    "Saved worker destination changed or is unknown; start a fresh worker".into(),
                ));
            }
        }
        if self.inherit_cwd
            && let Some(cwd) = saved.workspace
        {
            profile = profile.with_child_cwd(cwd.into())?;
        }

        // An implicit follow-up can only narrow the current grant.
        if self.inherit_tools {
            match &saved.last_authority {
                Some(previous) => profile.tools.retain_saved(previous),
                None => profile.tools = Default::default(),
            }
        }
        let Some(interrupted) = ion_session::ExecutionId::current(&saved.head) else {
            return Ok((settings.bind(profile, saved.model.as_ref())?, None));
        };

        // Recovery needs the old authority even when the new assignment
        // explicitly selects more tools or a different provider.
        let previous = saved
            .last_authority
            .ok_or(ion_session::MachineError::AuthorityMismatch)?;
        let mut old = profile.clone();
        if !self.inherit_tools {
            old.tools.retain_saved(&previous);
        }
        let route = match &settings.route {
            Some(next) if next.model != *previous.model() => {
                resolve_saved(self.routes.as_deref(), &old, previous.model())?
            }
            same => same.clone(),
        };
        let reply = settings
            .reply
            .clone()
            .filter(|_| previous.tool("reply").is_some());
        let pending = PendingAssignment {
            interrupted,
            needs_reply: reply.is_some(),
            profile: Arc::new(settings.bind(profile, saved.model.as_ref())?),
        };
        let recovery = Settings {
            route,
            reply,
            ..Default::default()
        };
        Ok((recovery.bind(old, None)?, Some(pending)))
    }
}

fn resolve_saved(
    routes: Option<&dyn crate::SubagentRoutes>,
    profile: &RuntimeProfile,
    model: &ion_ai::ModelRef,
) -> Result<Option<crate::ResolvedModel>, RuntimeError> {
    let id = format!("{}/{}", model.provider.0, model.model.0);
    if let Some(routes) = routes {
        let route = routes.resolve(&id).map_err(|err| {
            RuntimeError::InvalidConfig(format!("cannot resume model {id}: {err}"))
        })?;
        if route.model == *model && route.provider.available() {
            return Ok(Some(route));
        }
    } else if *model == profile.model && profile.backend.available() {
        return Ok(None);
    }
    Err(RuntimeError::InvalidConfig(format!(
        "saved model {id} unavailable"
    )))
}

async fn join_child(
    run: crate::Run,
    cancel: &CancellationToken,
) -> Result<crate::TurnSummary, RuntimeError> {
    let wait = run.wait();
    tokio::pin!(wait);
    tokio::select! {
        result = &mut wait => result,
        () = cancel.cancelled() => {
            // Stop is advisory. The receipt can already contain a completed
            // answer, or a failure that must survive cancellation.
            let (result, stop) = tokio::join!(wait, run.request_stop());
            let summary = result?;
            stop?;
            Ok(summary)
        }
    }
}

#[tokio::test]
async fn late_child_stop_keeps_the_completed_receipt() {
    let model = crate::ModelRef {
        provider: crate::ProviderId("test".into()),
        model: crate::ModelId("test".into()),
    };
    let session = crate::Runtime::builder(
        crate::ScriptedProvider::new([crate::Response {
            parts: vec![crate::ContentPart::Text("finished".into())],
            stop: crate::StopReason::EndTurn,
            usage: None,
            response_id: None,
        }]),
        model,
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let run = session
        .submit(crate::Message {
            role: crate::Role::User,
            parts: vec![crate::ContentPart::Text("work".into())],
        })
        .await
        .unwrap();
    let completed = run.wait().await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(join_child(run, &cancel).await.unwrap(), completed);
    session.close().await.unwrap();
}

impl PendingAssignment {
    async fn recover(
        self,
        child: &mut crate::Session,
        cancel: CancellationToken,
    ) -> Result<Option<crate::TurnSummary>, RuntimeError> {
        let run = child
            .resume(self.interrupted, cancel.clone())
            .await?
            .ok_or(ion_session::MachineError::NoActiveTurn)?;
        let end = join_child(run, &cancel).await?;
        let reason = match &end.outcome {
            // Even a recovered terminal reply belongs to the previous prompt.
            TurnOutcome::Completed if !self.needs_reply || end.reply.is_some() => {
                child.prepare_assignment(self.profile).await?;
                return Ok(None);
            }
            TurnOutcome::Completed => "missing structured reply",
            TurnOutcome::Failed(err) => err,
            TurnOutcome::Stopped => "stopped",
            TurnOutcome::MaxTokens => "token limit reached",
        };
        let message =
            format!("child recovery ended before completion ({reason}); follow-up not submitted");
        if end.reply.is_some() {
            return Ok(Some(crate::TurnSummary {
                outcome: TurnOutcome::Failed(message),
                ..end
            }));
        }
        Err(ToolError::Failed(message).into())
    }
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
    let RuntimeError::WithCleanup { primary, cleanup } = err else {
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
    let RuntimeError::WithCleanup { primary, cleanup } = err else {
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

fn reply_tool(
    profile: &RuntimeProfile,
    schema: serde_json::Value,
) -> Result<crate::ToolCatalog, RuntimeError> {
    if schema.get("type").and_then(|v| v.as_str()) != Some("object")
        || schema.to_string().len() > 16 * 1024
    {
        return Err(ToolError::InvalidArgs(
            "schema must be an object schema (type: object) of at most 16 KiB".into(),
        )
        .into());
    }
    if profile.tools.spec("reply").is_some() {
        return Err(ToolError::InvalidArgs("reply conflicts with a selected tool".into()).into());
    }
    let tool = crate::fn_tool(
        ion_ai::ToolSpec {
            name: "reply".into(),
            description:
                "Submit your final answer. This ends the turn after all calls in this batch settle."
                    .into(),
            schema,
        },
        |args: serde_json::Value, _| async move {
            Ok(crate::ToolOutput {
                model_view: "Reply accepted.".into(),
                evidence: ion_session::ToolEvidence::final_reply(args),
                ..Default::default()
            })
        },
    )
    .with_execution_identity("ion-agent:reply:v1")
    .with_execution_policy(profile.policy.clone())
    .with_replay(ion_session::ReplayPolicy::Idempotent);
    // Registration compiles the schema before launch; ordinary tool admission
    // validates both proposed and replayed arguments against that exact schema.
    crate::ToolCatalog::new([Arc::new(tool) as Arc<dyn crate::Tool>])
        .map_err(|err| ToolError::InvalidArgs(err.to_string()).into())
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
        if spec.fork && spec.resume.is_some() {
            return Err(
                ToolError::InvalidArgs("fork and resume are mutually exclusive".into()).into(),
            );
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
        let mut profile = (*self.profile).clone();
        profile.restorer = None;
        // A history fork is never a tool grant. Only host-selected defaults
        // or an explicit subset can pass through the parent's active catalog.
        profile.reserved.clear();
        let inherit_tools = spec.tools.is_none();
        if let Some(ceiling) = spec.max_tools {
            profile.tools = profile.tools.subset(ceiling)?;
        } else if inherit_tools {
            profile.tools = Default::default();
        }
        if let Some(tools) = spec.tools {
            profile.tools = profile.tools.subset(tools)?;
        }
        let structured = spec.schema.is_some();
        let reply = spec
            .schema
            .map(|schema| reply_tool(&profile, schema))
            .transpose()?;
        let settings = Settings {
            route: spec.model,
            effort: spec.effort,
            prefix: spec.system_prefix,
            reply,
        };
        let inheritance = if create {
            profile = settings.bind(profile, None)?;
            None
        } else {
            Some(Inheritance {
                parent: self.session.clone(),
                child: session.clone(),
                routes: spec.routes,
                settings,
                inherit_cwd: spec.cwd.is_none(),
                inherit_tools,
            })
        };
        let source = children_dir
            .as_ref()
            .map(|dir| {
                ensure_child_dir(dir, create)?;
                let path = dir.join(format!("{id}.db"));
                Ok::<_, io::Error>(if create {
                    Source::NewChild {
                        path,
                        fork: None,
                        session: session.clone(),
                        delegation: ion_session::DelegationOrigin {
                            parent: self.session.clone(),
                            occurrence: self.occ,
                        },
                    }
                } else {
                    Source::Existing(path)
                })
            })
            .transpose()?
            .unwrap_or_else(|| Source::Memory(Vec::new()));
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
        let signal = if render.is_some() {
            self.owner_cancel.child_token()
        } else {
            self.cancel.child_token()
        };
        let depth = self.session_depth + 1;
        let (started, client) = tokio::sync::watch::channel(None);
        let (joined, receipt) = tokio::sync::watch::channel(None);
        let handle = Delegation {
            joined: receipt,
            id: Uuid::now_v7(),
            session: session.clone(),
            label: spec.label.map(Arc::from),
            background: render.is_some(),
            cancel: signal.clone(),
            client,
        };
        let address = self.address.as_ref().ok_or(RuntimeError::Closed)?;
        let group = address.group.clone();
        let origin = crate::actor::mail::Origin {
            run: handle.id,
            parent: address.run,
            label: handle.label.clone(),
            blocking: render.is_none(),
        };
        let (permit, guard) = custody;
        let port = self.port.clone();
        let turn = self.turn;
        let work = Box::pin(async move {
            let _permit = permit;
            let source = if spec.fork {
                port.call(move |parent| parent.fork_source(turn, source))
                    .await?
            } else {
                source
            };
            // The delegation may stop the run, but the supervisor still owns
            // admission, the settlement receipt and explicit session shutdown.
            let (mut child, assignment) = SessionActor::open_scoped(
                Arc::new(profile),
                source,
                Some(session),
                children_dir,
                children,
                depth,
                inheritance,
                group,
                Some(origin),
            )
            .await?;
            let journal = child.history_path().map(PathBuf::from);
            let forward = progress.map(|p| forward_progress(child.observe(), p));
            let result = async {
                if let Some(assignment) = assignment
                    && let Some(end) = assignment.recover(&mut child, signal.clone()).await?
                {
                    return Ok(end);
                }
                let input = crate::Message {
                    role: crate::Role::User,
                    parts: vec![crate::ContentPart::Text(spec.prompt)],
                };
                let run = child.submit_fresh(input, signal.clone()).await?;
                // The actor has committed fresh input and installed its route.
                // Opening the journal (or recovering a prior turn) is too early.
                started.send_replace(Some(child.client()));
                drop(started);
                join_child(run, &signal).await
            }
            .await
            .map_err(|err| match err {
                RuntimeError::AdmissionCancelled | RuntimeError::RecoveryCancelled => {
                    ToolError::Cancelled.into()
                }
                err => err,
            });
            if let Some(forward) = forward {
                forward.abort();
            }
            let close = child.close_with(CloseMode::StopAndJoin).await;
            let result = match result {
                Ok(summary)
                    if structured
                        && summary.outcome == TurnOutcome::Completed
                        && summary.reply.is_none() =>
                {
                    Err(ToolError::Failed(
                        "child completed without calling reply; repeat schema on resume".into(),
                    )
                    .into())
                }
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
