use std::{borrow::Cow, collections::BTreeMap, future::Future, time::Duration};

use ion_agent::{CancellationToken, ToolError};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};

use super::{clip, config, http::Http, stdio::Stdio};

pub(super) const FRAME_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const PROTOCOL: &str = "2025-03-26";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const OP_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug)]
pub(super) enum Fault {
    Message(&'static str),
    Transport(String),
}

impl Fault {
    pub(super) fn message(self) -> String {
        match self {
            Self::Message(msg) => msg.into(),
            Self::Transport(msg) => msg,
        }
    }
}

impl From<Fault> for ToolError {
    fn from(err: Fault) -> Self {
        Self::Failed(err.message())
    }
}

pub(super) enum Reply {
    Result(Value),
    Error(Value),
}

#[derive(Default)]
pub(super) struct Frame {
    pub reply: Option<Reply>,
    pub responses: Vec<Value>,
}

pub(super) fn decode(buf: &[u8], id: Option<u64>, strict: bool) -> Result<Frame, Fault> {
    let text = str::from_utf8(buf).map_err(|_| Fault::Message("invalid UTF-8 in MCP message"))?;
    let msg: Value =
        serde_json::from_str(text).map_err(|_| Fault::Message("malformed MCP JSON"))?;
    let mut frame = Frame::default();
    match msg {
        Value::Array(msgs) if !msgs.is_empty() => {
            for msg in msgs {
                frame.push(msg, id, strict)?;
            }
        }
        msg => frame.push(msg, id, strict)?,
    }
    Ok(frame)
}

impl Frame {
    fn push(&mut self, mut msg: Value, id: Option<u64>, strict: bool) -> Result<(), Fault> {
        let obj = msg
            .as_object_mut()
            .ok_or(Fault::Message("invalid MCP message"))?;
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(Fault::Message("invalid MCP JSON-RPC version"));
        }
        if let Some(method) = obj.get("method").and_then(Value::as_str) {
            if let Some(id) = obj.get("id") {
                self.responses.push(match method {
                    "ping" => json!({"jsonrpc":"2.0", "id":id, "result":{}}),
                    _ => json!({"jsonrpc":"2.0", "id":id,
                        "error":{"code":-32601,"message":"Method not found"}}),
                });
            }
            return Ok(());
        }
        // Some servers stringify numeric IDs. Don't alias distinct strings like "01".
        let matches = id.zip(obj.get("id")).is_some_and(|(id, got)| {
            got.as_u64() == Some(id) || got.as_str().is_some_and(|s| s == id.to_string())
        });
        if !matches {
            return if strict {
                Err(Fault::Message("unexpected MCP response ID"))
            } else {
                Ok(())
            };
        }
        let reply = match (obj.remove("result"), obj.remove("error")) {
            (Some(val), None) if val.is_object() => Reply::Result(val),
            (None, Some(err)) if err["code"].as_i64().is_some() && err["message"].is_string() => {
                Reply::Error(err)
            }
            _ => return Err(Fault::Message("invalid MCP JSON-RPC reply")),
        };
        if self.reply.replace(reply).is_some() {
            return Err(Fault::Message("duplicate MCP reply"));
        }
        Ok(())
    }
}

pub(super) fn encode(msg: &Value) -> Result<Vec<u8>, Fault> {
    let buf = serde_json::to_vec(msg).map_err(|_| Fault::Message("invalid MCP request"))?;
    if buf.len() >= FRAME_LIMIT {
        return Err(Fault::Message("MCP request exceeds the byte limit"));
    }
    Ok(buf)
}

pub(super) struct Gate<'a> {
    cancel: &'a CancellationToken,
    close: &'a CancellationToken,
    end: Instant,
}

impl<'a> Gate<'a> {
    pub fn new(cancel: &'a CancellationToken, close: &'a CancellationToken) -> Self {
        Self {
            cancel,
            close,
            end: Instant::now() + OP_TIMEOUT,
        }
    }

    pub async fn wait<T>(&self, run: impl Future<Output = T>) -> Result<T, ToolError> {
        let end = self.end.min(Instant::now() + REQUEST_TIMEOUT);
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(ToolError::Cancelled),
            () = self.close.cancelled() => Err(Fault::Message("MCP manager is closed").into()),
            // A queued launch or write can become ready alongside its deadline.
            // timeout_at polls the operation first and could start it too late.
            () = sleep_until(end) => Err(Fault::Message("MCP request timed out").into()),
            out = run => Ok(out),
        }
    }

    pub fn check_open(&self) -> Result<(), ToolError> {
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if self.close.is_cancelled() {
            return Err(Fault::Message("MCP manager is closed").into());
        }
        Ok(())
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.end
    }

    pub fn check(&self) -> Result<(), ToolError> {
        self.check_open()?;
        if self.expired() {
            return Err(Fault::Message("MCP operation timed out").into());
        }
        Ok(())
    }
}

enum Link {
    Stdio(Box<Stdio>),
    Http(Http),
}

pub(super) struct Client {
    link: Link,
    next: u64,
    pub secrets: Secrets,
}

impl Client {
    pub async fn connect(
        cfg: &config::Server,
        env: &crate::ChildEnv,
        policy: &ion_agent::Policy,
        gate: &Gate<'_>,
    ) -> Result<Self, ToolError> {
        gate.check()?;
        let (link, secrets) = match cfg {
            config::Server::Stdio(cfg) => {
                let env = super::stdio::environment(cfg, env);
                let mut secrets = Secrets::default();
                for (key, val) in env
                    .iter()
                    .filter_map(|(k, v)| Some((k.as_str(), v.to_str()?)))
                {
                    if is_redactable_env(key, val) {
                        secrets.add(val);
                    }
                }
                (
                    Link::Stdio(Box::new(gate.wait(Stdio::new(cfg, &env, policy)).await??)),
                    secrets,
                )
            }
            config::Server::Http(cfg) => {
                let (link, secrets) = Http::new(cfg)?;
                (Link::Http(link), secrets)
            }
        };
        let mut client = Self {
            link,
            next: 1,
            secrets,
        };
        if let Err(err) = client.initialize(gate).await {
            return Err(request_failed(err, client.close().await));
        }
        Ok(client)
    }

    async fn initialize(&mut self, gate: &Gate<'_>) -> Result<(), ToolError> {
        let val = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL,
                    "clientInfo": {"name":"ion", "version":env!("CARGO_PKG_VERSION")},
                    "capabilities": {}
                }),
                gate,
            )
            .await?;
        let Reply::Result(val) = val else {
            return Err(Fault::Message("MCP initialization was rejected").into());
        };
        if val["protocolVersion"] != PROTOCOL {
            return Err(Fault::Message("unsupported MCP protocol version").into());
        }
        self.exchange(
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
            None,
            gate,
        )
        .await?;
        Ok(())
    }

    pub async fn dead(&mut self) -> bool {
        match &mut self.link {
            Link::Stdio(link) => link.dead().await,
            Link::Http(_) => false,
        }
    }

    pub async fn shutdown(mut self) -> Result<(), ToolError> {
        if let Link::Stdio(link) = &mut self.link {
            link.finish().await;
        }
        self.close().await
    }

    pub async fn close(self) -> Result<(), ToolError> {
        match self.link {
            Link::Stdio(link) => link
                .close()
                .await
                .map_err(|err| ToolError::Cleanup(err.message())),
            Link::Http(link) => {
                link.close().await;
                Ok(())
            }
        }
    }

    pub async fn request(
        &mut self,
        method: &str,
        params: Value,
        gate: &Gate<'_>,
    ) -> Result<Reply, ToolError> {
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or(Fault::Message("MCP request ID exhausted"))?;
        let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        self.exchange(msg, Some(id), gate)
            .await?
            .ok_or_else(|| Fault::Message("missing MCP reply").into())
    }

    async fn exchange(
        &mut self,
        msg: Value,
        id: Option<u64>,
        gate: &Gate<'_>,
    ) -> Result<Option<Reply>, ToolError> {
        gate.check()?;
        let buf = encode(&msg)?;
        let mut sent = false;
        let is_call = msg["method"] == "tools/call";
        let result = match &mut self.link {
            Link::Stdio(link) => gate.wait(link.exchange(buf, id, &mut sent)).await,
            Link::Http(link) => {
                gate.wait(link.exchange(
                    buf,
                    id,
                    msg["method"] == "initialize",
                    &mut sent,
                    &self.secrets,
                ))
                .await
            }
        };
        match result {
            Ok(Ok(Some(Reply::Result(ref val)))) if is_call && !complete_call(val) => {
                Err(unobserved("invalid MCP tools/call result"))
            }
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(err)) if is_call && sent => Err(unobserved(err.message())),
            Ok(Err(err)) => Err(err.into()),
            Err(err) if is_call && sent => {
                if let Some(id) = id {
                    self.cancel(id).await;
                }
                Err(unobserved(&err))
            }
            Err(err) => Err(err),
        }
    }

    async fn cancel(&mut self, id: u64) {
        let msg = json!({
            "jsonrpc":"2.0", "method":"notifications/cancelled",
            "params":{"requestId":id, "reason":"cancelled"}
        });
        let Ok(buf) = encode(&msg) else { return };
        let mut sent = false;
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            match &mut self.link {
                Link::Stdio(link) => {
                    link.send(buf, &mut sent).await?;
                    link.reply(id).await.map(|_| ())
                }
                Link::Http(link) => link.notify(buf, &self.secrets).await,
            }
        })
        .await;
    }
}

// Validate the outcome without round-tripping away extension fields in the artifact.
// Some servers omit content for structured-only results.
fn complete_call(val: &Value) -> bool {
    if val.get("resultType").is_some_and(|kind| kind != "complete")
        || val.get("isError").is_some_and(|flag| !flag.is_boolean())
        || val
            .get("structuredContent")
            .is_some_and(|data| !data.is_object())
    {
        return false;
    }
    match val.get("content") {
        Some(Value::Array(blocks)) => blocks.iter().all(valid_block),
        Some(_) => false,
        None => val.get("structuredContent").is_some(),
    }
}

fn valid_block(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("text") => block["text"].is_string(),
        Some("image" | "audio") => block["data"].is_string() && block["mimeType"].is_string(),
        Some("resource_link") => block["uri"].is_string() && block["name"].is_string(),
        Some("resource") => {
            let resource = &block["resource"];
            resource["uri"].is_string()
                && (resource["text"].is_string() || resource["blob"].is_string())
        }
        // Keep extension blocks in the artifact even if we cannot display them.
        Some(kind) => !kind.trim().is_empty(),
        None => false,
    }
}

#[test]
fn recognized_blocks_require_their_payload_fields() {
    for block in [
        json!({"type":"text","text":42}),
        json!({"type":"image","data":"YWJj"}),
        json!({"type":"audio","mimeType":"audio/wav"}),
        json!({"type":"resource_link","uri":"docs://guide"}),
        json!({"type":"resource","resource":{"text":"notes"}}),
        json!({"type":"resource","resource":{"uri":"docs://guide","blob":false}}),
    ] {
        assert!(!complete_call(&json!({"content":[block]})), "{block}");
    }
    assert!(complete_call(&json!({"content":[
        {"type":"resource_link","uri":"docs://guide","name":"Guide"},
        {"type":"resource","resource":{"uri":"docs://guide","text":"notes"}},
        {"type":"resource","resource":{"uri":"docs://guide","blob":"YWJj"}},
        {"type":"audio","mimeType":"audio/wav","data":"YWJj"},
        {"type":"extension"}
    ]})));
}

fn unobserved(err: impl std::fmt::Display) -> ToolError {
    ToolError::Unknown(format!("MCP tool outcome was not observed ({err})"))
}

/// A failed initialize, list, or request reads as a retryable effect until the
/// connection also fails to close; then both errors must surface together.
pub(super) fn request_failed(err: ToolError, close: Result<(), ToolError>) -> ToolError {
    match close {
        Err(cleanup) => ToolError::Cleanup(format!("{err}; closing MCP connection: {cleanup}")),
        Ok(()) => err,
    }
}

#[derive(Default)]
pub(super) struct Secrets(BTreeMap<u8, Vec<String>>);

impl Secrets {
    pub fn header(&mut self, s: &str) {
        self.add(s);
        self.add(s.trim());
        if let Some((scheme, val)) = s.split_once(' ')
            && ["bearer", "basic", "token"]
                .iter()
                .any(|item| item.eq_ignore_ascii_case(scheme))
        {
            self.add(val.trim());
        }
    }

    pub fn add(&mut self, s: &str) {
        self.insert(s);
        let quoted = Value::String(s.into()).to_string();
        self.insert(&quoted[1..quoted.len() - 1]);
    }

    fn insert(&mut self, s: &str) {
        if let Some(&first) = s.as_bytes().first() {
            let vals = self.0.entry(first).or_default();
            if !vals.iter().any(|v| v == s) {
                vals.push(s.into());
            }
        }
    }

    pub fn contains(&self, s: &str) -> bool {
        self.0.values().flatten().any(|needle| s.contains(needle))
    }

    pub fn redact<'a>(&self, s: &'a str, cap: usize) -> Cow<'a, str> {
        if !self.contains(s) {
            return Cow::Borrowed(clip(s, cap));
        }
        let mut out = String::new();
        let mut rest = s;
        while let Some(ch) = rest.chars().next() {
            if out.len() >= cap {
                break;
            }
            let len = self
                .0
                .get(&rest.as_bytes()[0])
                .into_iter()
                .flatten()
                .filter(|v| rest.starts_with(v.as_str()))
                .map(String::len)
                .max();
            if let Some(n) = len {
                out.push_str("[REDACTED]");
                rest = &rest[n..];
            } else {
                out.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        out.truncate(out.floor_char_boundary(cap.min(out.len())));
        Cow::Owned(out)
    }

    pub fn contains_key(&self, val: &Value) -> bool {
        if self.0.is_empty() {
            return false;
        }
        match val {
            Value::Array(items) => items.iter().any(|v| self.contains_key(v)),
            Value::Object(obj) => obj
                .iter()
                .any(|(k, v)| self.contains(k) || self.contains_key(v)),
            _ => false,
        }
    }

    pub fn redact_value_strings(&self, val: &mut Value) {
        if self.0.is_empty() {
            return;
        }
        match val {
            Value::String(s) => {
                if let Cow::Owned(out) = self.redact(s, FRAME_LIMIT) {
                    *s = out;
                }
            }
            Value::Array(items) => {
                for val in items {
                    self.redact_value_strings(val);
                }
            }
            Value::Object(obj) => {
                for val in obj.values_mut() {
                    self.redact_value_strings(val);
                }
            }
            _ => {}
        }
    }

    pub fn redact_value(&self, val: &mut Value) {
        if self.0.is_empty() {
            return;
        }
        match val {
            Value::String(s) => {
                if let Cow::Owned(out) = self.redact(s, FRAME_LIMIT) {
                    *s = out;
                }
            }
            Value::Array(items) => {
                for val in items {
                    self.redact_value(val);
                }
            }
            Value::Object(obj) => {
                for (key, mut val) in std::mem::take(obj) {
                    self.redact_value(&mut val);
                    obj.insert(self.redact(&key, FRAME_LIMIT).into_owned(), val);
                }
            }
            _ => {}
        }
    }

    pub fn rpc_error(&self, val: &Value) -> ToolError {
        let msg = self.redact(val["message"].as_str().unwrap_or_default(), 1024);
        ToolError::Failed(format!("MCP RPC error: {msg}"))
    }
}

#[cfg(all(test, unix))]
#[path = "client_tests.rs"]
mod tests;

fn is_redactable_env(key: &str, val: &str) -> bool {
    if val.len() < 4
        || matches!(
            val.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off"
        )
    {
        return false;
    }
    if key.starts_with("LC_") || key.starts_with("XDG_") {
        return false;
    }
    !matches!(
        key,
        "NO_COLOR"
            | "FORCE_COLOR"
            | "CLICOLOR"
            | "CLICOLOR_FORCE"
            | "COLORTERM"
            | "TERM"
            | "LANG"
            | "TZ"
            | "PATH"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "SHELL"
            | "PWD"
            | "EDITOR"
            | "VISUAL"
            | "PAGER"
            | "RUST_LOG"
            | "RUST_BACKTRACE"
            | "NODE_ENV"
            | "PYTHONUNBUFFERED"
            | "PYTHONDONTWRITEBYTECODE"
    )
}
