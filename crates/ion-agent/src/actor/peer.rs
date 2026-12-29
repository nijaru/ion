//! A peer prompt is one effect, not a retryable inference request. Only its
//! final assistant message rejoins ordinary turn settlement and steering.
use std::sync::Arc;

use ion_session::{
    AgentBinding, AgentUpdate, AttemptId, CommitOutcome, CommitPlan, Entry, Event, MachineError,
    Seq, ToolStatus, TurnId, TurnMachine,
};
use tokio::sync::mpsc;

use super::{SessionActor, control::Inbox, store::Port};
use crate::{
    AgentBackend, AgentErrorKind, AgentEvent, AgentPrompt, AgentReview, AgentSession,
    AgentSetupError, AgentStop, ContentPart, OccurrenceId, Response, RuntimeError, StopReason,
    turn::owner::Update,
};

mod input;
mod tools;
pub(super) use input::excerpt;
use tools::Workspace;

impl SessionActor {
    pub(super) async fn close_peer(&mut self) {
        if let Some(peer) = self.peer.take()
            && let Err(err) = peer.close().await
        {
            self.report.cleanup_errors.push(err);
        }
    }

    pub(super) async fn agent_attempt(
        &mut self,
        inbox: &mut Inbox,
        backend: Arc<dyn AgentBackend>,
        turn: TurnId,
        attempt: AttemptId,
    ) -> Result<(), RuntimeError> {
        self.require_worker(turn)?;
        let token = self.token()?;
        let profile = self.profile.clone();
        let head = self.head().await?;
        let workspace = if backend.workspace_tools() {
            let active = head.active.as_deref().ok_or(MachineError::NoActiveTurn)?;
            Some(Workspace {
                context: Box::new(self.contexts(active, token.clone(), crate::turn::VIEW_LIMIT)),
                profile: profile.clone(),
                session: self.id.clone(),
                generation: active.generation,
                cancel: token.clone(),
                remaining: 8 * 1024 * 1024,
            })
        } else {
            None
        };
        let saved = head.agent.filter(|b| {
            b.provider == profile.model.provider
                && b.peer_id == backend.peer_id()
                && b.workspace.as_deref() == profile.cwd().to_str()
        });
        if saved.is_none() || self.peer.as_ref().is_some_and(|p| !p.is_alive()) {
            self.close_peer().await;
        }
        let peer = self.peer.take();
        let cancel = token.clone();
        let owner = self.id.clone();
        let catalog = self.catalog.clone();
        let setup = tokio::spawn(async move {
            let resume = saved.as_ref().map(|b| b.external_session_id.as_str());
            let mut peer = match peer {
                Some(peer) => peer,
                None => match backend
                    .open(profile.cwd(), catalog, resume, cancel.clone())
                    .await
                {
                    Ok(peer) => peer,
                    Err(err) => return (None, Err(err)),
                },
            };
            let configured = if resume.is_some_and(|id| peer.id() != id) {
                Err(AgentSetupError::from(
                    "Peer returned a different session ID".to_owned(),
                ))
            } else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(AgentSetupError::from("Cancelled".to_owned())),
                    result = peer.configure(&profile.model, profile.effort) => result,
                }
            };
            if let Err(err) = configured {
                return (Some(peer), Err(err));
            }
            let binding = AgentBinding {
                owner,
                workspace: profile.cwd().to_str().map(str::to_owned),
                provider: profile.model.provider.clone(),
                peer_id: backend.peer_id().to_owned(),
                external_session_id: peer.id().to_owned(),
            };
            (Some(peer), Ok((resume.is_some(), binding)))
        });
        let ((peer, setup), control) = self.join_owned(inbox, setup).await?;
        self.peer = peer;
        control?;
        let (resumed, binding) = match setup {
            Ok(opened) => opened,
            Err(err) => return self.agent_failed(turn, attempt, err).await,
        };
        self.claim_steering(inbox).await?;
        self.advance(Update::ApplyPendingSteering { turn, attempt })
            .await?;
        if token.is_cancelled() {
            return self
                .agent_failed(turn, attempt, "Cancelled".to_owned().into())
                .await;
        }
        let (inputs, handoff) = self
            .store
            .call(move |s| {
                let head = s.journal().head()?;
                let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
                Ok(input::prepare(s.context(), active, resumed))
            })
            .await?;
        // A failed observation must stop the peer even if it emits no further
        // updates. Do not turn this internal cancellation into a user stop.
        let cancel = token.child_token();
        let review = AgentReview {
            profile: self.profile.clone(),
            session: self.id.clone(),
            turn,
            cancel: cancel.clone(),
        };
        let prompt = AgentPrompt {
            inputs,
            handoff,
            cancel,
            review,
        };
        let mut peer = self.peer.take().ok_or(MachineError::StaleAttempt)?;
        let port = self.store.port();
        let worker = tokio::spawn(async move {
            let out = dispatch(&mut *peer, port, turn, attempt, binding, prompt, workspace).await;
            (peer, out)
        });
        let ((peer, out), control) = self.join_owned(inbox, worker).await?;
        self.peer = Some(peer);
        control?;
        let (stop, parts) = match out? {
            Dispatch::Rejected(err) => return self.agent_failed(turn, attempt, err).await,
            Dispatch::Sent(stop, parts) => (stop, parts),
        };
        let stop = match stop {
            Err(diagnostic) => {
                self.close_peer().await;
                let step = TurnMachine::interrupt_agent(
                    &self.head().await?,
                    turn,
                    attempt,
                    Some(diagnostic),
                    self.profile.clock.now_wall(),
                )?;
                return Ok(self.apply(step, None, None).await?.require_applied()?);
            }
            Ok(_) if parts.is_none() => {
                StopReason::Other("External agent output exceeded the observation limit".into())
            }
            Ok(AgentStop::Completed) => StopReason::EndTurn,
            Ok(AgentStop::Cancelled) => StopReason::Other("External agent cancelled".into()),
            Ok(AgentStop::Limit) => StopReason::MaxTokens,
            Ok(AgentStop::Failed(reason)) => StopReason::Other(reason),
        };
        if stop == StopReason::EndTurn && !token.is_cancelled() {
            self.claim_steering(inbox).await?;
        }
        let resp = Response {
            parts: parts.unwrap_or_default(),
            stop,
            usage: None,
            response_id: None,
        };
        self.advance(
            Event::ModelDone {
                turn,
                attempt,
                resp,
                rejected: vec![],
                wall_ms: self.profile.clock.now_wall(),
            }
            .into(),
        )
        .await?
        .require_applied()?;
        Ok(())
    }

    async fn agent_failed(
        &mut self,
        turn: TurnId,
        attempt: AttemptId,
        error: AgentSetupError,
    ) -> Result<(), RuntimeError> {
        self.close_peer().await;
        let provider = &self.profile.model.provider.0;
        let message = match error.kind {
            AgentErrorKind::AuthRequired => format!("Sign in with {provider} first: {error}"),
            AgentErrorKind::SessionNotFound => {
                format!("Saved {provider} session not found: {error}")
            }
            AgentErrorKind::ResumeUnsupported => {
                format!("{provider} does not support session resume: {error}")
            }
            AgentErrorKind::UnsupportedEffort(_) | AgentErrorKind::Other => error.message,
        };
        let step = TurnMachine::agent_setup_failed(
            &self.head().await?,
            turn,
            attempt,
            error.kind,
            message,
            self.profile.clock.now_wall(),
        )?;
        self.apply(step, None, None).await?.require_applied()?;
        Ok(())
    }
}

enum Dispatch {
    Rejected(AgentSetupError),
    Sent(Result<AgentStop, String>, Option<Vec<ContentPart>>),
}

async fn dispatch(
    peer: &mut dyn AgentSession,
    port: Port,
    turn: TurnId,
    attempt: AttemptId,
    binding: AgentBinding,
    prompt: AgentPrompt,
    workspace: Option<Workspace>,
) -> Result<Dispatch, RuntimeError> {
    let cancel = prompt.cancel.clone();
    let revoke = cancel.clone().drop_guard();
    let (tx, rx) = mpsc::channel(32);
    let send = match peer.prepare_prompt(prompt, tx) {
        Ok(send) => send,
        Err(err) => return Ok(Dispatch::Rejected(err)),
    };
    let stopped = cancel.clone();
    let seq = port
        .commit(move |s| {
            let head = s.journal().head()?;
            // A stop may have committed while the peer prepared its envelope.
            if stopped.is_cancelled() || head.active.as_ref().is_some_and(|a| a.stopping) {
                return Ok(None);
            }
            let plan = CommitPlan::new(
                &head,
                vec![Entry::AgentPrompt {
                    turn,
                    attempt,
                    binding: Some(binding),
                }],
            );
            let CommitOutcome::Applied(records) = s.commit(plan)? else {
                return Err(MachineError::StaleAttempt.into());
            };
            Ok(Some(records.first().ok_or(MachineError::StaleAttempt)?.seq))
        })
        .await?;
    let Some(seq) = seq else {
        return Ok(Dispatch::Rejected("Cancelled".to_owned().into()));
    };
    let observe = async {
        let observed = observe(port, turn, attempt, seq, rx, workspace).await;
        if !matches!(observed, Ok(Some(_))) {
            cancel.cancel();
        }
        observed
    };
    let send = async move {
        let _revoke = revoke;
        send.await
    };
    let (stop, observed) = tokio::join!(send, observe);
    Ok(Dispatch::Sent(stop, observed?))
}

async fn observe(
    port: Port,
    turn: TurnId,
    attempt: AttemptId,
    seq: Seq,
    mut rx: mpsc::Receiver<AgentEvent>,
    mut workspace: Option<Workspace>,
) -> Result<Option<Vec<ContentPart>>, RuntimeError> {
    type InvokeReply = tokio::sync::oneshot::Sender<Result<crate::AgentToolResult, String>>;
    type ActiveInvoke = std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = (
                        Workspace,
                        InvokeReply,
                        Result<Result<crate::AgentToolResult, String>, RuntimeError>,
                    ),
                > + Send,
        >,
    >;
    struct PendingInvoke {
        tool: String,
        args: serde_json::Value,
        cancel: crate::CancellationToken,
        reply: InvokeReply,
    }
    let mut tools = std::collections::BTreeMap::new();
    let mut completed_tools = std::collections::HashSet::new();
    let mut pending_invokes: std::collections::VecDeque<PendingInvoke> =
        std::collections::VecDeque::new();
    let mut active_invoke: Option<ActiveInvoke> = None;
    let mut active_cancel: Option<crate::CancellationToken> = None;
    let mut rx_closed = false;
    let mut next = 0u16;
    let mut parts = Vec::new();
    let mut remaining = 8 * 1024 * 1024usize;
    let drain_active = |active: Option<ActiveInvoke>, cancel: Option<crate::CancellationToken>| async move {
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        if let Some(fut) = active {
            let (_ws, reply, res) = fut.await;
            match res {
                Ok(out) => {
                    let _ = reply.send(out);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    };
    let start_invoke =
        |ws: Workspace, port: Port, occ: OccurrenceId, req: PendingInvoke| -> ActiveInvoke {
            Box::pin(async move {
                let mut ws = ws;
                let res = ws
                    .invoke(&port, (turn, attempt), occ, req.tool, req.args, req.cancel)
                    .await;
                (ws, req.reply, res)
            })
        };
    loop {
        if active_invoke.is_none()
            && let Some(req) = pending_invokes.pop_front()
            && let Some(ws) = workspace.take()
        {
            if next >= 4096 {
                return Ok(None);
            }
            let occ = OccurrenceId { seq, idx: next };
            next += 1;
            active_cancel = Some(req.cancel.clone());
            active_invoke = Some(start_invoke(ws, port.clone(), occ, req));
        }
        if rx_closed && active_invoke.is_none() {
            break;
        }
        let event = tokio::select! {
            (ws, reply, res) = async {
                match active_invoke.as_mut() {
                    Some(fut) => fut.await,
                    None => std::future::pending().await,
                }
            }, if active_invoke.is_some() => {
                active_invoke = None;
                active_cancel = None;
                workspace = Some(ws);
                let _ = reply.send(res?);
                continue;
            }
            event = rx.recv(), if !rx_closed => match event {
                Some(event) => event,
                None => {
                    rx_closed = true;
                    continue;
                }
            }
        };
        let update = match event {
            AgentEvent::Text(text) => {
                if let Some(ContentPart::Text(last)) = parts.last_mut() {
                    last.push_str(&text);
                } else {
                    parts.push(ContentPart::Text(text.clone()));
                }
                AgentUpdate::Text(text)
            }
            AgentEvent::Reasoning(text) => {
                if let Some(ContentPart::Reasoning { text: last, .. }) = parts.last_mut() {
                    last.push_str(&text);
                } else {
                    parts.push(ContentPart::Reasoning {
                        text: text.clone(),
                        sig: None,
                        source: None,
                    });
                }
                AgentUpdate::Reasoning(text)
            }
            AgentEvent::Invoke {
                tool,
                args,
                cancel,
                reply,
            } => {
                if workspace.is_none() && active_invoke.is_none() {
                    let _ = reply.send(Err("Workspace tools disabled".into()));
                    continue;
                }
                if pending_invokes.len() >= 16 {
                    let _ = reply.send(Err("Too many concurrent workspace tool calls".into()));
                    continue;
                }
                // Queue for serialized execution without blocking observation
                // draining while a tool or human approval is pending.
                pending_invokes.push_back(PendingInvoke {
                    tool,
                    args,
                    cancel,
                    reply,
                });
                continue;
            }
            AgentEvent::Tool {
                id,
                tool,
                facts,
                output,
                success,
            } => {
                if completed_tools.contains(&id) {
                    continue;
                }
                let (occ, mut name, mut description, mut preview) =
                    if let Some(old) = tools.remove(&id) {
                        old
                    } else {
                        let occ = OccurrenceId { seq, idx: next };
                        if next >= 4096 || tools.len() >= 256 {
                            drain_active(active_invoke.take(), active_cancel.take()).await?;
                            return Ok(None);
                        }
                        next += 1;
                        (occ, "agent".into(), None, String::new())
                    };
                if let Some(tool) = tool {
                    name = tool;
                }
                // A progress title is only a fallback, not a new path or command.
                if let Some(facts) = facts
                    && (!matches!(facts, ion_session::ToolFacts::Label(_))
                        || matches!(
                            description.as_deref(),
                            None | Some(ion_session::ToolFacts::Label(_))
                        ))
                {
                    description = Some(Box::new(facts));
                }
                if let Some(text) = output {
                    preview = text;
                }
                if success.is_none() {
                    tools.insert(
                        id.clone(),
                        (occ, name.clone(), description.clone(), preview.clone()),
                    );
                } else if completed_tools.len() < 4096 {
                    completed_tools.insert(id.clone());
                }
                AgentUpdate::Tool {
                    occ: Some(occ),
                    id,
                    tool: name,
                    facts: description,
                    output: preview,
                    execution: None,
                    status: success.map(|ok| {
                        if ok {
                            ToolStatus::Ok
                        } else {
                            ToolStatus::Error
                        }
                    }),
                }
            }
        };
        let bytes = ion_ai::json_len(&update).unwrap_or(usize::MAX);
        let Some(room) = remaining.checked_sub(bytes) else {
            drain_active(active_invoke.take(), active_cancel.take()).await?;
            return Ok(None);
        };
        remaining = room;
        if let Err(err) = record(&port, turn, attempt, update).await {
            let _ = drain_active(active_invoke.take(), active_cancel.take()).await;
            return Err(err);
        }
    }
    for (id, (occ, tool, facts, mut output)) in tools {
        // Bound synthetic Unknown records against the remaining observation
        // budget so unfinished peer tools cannot double the 8 MiB cap.
        let mut update = AgentUpdate::Tool {
            occ: Some(occ),
            id,
            tool,
            facts,
            output: String::new(),
            execution: None,
            status: Some(ToolStatus::Unknown),
        };
        let base_bytes = ion_ai::json_len(&update).unwrap_or(usize::MAX);
        if let Some(room) = remaining.checked_sub(base_bytes) {
            if output.len() > room {
                output.truncate(output.floor_char_boundary(room));
            }
            loop {
                if let AgentUpdate::Tool {
                    output: ref mut out,
                    ..
                } = update
                {
                    *out = output.clone();
                }
                let bytes = ion_ai::json_len(&update).unwrap_or(usize::MAX);
                if bytes <= remaining || output.is_empty() {
                    remaining = remaining.saturating_sub(bytes);
                    break;
                }
                let half = output.floor_char_boundary(output.len() / 2);
                output.truncate(half);
            }
        }
        record(&port, turn, attempt, update).await?;
    }
    Ok(Some(parts))
}

async fn record(
    port: &Port,
    turn: TurnId,
    attempt: AttemptId,
    update: AgentUpdate,
) -> Result<(), RuntimeError> {
    port.commit(move |s| {
        let head = s.journal().head()?;
        let CommitOutcome::Applied(_) = s.commit(CommitPlan::new(
            &head,
            vec![Entry::AgentProgress {
                turn,
                attempt,
                update,
            }],
        ))?
        else {
            return Err(MachineError::StaleAttempt.into());
        };
        Ok(())
    })
    .await
}
