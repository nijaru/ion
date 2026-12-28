//! Stateful ACP execution over a private connection per Ion actor.
use std::path::Path;

use ion_agent::{
    AgentBackend, AgentEvent, AgentFuture, AgentPrompt, AgentReview, AgentSession, AgentStop,
    CancellationToken, ContentPart, Effort, ModelRef, OpenedAgent, ToolFacts,
};
use tokio::sync::mpsc;

use super::client::{
    AcpClient, ClientConfig, PeerSession, PermissionPolicy, PermissionRequest, PromptBlock,
    SessionUpdate, ToolPhase,
};
use crate::ProtoError;

type Connect = dyn Fn(&Path, PermissionPolicy) -> Result<AcpClient, ProtoError> + Send + Sync;

pub struct AcpBackend {
    id: String,
    connect: Box<Connect>,
}

impl AcpBackend {
    /// Use a stable, unique ID per trusted launch configuration. Each connection
    /// runs in the actor's workspace and always routes permissions to Ion.
    pub fn new(id: impl Into<String>, config: ClientConfig) -> Self {
        Self::with_connector(id, move |cwd, policy| {
            let mut config = config.clone();
            config.cwd = Some(cwd.to_owned());
            config.permission_policy = policy;
            AcpClient::spawn(config)
        })
    }

    /// For embedded transports. The connector must install the supplied policy.
    pub fn with_connector(
        id: impl Into<String>,
        connect: impl Fn(&Path, PermissionPolicy) -> Result<AcpClient, ProtoError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            connect: Box::new(connect),
        }
    }
}

impl AgentBackend for AcpBackend {
    fn peer_id(&self) -> &str {
        &self.id
    }

    fn open<'a>(
        &'a self,
        cwd: &'a Path,
        mut resume: Option<&'a str>,
        cancel: CancellationToken,
    ) -> AgentFuture<'a, OpenedAgent> {
        Box::pin(async move {
            loop {
                if cancel.is_cancelled() {
                    return Err("Cancelled".into());
                }
                let (tx, reviews) = mpsc::channel(16);
                let client =
                    (self.connect)(cwd, PermissionPolicy::Review(tx)).map_err(|e| e.to_string())?;
                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(ProtoError::InvalidRequest("Cancelled")),
                    result = async {
                        let info = client.initialize().await?;
                        if let Some(id) = resume.filter(|_| info.load_session) {
                            // Replay belongs to the peer; Ion already has its own transcript.
                            match client.load_session(id, cwd, |_| {}).await {
                                Ok(session) => return Ok(Some((session, true, info.prompt_image))),
                                Err(ProtoError::Remote { .. }) => (),
                                // An abandoned load poisons attribution on this transport.
                                Err(_) => return Ok(None),
                            }
                        }
                        Ok(Some((client.new_session(cwd).await?, false, info.prompt_image)))
                    } => result,
                };
                match result {
                    Ok(Some((session, resumed, images))) => {
                        return Ok(OpenedAgent {
                            resumed,
                            session: Box::new(Peer {
                                client,
                                session,
                                reviews,
                                images,
                                initial_effort: None,
                            }),
                        });
                    }
                    Ok(None) => {
                        client.close().await.map_err(|e| e.to_string())?;
                        resume = None;
                    }
                    Err(e) => {
                        return crate::with_cleanup(Err(e), client.close().await)
                            .map_err(|e| e.to_string());
                    }
                }
            }
        })
    }
}

struct Peer {
    client: AcpClient,
    session: PeerSession,
    reviews: mpsc::Receiver<PermissionRequest>,
    images: bool,
    initial_effort: Option<(String, String)>,
}

impl AgentSession for Peer {
    fn id(&self) -> &str {
        &self.session.id
    }

    fn configure<'a>(
        &'a mut self,
        model: &'a ModelRef,
        effort: Option<Effort>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let select = self.session.model_select().map_err(|e| e.to_string())?;
            // Antigravity discovery groups effort-suffixed IDs. Only expand
            // such a family if this live session actually advertises the ID.
            // Other peers' IDs are opaque, even if they end in `-high`.
            let current = self
                .session
                .config_options
                .iter()
                .find(|o| o["id"] == select.id)
                .and_then(|o| o["currentValue"].as_str());
            let offered =
                |id: &str| current == Some(id) || select.choices.iter().any(|(v, _)| *v == id);
            let variant = |level: Effort| {
                let id = format!("{}-{}", model.model.0, level.label());
                offered(&id).then_some(id)
            };
            let variant = if model.provider.0 != "antigravity" {
                None
            } else if let Some(level) = effort {
                variant(level)
            } else if !offered(&model.model.0) {
                Effort::levels().find_map(variant)
            } else {
                None
            };
            let separate = variant.is_none();
            let value = variant.unwrap_or_else(|| model.model.0.clone());
            let switched = current != Some(&value);
            let model_option = (select.id.to_owned(), value);
            self.client
                .configure(&mut self.session, std::slice::from_ref(&model_option))
                .await
                .map_err(|e| e.to_string())?;
            if switched || self.initial_effort.is_none() {
                self.initial_effort = self
                    .session
                    .effort_option()
                    .map(|(id, value)| (id.into(), value.into()));
            }
            if !separate {
                return Ok(());
            }
            let selection = match effort {
                Some(level) => {
                    let value = self.session.effort_value(level).ok_or_else(|| {
                        format!("Peer does not offer thinking level {}", level.label())
                    })?;
                    self.session
                        .effort_option()
                        .map(|(id, _)| (id.into(), value.into()))
                }
                None => self.initial_effort.clone(),
            };
            if let Some(selection) = selection {
                self.client
                    .configure(&mut self.session, &[model_option, selection])
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }

    fn prompt(
        &mut self,
        prompt: AgentPrompt,
        events: mpsc::Sender<AgentEvent>,
    ) -> AgentFuture<'_, AgentStop> {
        Box::pin(async move {
            let mut blocks: Vec<_> = prompt.handoff.into_iter().map(PromptBlock::Text).collect();
            for message in prompt.inputs {
                for part in message.parts {
                    blocks.push(match part {
                        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => {
                            PromptBlock::Text(s)
                        }
                        ContentPart::Image(i) if self.images => PromptBlock::Image {
                            data_b64: i.data_b64,
                            media_type: i.media_type,
                        },
                        _ => return Ok(AgentStop::Failed("Unsupported ACP prompt content".into())),
                    });
                }
            }
            if let Err(err) = AcpClient::validate_prompt(Some(self.id()), &blocks) {
                return Ok(AgentStop::Failed(err.to_string()));
            }
            let cancel = prompt.cancel.child_token();
            let run = self.client.prompt_async(
                &self.session.id,
                blocks,
                cancel.clone(),
                |update| async {
                    if let Some(event) = event(update)
                        && events.send(event).await.is_err()
                    {
                        cancel.cancel();
                    }
                },
            );
            let out = tokio::select! {
                result = run => result.map_err(|e| e.to_string())?,
                () = review(&mut self.reviews, prompt.review) => unreachable!(),
            };
            Ok(match out.stop_reason.as_str() {
                "end_turn" => AgentStop::Completed,
                "cancelled" => AgentStop::Cancelled,
                "max_tokens" => AgentStop::Limit,
                reason => AgentStop::Failed(format!("ACP stopped: {reason}")),
            })
        })
    }

    fn close(self: Box<Self>) -> AgentFuture<'static, ()> {
        Box::pin(async move { self.client.close().await.map_err(|e| e.to_string()) })
    }
}

async fn review(rx: &mut mpsc::Receiver<PermissionRequest>, host: AgentReview) {
    while let Some(mut req) = rx.recv().await {
        let id = req.tool_call["toolCallId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let args = req.tool_call.clone();
        let allow = tokio::select! {
            biased;
            () = req.closed() => continue,
            allow = host.approve(id, "acp".into(), args) => allow,
        };
        let kind = if allow { "allow_once" } else { "reject_once" };
        if let Some(option) = req.options().iter().find(|opt| opt.kind == kind) {
            let id = option.id.clone();
            req.select(&id);
        }
    }
    std::future::pending().await
}

fn event(update: SessionUpdate) -> Option<AgentEvent> {
    match update {
        SessionUpdate::AgentMessageChunk(text) => Some(AgentEvent::Text(text)),
        SessionUpdate::AgentThoughtChunk(text) => Some(AgentEvent::Reasoning(text)),
        _ => {
            let ev = update.tool()?;
            let facts = match (ev.kind, ev.input) {
                (Some("execute"), Some(args)) if args["command"].is_string() => {
                    Some(ToolFacts::Command(args["command"].as_str()?.into()))
                }
                (Some("read"), Some(args)) if args["path"].is_string() => Some(ToolFacts::Read {
                    paths: vec![args["path"].as_str()?.into()],
                    label: ev.title.map(str::to_owned),
                }),
                _ => ev.title.map(|t| ToolFacts::Label(t.into())),
            };
            let output = match &update {
                SessionUpdate::ToolCallUpdate {
                    text: Some(text), ..
                } => Some(text.clone()),
                _ => ev
                    .output
                    .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)),
            };
            Some(AgentEvent::Tool {
                id: ev.id.into(),
                tool: ev.kind.map(|k| format!("acp:{k}")),
                facts,
                output,
                success: match ev.phase {
                    ToolPhase::Started | ToolPhase::Progress => None,
                    ToolPhase::Completed => Some(true),
                    ToolPhase::Failed => Some(false),
                },
            })
        }
    }
}
