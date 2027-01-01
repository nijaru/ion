//! Stateful ACP execution over a private connection per Ion actor.
use std::{path::Path, sync::Arc};

use ion_agent::{
    AGENT_DEFAULT_MODEL, AgentBackend, AgentErrorKind, AgentEvent, AgentFuture, AgentPrompt,
    AgentReview, AgentSession, AgentSetupError, AgentStop, CancellationToken, ContentPart, Effort,
    ModelRef, ToolFacts,
};
use tokio::sync::mpsc;

use super::bridge::Bridge;
use super::client::{
    AcpClient, ClientConfig, PeerSession, PermissionPolicy, PermissionRequest, PromptBlock,
    SessionUpdate, ToolPhase,
};
use crate::ProtoError;
use serde_json::Value;

type Connect = dyn Fn(&Path, PermissionPolicy, Option<Value>) -> AgentFuture<'static, AcpClient, ProtoError>
    + Send
    + Sync;

/// Rejected and Closed are final observations. A rejected setup still has
/// a useful snapshot even though the actor closes the connection.
pub enum PeerOptions<'a> {
    Current(&'a PeerSession),
    Rejected {
        session: &'a PeerSession,
        model: &'a ModelRef,
        effort: Effort,
    },
    Closed,
}

type Options = Arc<dyn Fn(PeerOptions<'_>) + Send + Sync>;

pub struct AcpBackend {
    id: String,
    connect: Box<Connect>,
    tool_bridge: bool,
    options: Option<Options>,
}

impl AcpBackend {
    /// Use a stable, unique ID per trusted launch configuration. Each connection
    /// runs in the actor's workspace and always routes permissions to Ion.
    pub fn new(id: impl Into<String>, config: ClientConfig) -> Self {
        Self::with_connector(id, move |cwd, policy, server| {
            let mut config = config.clone();
            config.cwd = Some(cwd.to_owned());
            config.permission_policy = policy;
            config.mcp_servers.extend(server);
            Box::pin(AcpClient::spawn(config))
        })
    }

    /// For embedded transports. Install the policy and append the optional
    /// server to `mcp_servers` before spawning, so diagnostics know its secrets.
    /// A cancelled setup drops the connector future. Return the client as
    /// soon as the peer starts; do not await its handshake here.
    pub fn with_connector(
        id: impl Into<String>,
        connect: impl Fn(
            &Path,
            PermissionPolicy,
            Option<Value>,
        ) -> AgentFuture<'static, AcpClient, ProtoError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            connect: Box::new(connect),
            tool_bridge: false,
            options: None,
        }
    }

    /// Share the opening actor's active workspace tools, not a second catalog
    /// built from launch defaults. Requires an HTTP MCP capable peer.
    pub fn with_tool_bridge(mut self) -> Self {
        self.tool_bridge = true;
        self
    }

    /// Observe this connection's confirmed choices, not a separate discovery session.
    pub fn on_options(mut self, observe: impl Fn(PeerOptions<'_>) + Send + Sync + 'static) -> Self {
        self.options = Some(Arc::new(observe));
        self
    }
}

fn setup_error(err: ProtoError) -> AgentSetupError {
    let kind = match &err {
        ProtoError::Remote { code: -32000, .. } => AgentErrorKind::AuthRequired,
        ProtoError::Remote { message, .. }
            if matches!(
                message.to_ascii_lowercase().as_str(),
                "auth required" | "authentication required"
            ) =>
        {
            AgentErrorKind::AuthRequired
        }
        _ => AgentErrorKind::Other,
    };
    AgentSetupError {
        kind,
        message: err.to_string(),
    }
}

fn load_error(err: ProtoError) -> AgentSetupError {
    let kind = match err {
        ProtoError::Remote { code: -32002, .. } => AgentErrorKind::SessionNotFound,
        ProtoError::Remote { code: -32601, .. } => AgentErrorKind::ResumeUnsupported,
        _ => return setup_error(err),
    };
    AgentSetupError {
        kind,
        message: err.to_string(),
    }
}

impl AgentBackend for AcpBackend {
    fn peer_id(&self) -> &str {
        &self.id
    }

    fn workspace_tools(&self) -> bool {
        self.tool_bridge
    }

    fn open<'a>(
        &'a self,
        cwd: &'a Path,
        catalog: ion_agent::CatalogHandle,
        resume: Option<&'a str>,
        cancel: CancellationToken,
    ) -> AgentFuture<'a, Box<dyn AgentSession>, AgentSetupError> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err("Cancelled".to_owned().into());
            }
            let (tx, reviews) = mpsc::channel(16);
            let (bridge, server) = if self.tool_bridge {
                let (bridge, server) = Bridge::bind(catalog)
                    .await
                    .map_err(|e| setup_error(e.into()))?;
                (Some(bridge), Some(server))
            } else {
                (None, None)
            };
            let connected = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Cancelled").into()),
                result = (self.connect)(cwd, PermissionPolicy::Review(tx), server) => result,
            };
            let client = match connected {
                Ok(client) => client,
                Err(err) => {
                    let cleanup = close_bridge(bridge).await;
                    return crate::with_cleanup(Err(err), cleanup).map_err(setup_error);
                }
            };
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err("Cancelled".to_owned().into()),
                result = async {
                    let info = client.initialize().await.map_err(setup_error)?;
                    if self.tool_bridge && !info.mcp_http {
                        return Err("tool_bridge requires agentCapabilities.mcpCapabilities.http".to_owned().into());
                    }
                    let session = match resume {
                        None => client.new_session(cwd).await.map_err(setup_error)?,
                        // Replay belongs to the peer; Ion already has its own transcript.
                        Some(id) if info.load_session => client.load_session(id, cwd, |_| {}).await.map_err(load_error)?,
                        Some(_) => return Err(AgentSetupError {
                            kind: AgentErrorKind::ResumeUnsupported,
                            message: "session/load not advertised".into(),
                        }),
                    };
                    Ok((session, info.prompt_image))
                } => result,
            };
            match result {
                Ok((session, images)) => Ok(Box::new(Peer {
                    client,
                    bridge,
                    session,
                    reviews,
                    images,
                    initial_effort: None,
                    options: self.options.clone(),
                }) as Box<dyn AgentSession>),
                Err(mut err) => {
                    if let Err(cleanup) = close_bridge(bridge).await {
                        err.message
                            .push_str(&format!("; bridge cleanup: {cleanup}"));
                    }
                    if let Err(cleanup) = client.close().await {
                        err.message.push_str(&format!("; cleanup: {cleanup}"));
                    }
                    Err(err)
                }
            }
        })
    }
}

async fn close_bridge(bridge: Option<Bridge>) -> Result<(), ProtoError> {
    if let Some(bridge) = bridge {
        bridge.close().await?;
    }
    Ok(())
}

struct Peer {
    client: AcpClient,
    bridge: Option<Bridge>,
    session: PeerSession,
    reviews: mpsc::Receiver<PermissionRequest>,
    images: bool,
    initial_effort: Option<(String, String)>,
    options: Option<Options>,
}

impl Peer {
    fn rejected(&mut self, model: &ModelRef, effort: Effort, message: String) -> AgentSetupError {
        // Don't erase the corrective snapshot on setup teardown.
        if let Some(observe) = self.options.take() {
            observe(PeerOptions::Rejected {
                session: &self.session,
                model,
                effort,
            });
        }
        AgentSetupError {
            kind: AgentErrorKind::UnsupportedEffort(effort),
            message,
        }
    }

    async fn configure_options(
        &mut self,
        selections: &[(String, String)],
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> Result<(), AgentSetupError> {
        if let Err(err) = self.client.configure(&mut self.session, selections).await {
            let refused = matches!(err, ProtoError::Remote { .. } | ProtoError::Protocol(_));
            let error = setup_error(err);
            if let Some(level) = effort
                && refused
                && error.kind == AgentErrorKind::Other
            {
                return Err(self.rejected(model, level, error.message));
            }
            return Err(error);
        }
        Ok(())
    }
}

impl AgentSession for Peer {
    fn id(&self) -> &str {
        &self.session.id
    }

    fn is_alive(&self) -> bool {
        !self.client.is_closed()
    }

    fn configure<'a>(
        &'a mut self,
        model: &'a ModelRef,
        effort: Option<Effort>,
    ) -> AgentFuture<'a, (), AgentSetupError> {
        Box::pin(async move {
            let mut selections = Vec::new();
            let mut switched = false;
            let mut bundled = false;
            if let Some(select) = self.session.model_select().map_err(setup_error)? {
                let (value, variant) = model_value(&select, model, effort)?;
                switched = select.current != Some(&value);
                bundled = variant;
                selections.push((select.id.to_owned(), value));
                self.configure_options(&selections, model, effort.filter(|_| bundled))
                    .await?;
            } else if model.model.0 != AGENT_DEFAULT_MODEL {
                return Err(format!(
                    "Peer has no model selector; use {}/default",
                    model.provider.0
                )
                .into());
            }
            if switched || self.initial_effort.is_none() {
                self.initial_effort = self
                    .session
                    .effort_option()
                    .map(|(id, value)| (id.into(), value.into()));
            }
            let selection = match effort {
                _ if bundled => None,
                Some(level) => {
                    let Some(value) = self.session.effort_value(level) else {
                        return Err(self.rejected(
                            model,
                            level,
                            format!("Peer does not offer thinking level {}", level.label()),
                        ));
                    };
                    self.session
                        .effort_option()
                        .map(|(id, _)| (id.into(), value.into()))
                }
                None => self.initial_effort.clone(),
            };
            if let Some(selection) = selection {
                selections.push(selection);
                self.configure_options(&selections, model, effort).await?;
            }
            if let Some(observe) = &self.options {
                observe(PeerOptions::Current(&self.session));
            }
            Ok(())
        })
    }

    fn prepare_prompt(
        &mut self,
        prompt: AgentPrompt,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<AgentFuture<'_, AgentStop>, AgentSetupError> {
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
                    _ => return Err("Unsupported ACP prompt content".to_owned().into()),
                });
            }
        }
        let frame = self
            .client
            .prepare_prompt(self.id(), &blocks)
            .map_err(setup_error)?;
        Ok(Box::pin(async move {
            // This future is first polled only after AgentPrompt commits.
            let cancel = prompt.cancel.child_token();
            let mut active = self
                .bridge
                .as_ref()
                .map(|b| b.activate(events.clone(), cancel.clone()));
            let mut tool_state = std::collections::HashMap::new();
            let run = self.client.prompt_async(frame, cancel.clone(), |update| {
                if let SessionUpdate::Other { kind, raw } = &update
                    && kind == "config_option_update"
                    && let Some(options) = raw["configOptions"].as_array()
                {
                    self.session.config_options.clone_from(options);
                    if let Some(observe) = &self.options {
                        observe(PeerOptions::Current(&self.session));
                    }
                }
                let event = if let Some(guard) = &mut active
                    && update.tool().is_some()
                {
                    guard.report(update);
                    None
                } else {
                    event(update, &mut tool_state)
                };
                async {
                    if let Some(event) = event
                        && events.send(event).await.is_err()
                    {
                        cancel.cancel();
                    }
                }
            });
            let out = tokio::select! {
                result = run => result,
                () = review(&mut self.reviews, prompt.review) => unreachable!(),
            };
            if let Some(guard) = active {
                let (reports, limited) = guard.unmatched().await;
                for report in reports
                    .into_iter()
                    .filter_map(|u| event(u, &mut tool_state))
                {
                    if events.send(report).await.is_err() {
                        break;
                    }
                }
                // A late end_turn cannot certify a stream we stopped recording.
                // A disconnect still has the stronger unknown-effects semantics.
                if limited && out.is_ok() {
                    return Ok(AgentStop::Failed(
                        "External agent tool reports exceeded the observation limit".into(),
                    ));
                }
            }
            let out = out.map_err(|e| e.to_string())?;
            Ok(match out.stop_reason.as_str() {
                "end_turn" => AgentStop::Completed,
                "cancelled" => AgentStop::Cancelled,
                "max_tokens" => AgentStop::Limit,
                reason => AgentStop::Failed(format!("ACP stopped: {reason}")),
            })
        }))
    }

    fn close(self: Box<Self>) -> AgentFuture<'static, ()> {
        if let Some(observe) = &self.options {
            observe(PeerOptions::Closed);
        }
        Box::pin(async move {
            let bridge = close_bridge(self.bridge).await;
            crate::with_cleanup(self.client.close().await, bridge).map_err(|e| e.to_string())
        })
    }
}

// Only the Antigravity preset groups effort-suffixed IDs. A family without
// a literal ID needs either an explicit level or a confirmed current value.
fn model_value(
    select: &super::client::ModelSelect<'_>,
    model: &ModelRef,
    effort: Option<Effort>,
) -> Result<(String, bool), String> {
    let name = model.model.0.as_str();
    let offered =
        |id: &str| select.current == Some(id) || select.choices.iter().any(|(v, _)| *v == id);
    if name == AGENT_DEFAULT_MODEL && !offered(name) {
        let current = select
            .current
            .ok_or("Peer has no default model; select one with /model")?;
        return Ok((current.to_owned(), false));
    }
    if model.provider.0 == "antigravity" {
        if let Some(level) = effort {
            let id = format!("{name}-{}", level.label());
            if offered(&id)
                || (!offered(name)
                    && Effort::levels().any(|e| offered(&format!("{name}-{}", e.label()))))
            {
                // A variant-only family has no separate effort selector. Let
                // configure validate the full ID against the live listing.
                return Ok((id, true));
            }
        } else if !offered(name) {
            if let Some(current) = select.current
                && let Some((family, suffix)) = current.rsplit_once('-')
                && family == name
                && Effort::levels().any(|e| e.label() == suffix)
            {
                return Ok((current.to_owned(), true));
            }
            return Err(format!(
                "Peer has no default for {name}; choose a thinking level explicitly"
            ));
        }
    }
    Ok((name.to_owned(), false))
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

#[derive(Default)]
struct PartialTool {
    kind: Option<String>,
    command: Option<String>,
    path: Option<String>,
    title: Option<String>,
}

fn event(
    update: SessionUpdate,
    state: &mut std::collections::HashMap<String, PartialTool>,
) -> Option<AgentEvent> {
    match update {
        SessionUpdate::AgentMessageChunk(text) => Some(AgentEvent::Text(text)),
        SessionUpdate::AgentThoughtChunk(text) => Some(AgentEvent::Reasoning(text)),
        _ => {
            let ev = update.tool()?;
            let raw_input = ev.input.map(|args| args.get("arguments").unwrap_or(args));
            let ev_cmd = raw_input.and_then(|a| a["command"].as_str());
            let ev_path = raw_input.and_then(|a| a["path"].as_str());
            let terminal = matches!(ev.phase, ToolPhase::Completed | ToolPhase::Failed);
            let cached = if terminal {
                state.remove(ev.id)
            } else if state.len() < 4096 || state.contains_key(ev.id) {
                let entry = state.entry(ev.id.to_owned()).or_default();
                if let Some(kind) = ev.kind {
                    entry.kind = Some(kind.to_owned());
                }
                if let Some(cmd) = ev_cmd {
                    entry.command = Some(cmd.chars().take(1024).collect());
                }
                if let Some(path) = ev_path {
                    entry.path = Some(path.chars().take(1024).collect());
                }
                if let Some(title) = ev.title {
                    entry.title = Some(title.chars().take(256).collect());
                }
                None
            } else {
                None
            };
            let entry_ref = cached.as_ref().or_else(|| state.get(ev.id));
            let effective_kind = ev
                .kind
                .or_else(|| entry_ref.and_then(|c| c.kind.as_deref()));
            let effective_cmd = ev_cmd.or_else(|| entry_ref.and_then(|c| c.command.as_deref()));
            let effective_path = ev_path.or_else(|| entry_ref.and_then(|c| c.path.as_deref()));
            let effective_title = ev
                .title
                .or_else(|| entry_ref.and_then(|c| c.title.as_deref()));
            // The actor already retains the full published facts. A status-only
            // update must not replace them with our bounded split-field cache.
            let facts = match effective_kind {
                _ if ev.kind.is_none()
                    && ev_cmd.is_none()
                    && ev_path.is_none()
                    && ev.title.is_none() =>
                {
                    None
                }
                Some("execute") if effective_cmd.is_some() => {
                    Some(ToolFacts::Command(effective_cmd?.into()))
                }
                Some("edit" | "write") if effective_path.is_some() => {
                    Some(ToolFacts::Change(vec![effective_path?.into()]))
                }
                Some("read") if effective_path.is_some() => Some(ToolFacts::Read {
                    paths: vec![effective_path?.into()],
                    label: effective_title.map(str::to_owned),
                }),
                _ => effective_title.map(|t| ToolFacts::Label(t.into())),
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
