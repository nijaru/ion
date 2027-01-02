use std::{io, path::PathBuf};

use ion_ai::{ContentPart, ImageData, Message, Role};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};
use tokio::sync::{mpsc, oneshot};

use crate::{
    ProtoError,
    framing::{Frame, MAX_LINE_BYTES, encode},
};

pub(super) type Sender = mpsc::Sender<Frame>;

pub(super) fn disconnected() -> io::Error {
    io::ErrorKind::BrokenPipe.into()
}

pub(super) type RpcId = Box<RawValue>;

pub(super) const MAX_ID_BYTES: usize = 4096;

// Value normalizes escapes and can reject a large numeric ID altogether.
pub(super) fn invalid_request_id(buf: &[u8], msg: &serde_json::Result<Value>) -> bool {
    #[derive(Deserialize)]
    struct Header<'a> {
        #[serde(borrow)]
        id: &'a RawValue,
        #[serde(rename = "method", borrow)]
        _method: &'a RawValue,
    }
    if buf.len() <= MAX_ID_BYTES
        || matches!(msg, Ok(v) if v.get("method").is_none() || v.get("id").is_none())
    {
        return false;
    }
    match serde_json::from_slice::<Header<'_>>(buf) {
        Ok(h) => h.id.get().len() > MAX_ID_BYTES,
        // A parsed request with an ambiguous (duplicate) header can't be echoed safely.
        Err(_) => msg.is_ok(),
    }
}

pub(super) enum Request {
    Call(RpcId, Result<Call, Fault>),
    Cancel(Target),
    Invalid(Fault),
    Ignore,
}

pub(super) enum Call {
    Initialize(Initialize),
    New(Setup),
    Load(Load),
    Prompt(Prompt),
}

#[derive(Deserialize)]
struct Envelope {
    jsonrpc: String,
    method: String,
    #[serde(default, deserialize_with = "present")]
    id: Option<RpcId>,
    params: Option<Box<RawValue>>,
}

fn present<'de, D: Deserializer<'de>>(de: D) -> Result<Option<RpcId>, D::Error> {
    RpcId::deserialize(de).map(Some)
}

impl Request {
    pub fn parse(buf: &[u8]) -> Self {
        let raw: &RawValue = match serde_json::from_slice(buf) {
            Ok(raw) => raw,
            Err(err) => return Self::Invalid(Fault::parse(err)),
        };
        if !raw.get().starts_with('{') {
            return Self::Invalid(Fault::invalid("expected a JSON-RPC object"));
        }
        let req: Envelope = match serde_json::from_str(raw.get()) {
            Ok(req) => req,
            Err(err) => return Self::Invalid(Fault::invalid(err)),
        };
        if req.jsonrpc != "2.0" {
            return Self::Invalid(Fault::invalid("expected JSON-RPC 2.0"));
        }
        if let Some(id) = &req.id
            && (id.get().len() > MAX_ID_BYTES
                || !matches!(
                    id.get().as_bytes().first(),
                    Some(b'"' | b'n' | b'-' | b'0'..=b'9')
                ))
        {
            return Self::Invalid(Fault::invalid("invalid request ID"));
        }
        let Envelope {
            method, id, params, ..
        } = req;
        let Some(id) = id else {
            return match method.as_str() {
                "session/cancel" => params_as(params).map_or(Self::Ignore, Self::Cancel),
                _ => Self::Ignore,
            };
        };
        let call = match method.as_str() {
            "initialize" => params_as(params).map(Call::Initialize),
            "session/new" => params_as(params).map(Call::New),
            "session/load" => params_as(params).map(Call::Load),
            "session/prompt" => params_as::<Prompt>(params)
                .and_then(Prompt::validate)
                .map(Call::Prompt),
            "session/cancel" => Err(Fault::invalid("session/cancel must be a notification")),
            _ => Err(Fault::method()),
        };
        Self::Call(id, call)
    }
}

fn params_as<T: DeserializeOwned>(params: Option<Box<RawValue>>) -> Result<T, Fault> {
    let raw = params
        .as_deref()
        .map(RawValue::get)
        .filter(|s| s.starts_with('{'))
        .ok_or_else(|| Fault::params("expected named params"))?;
    serde_json::from_str(raw).map_err(Fault::params)
}

#[derive(Debug, Serialize)]
pub(super) struct Fault {
    code: i32,
    message: String,
}

impl Fault {
    fn new(code: i32, msg: impl Into<String>) -> Self {
        Self {
            code,
            message: msg.into(),
        }
    }

    pub fn parse(err: impl std::fmt::Display) -> Self {
        Self::new(-32700, err.to_string())
    }

    pub fn invalid(err: impl std::fmt::Display) -> Self {
        Self::new(-32600, err.to_string())
    }

    pub fn method() -> Self {
        Self::new(-32601, "method not found")
    }

    pub fn params(err: impl std::fmt::Display) -> Self {
        Self::new(-32602, err.to_string())
    }

    pub fn session_not_found() -> Self {
        Self::new(-32002, "session not found")
    }

    pub fn capacity(max: usize) -> Self {
        // -32000 is reserved for ACP AuthRequired.
        Self::new(
            -32010,
            format!("ACP session capacity reached ({max} sessions)"),
        )
    }

    pub fn runtime(err: impl std::fmt::Display) -> Self {
        Self::new(-32603, err.to_string())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Initialize {
    pub protocol_version: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Setup {
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Target {
    pub session_id: String,
}

#[derive(Deserialize)]
pub(super) struct Load {
    #[serde(flatten)]
    pub target: Target,
    #[serde(flatten)]
    pub setup: Setup,
}

#[derive(Deserialize)]
pub(super) struct Prompt {
    #[serde(flatten)]
    pub target: Target,
    prompt: Vec<Block>,
    #[serde(skip)]
    pub cancelled: bool,
}

impl Prompt {
    fn validate(self) -> Result<Self, Fault> {
        if self.prompt.is_empty() {
            return Err(Fault::params("prompt must contain at least one block"));
        }
        if self.prompt.iter().any(|block| {
            matches!(block, Block::Resource { resource, .. }
                if resource.uri.trim().is_empty() || resource.blob.is_some())
        }) {
            return Err(Fault::params(
                "embedded resource must have a URI and text, not a blob",
            ));
        }
        crate::validate_images(self.prompt.iter().filter_map(|block| match block {
            Block::Image { data, mime_type } => Some((mime_type.as_str(), data.as_str())),
            _ => None,
        }))
        .map_err(Fault::params)?;
        Ok(self)
    }

    pub fn has_image(&self) -> bool {
        self.prompt.iter().any(|b| matches!(b, Block::Image { .. }))
    }

    pub fn message(self) -> Message {
        Message {
            role: Role::User,
            parts: self
                .prompt
                .into_iter()
                .map(|block| match block {
                    Block::Text { text } => ContentPart::Text(text),
                    Block::Resource { resource, name } => {
                        let label = match resource.name.or(name) {
                            Some(name) => format!("{name} ({})", resource.uri),
                            None => resource.uri,
                        };
                        ContentPart::Text(format!("{label}\n{}", resource.text))
                    }
                    Block::ResourceLink { uri, name } => {
                        ContentPart::Text(format!("{name} ({uri})"))
                    }
                    Block::Image { data, mime_type } => ContentPart::Image(ImageData {
                        data_b64: data,
                        media_type: mime_type,
                    }),
                })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    Resource {
        name: Option<String>,
        resource: Resource,
    },
    ResourceLink {
        uri: String,
        name: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Deserialize)]
struct Resource {
    uri: String,
    name: Option<String>,
    text: String,
    #[serde(default, deserialize_with = "present")]
    blob: Option<Box<RawValue>>,
}

#[derive(Serialize)]
struct Answer<'a> {
    jsonrpc: &'static str,
    id: Option<&'a RawValue>,
    #[serde(flatten)]
    body: Body,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Body {
    Result(Value),
    Error(Fault),
}

pub(super) async fn answer(
    tx: &Sender,
    id: Option<&RawValue>,
    result: Result<Value, Fault>,
) -> Result<(), ProtoError> {
    let msg = Answer {
        jsonrpc: "2.0",
        id,
        body: result.map_or_else(Body::Error, Body::Result),
    };
    let (flushed, rx) = oneshot::channel();
    tx.send(Frame {
        bytes: encode(&msg, MAX_LINE_BYTES)?,
        flushed: Some(flushed),
    })
    .await
    .map_err(|_| disconnected())?;
    rx.await.map_err(|_| disconnected())?;
    Ok(())
}

pub(super) async fn send(tx: &Sender, msg: &impl Serialize) -> Result<(), ProtoError> {
    let buf = encode(msg, MAX_LINE_BYTES)?;
    tx.send(buf.into()).await.map_err(|_| disconnected())?;
    Ok(())
}
