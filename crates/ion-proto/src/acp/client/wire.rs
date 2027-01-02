use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use tokio::sync::oneshot;

use super::PermissionPolicy;
use crate::ProtoError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    pub protocol_version: u16,
    pub name: Option<String>,
    pub version: Option<String>,
    pub load_session: bool,
    pub mcp_http: bool,
    pub prompt_image: bool,
    pub auth_methods: Vec<AuthMethod>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AuthMethod {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PromptBlock {
    Text(String),
    ResourceLink {
        uri: String,
        name: String,
    },
    Image {
        data_b64: String,
        media_type: String,
    },
}

impl Serialize for PromptBlock {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut block = ser.serialize_struct(
            "PromptBlock",
            if matches!(self, Self::Text(_)) { 2 } else { 3 },
        )?;
        match self {
            Self::Text(text) => {
                block.serialize_field("type", "text")?;
                block.serialize_field("text", text)?;
            }
            Self::ResourceLink { uri, name } => {
                block.serialize_field("type", "resource_link")?;
                block.serialize_field("uri", uri)?;
                block.serialize_field("name", name)?;
            }
            Self::Image {
                data_b64,
                media_type,
            } => {
                block.serialize_field("type", "image")?;
                block.serialize_field("data", data_b64)?;
                block.serialize_field("mimeType", media_type)?;
            }
        }
        block.end()
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum SessionUpdate {
    AgentMessageChunk(String),
    AgentThoughtChunk(String),
    UserMessageChunk(String),
    ToolCall {
        id: String,
        title: String,
        status: String,
        raw_input: Option<Value>,
        raw: Value,
    },
    ToolCallUpdate {
        id: String,
        title: Option<String>,
        status: Option<String>,
        text: Option<String>,
        raw: Value,
    },
    Plan(Value),
    Other {
        kind: String,
        raw: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPhase {
    Started,
    Progress,
    Completed,
    Failed,
}

/// A borrowed view of one partial tool update. Absent fields do not clear
/// earlier values. The original update remains available for replay and JSON.
#[derive(Debug)]
pub struct ToolEvent<'a> {
    pub id: &'a str,
    pub phase: ToolPhase,
    pub title: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub input: Option<&'a Value>,
    pub output: Option<&'a Value>,
    pub content: &'a [Value],
}

impl ToolEvent<'_> {
    pub fn text(&self) -> Option<String> {
        Self::content_text(self.content)
    }

    fn content_text(content: &[Value]) -> Option<String> {
        let mut parts = content
            .iter()
            .filter(|v| v["type"] == "content")
            .filter_map(|v| text_block(&v["content"]));
        let mut text = parts.next()?.to_owned();
        for part in parts {
            text.push('\n');
            text.push_str(part);
        }
        Some(text)
    }
}

impl SessionUpdate {
    pub fn tool(&self) -> Option<ToolEvent<'_>> {
        let (id, raw, initial) = match self {
            Self::ToolCall { id, raw, .. } => (id, raw, true),
            Self::ToolCallUpdate { id, raw, .. } => (id, raw, false),
            _ => return None,
        };
        let phase = match raw["status"].as_str() {
            Some("completed") => ToolPhase::Completed,
            Some("failed") => ToolPhase::Failed,
            _ if initial => ToolPhase::Started,
            _ => ToolPhase::Progress,
        };
        Some(ToolEvent {
            id,
            phase,
            title: raw["title"].as_str(),
            kind: raw["kind"].as_str(),
            input: raw.get("rawInput"),
            output: raw.get("rawOutput"),
            content: raw["content"].as_array().map_or(&[], Vec::as_slice),
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PromptOutcome {
    pub stop_reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Initialize {
    protocol_version: u16,
    agent_info: Option<Implementation>,
    #[serde(default)]
    agent_capabilities: Capabilities,
    #[serde(default)]
    auth_methods: Vec<AuthMethod>,
}

#[derive(Deserialize)]
struct Implementation {
    name: Option<String>,
    version: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Capabilities {
    load_session: bool,
    prompt_capabilities: PromptCapabilities,
    mcp_capabilities: Option<McpCapabilities>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct McpCapabilities {
    http: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PromptCapabilities {
    image: bool,
}

pub(super) fn agent_info(res: Value) -> Result<AgentInfo, ProtoError> {
    let res: Initialize = serde_json::from_value(res)
        .map_err(|_| ProtoError::Protocol("invalid initialize result".into()))?;
    if res.protocol_version != 1 {
        return Err(ProtoError::Protocol(format!(
            "expected ACP v1, peer selected version {}",
            res.protocol_version
        )));
    }
    let (name, version) = res
        .agent_info
        .map_or((None, None), |info| (info.name, info.version));
    Ok(AgentInfo {
        protocol_version: res.protocol_version,
        name,
        version,
        load_session: res.agent_capabilities.load_session,
        mcp_http: res
            .agent_capabilities
            .mcp_capabilities
            .is_some_and(|c| c.http),
        prompt_image: res.agent_capabilities.prompt_capabilities.image,
        auth_methods: res.auth_methods,
    })
}

pub(super) fn path(path: &Path) -> Result<&str, ProtoError> {
    path.to_str()
        .ok_or(ProtoError::InvalidRequest("ACP cwd must be valid UTF-8"))
}

pub(super) fn required(res: &Value, key: &'static str) -> Result<String, ProtoError> {
    res[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ProtoError::Protocol(format!("expected non-empty {key} in result")))
}

#[derive(Debug)]
pub struct PermissionOption {
    pub id: String,
    pub kind: String,
    pub name: String,
}

/// Dropping the request without selecting an offered ID means cancellation.
#[derive(Debug)]
pub struct PermissionRequest {
    pub session_id: String,
    pub tool_call: Value,
    options: Vec<PermissionOption>,
    reply: oneshot::Sender<String>,
}

impl PermissionRequest {
    pub fn options(&self) -> &[PermissionOption] {
        &self.options
    }

    /// Stop displaying this review if the prompt is cancelled or settles first.
    pub async fn closed(&mut self) {
        self.reply.closed().await;
    }

    pub fn select(self, id: &str) -> bool {
        self.options.iter().any(|opt| opt.id == id) && self.reply.send(id.to_owned()).is_ok()
    }

    pub(super) fn choose(&self, policy: &PermissionPolicy) -> Option<String> {
        let kind = match policy {
            PermissionPolicy::Cancel | PermissionPolicy::Review(_) => return None,
            PermissionPolicy::Reject => "reject_once",
            PermissionPolicy::AllowOnce => "allow_once",
            PermissionPolicy::AllowAlways => "allow_always",
        };
        self.options
            .iter()
            .find(|opt| opt.kind == kind)
            .map(|opt| opt.id.clone())
    }
}

pub(super) fn selected(id: &str) -> Value {
    json!({"outcome":{"outcome":"selected","optionId":id}})
}

pub(super) fn cancelled() -> Value {
    json!({"outcome":{"outcome":"cancelled"}})
}

pub(super) fn permission_request(
    params: &Value,
) -> Result<(PermissionRequest, oneshot::Receiver<String>), &'static str> {
    let Some(obj) = params.as_object() else {
        return Err("expected permission params object");
    };
    let Some(session_id) = obj
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err("expected non-empty sessionId");
    };
    let Some(tool_call) = obj.get("toolCall").and_then(Value::as_object) else {
        return Err("expected toolCall object");
    };
    if !tool_call
        .get("toolCallId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Err("expected non-empty toolCall.toolCallId");
    }
    let Some(raw_options) = obj.get("options").and_then(Value::as_array) else {
        return Err("expected options array");
    };
    if raw_options.is_empty() {
        return Err("expected non-empty options array");
    }
    let mut options = Vec::with_capacity(raw_options.len());
    let mut seen = std::collections::HashSet::with_capacity(raw_options.len());
    for opt in raw_options {
        let Some(opt) = opt.as_object() else {
            return Err("expected permission option object");
        };
        let Some(id) = opt
            .get("optionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err("expected non-empty optionId");
        };
        if !seen.insert(id) {
            return Err("duplicate permission optionId");
        }
        let Some(name) = opt
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err("expected non-empty option name");
        };
        let Some(kind) = opt
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err("expected non-empty option kind");
        };
        options.push(PermissionOption {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name: name.to_owned(),
        });
    }
    let (reply, rx) = oneshot::channel();
    Ok((
        PermissionRequest {
            session_id: session_id.to_owned(),
            tool_call: params["toolCall"].clone(),
            options,
            reply,
        },
        rx,
    ))
}

pub(super) fn update(raw: Value) -> SessionUpdate {
    let kind = raw["sessionUpdate"].as_str().unwrap_or_default().to_owned();
    let content = &raw["content"];
    let text = || text_block(content).map(str::to_owned);
    let id = raw["toolCallId"].as_str().map(str::to_owned);
    let title = raw["title"].as_str().map(str::to_owned);
    let status = raw["status"].as_str().map(str::to_owned);
    match kind.as_str() {
        "agent_message_chunk" => {
            if let Some(text) = text() {
                return SessionUpdate::AgentMessageChunk(text);
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = text() {
                return SessionUpdate::AgentThoughtChunk(text);
            }
        }
        "user_message_chunk" => {
            if let Some(text) = text() {
                return SessionUpdate::UserMessageChunk(text);
            }
        }
        "tool_call" => {
            if let Some((id, title)) = id.zip(title) {
                let raw_input = raw.get("rawInput").cloned();
                return SessionUpdate::ToolCall {
                    id,
                    title,
                    status: status.unwrap_or_else(|| "pending".into()),
                    raw_input,
                    raw,
                };
            }
        }
        "tool_call_update" => {
            if let Some(id) = id {
                let text = content
                    .as_array()
                    .and_then(|arr| ToolEvent::content_text(arr));
                return SessionUpdate::ToolCallUpdate {
                    id,
                    title,
                    status,
                    text,
                    raw,
                };
            }
        }
        "plan" => return SessionUpdate::Plan(raw),
        _ => {}
    }
    SessionUpdate::Other { kind, raw }
}

fn text_block(block: &Value) -> Option<&str> {
    if block["type"] == "text" {
        block["text"].as_str()
    } else {
        None
    }
}
