use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::PermissionPolicy;
use crate::ProtoError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    pub protocol_version: u16,
    pub name: Option<String>,
    pub version: Option<String>,
    pub load_session: bool,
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
    },
    ToolCallUpdate {
        id: String,
        title: Option<String>,
        status: Option<String>,
        text: Option<String>,
    },
    Plan(Value),
    Other {
        kind: String,
        raw: Value,
    },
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

pub(super) fn permission(params: &Value, policy: PermissionPolicy) -> Value {
    let kinds: &[&str] = match policy {
        PermissionPolicy::Cancel => &[],
        PermissionPolicy::Reject => &["reject_once"],
        PermissionPolicy::AllowOnce => &["allow_once"],
        PermissionPolicy::AllowAlways => &["allow_always"],
    };
    if let Some(options) = params["options"].as_array() {
        for kind in kinds {
            if let Some(id) = options
                .iter()
                .filter(|v| v["kind"] == *kind)
                .find_map(|v| v["optionId"].as_str().filter(|id| !id.is_empty()))
            {
                return json!({"outcome":{"outcome":"selected","optionId":id}});
            }
        }
    }
    json!({"outcome":{"outcome":"cancelled"}})
}

pub(super) fn update(raw: Value) -> SessionUpdate {
    let kind = raw["sessionUpdate"].as_str().unwrap_or_default();
    let content = &raw["content"];
    let text = || text_block(content).map(str::to_owned);
    let id = raw["toolCallId"].as_str();
    let title = raw["title"].as_str();
    let status = raw["status"].as_str();
    let update = match kind {
        "agent_message_chunk" => text().map(SessionUpdate::AgentMessageChunk),
        "agent_thought_chunk" => text().map(SessionUpdate::AgentThoughtChunk),
        "user_message_chunk" => text().map(SessionUpdate::UserMessageChunk),
        "tool_call" => id.zip(title).map(|(id, title)| SessionUpdate::ToolCall {
            id: id.into(),
            title: title.into(),
            status: status.unwrap_or("pending").into(),
            raw_input: raw.get("rawInput").cloned(),
        }),
        "tool_call_update" => id.map(|id| SessionUpdate::ToolCallUpdate {
            id: id.into(),
            title: title.map(str::to_owned),
            status: status.map(str::to_owned),
            text: content.as_array().and_then(|arr| {
                let mut parts = arr
                    .iter()
                    .filter(|v| v["type"] == "content")
                    .filter_map(|v| text_block(&v["content"]));
                let mut text = parts.next()?.to_owned();
                for part in parts {
                    text.push('\n');
                    text.push_str(part);
                }
                Some(text)
            }),
        }),
        "plan" => return SessionUpdate::Plan(raw),
        _ => None,
    };
    match update {
        Some(update) => update,
        None => SessionUpdate::Other {
            kind: kind.into(),
            raw,
        },
    }
}

fn text_block(block: &Value) -> Option<&str> {
    if block["type"] == "text" {
        block["text"].as_str()
    } else {
        None
    }
}
