use std::{borrow::Cow, collections::BTreeMap, future::Future, time::Duration};

use ion_runtime::{CancellationToken, ToolError};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::{clip, config, http::Http, stdio::Stdio};

pub(super) const FRAME_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const PROTOCOL: &str = "2025-03-26";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const OP_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug)]
pub(super) struct Fault(pub &'static str);

impl From<Fault> for ToolError {
    fn from(err: Fault) -> Self {
        Self::Failed(err.0.into())
    }
}

pub(super) enum Reply {
    Result(Value),
    Error(Value),
}

pub(super) fn decode(buf: &[u8], id: u64) -> Result<Option<Reply>, Fault> {
    let text = str::from_utf8(buf).map_err(|_| Fault("invalid UTF-8 in MCP message"))?;
    let msg: Value = serde_json::from_str(text).map_err(|_| Fault("malformed MCP JSON"))?;
    match msg {
        Value::Array(msgs) if !msgs.is_empty() => {
            let mut found = None;
            for msg in msgs {
                if let Some(reply) = reply(msg, id)?
                    && found.replace(reply).is_some()
                {
                    return Err(Fault("duplicate MCP reply"));
                }
            }
            Ok(found)
        }
        msg => reply(msg, id),
    }
}

fn reply(mut msg: Value, id: u64) -> Result<Option<Reply>, Fault> {
    let obj = msg.as_object_mut().ok_or(Fault("invalid MCP message"))?;
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(Fault("invalid MCP JSON-RPC version"));
    }
    if obj.get("method").and_then(Value::as_str).is_some() {
        return Ok(None);
    }
    if obj.get("id").and_then(Value::as_u64) != Some(id) {
        return Ok(None);
    }
    match (obj.remove("result"), obj.remove("error")) {
        (Some(val), None) if val.is_object() => Ok(Some(Reply::Result(val))),
        (None, Some(err)) if err["code"].as_i64().is_some() && err["message"].is_string() => {
            Ok(Some(Reply::Error(err)))
        }
        _ => Err(Fault("invalid MCP JSON-RPC reply")),
    }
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
            () = self.close.cancelled() => Err(Fault("MCP manager is closed").into()),
            out = timeout_at(end, run) => out.map_err(|_| Fault("MCP request timed out").into()),
        }
    }

    pub fn check(&self) -> Result<(), ToolError> {
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if self.close.is_cancelled() {
            return Err(Fault("MCP manager is closed").into());
        }
        if Instant::now() >= self.end {
            return Err(Fault("MCP operation timed out").into());
        }
        Ok(())
    }
}

enum Link {
    Stdio(Stdio),
    Http(Http),
}

pub(super) struct Client {
    link: Link,
    next: u64,
    pub secrets: Secrets,
}

impl Client {
    pub async fn connect(cfg: &config::Server, gate: &Gate<'_>) -> Result<Self, ToolError> {
        gate.check()?;
        let (link, secrets) = match cfg {
            config::Server::Stdio(cfg) => {
                let env = super::stdio::environment(cfg);
                let mut secrets = Secrets::default();
                for val in env.iter().filter_map(|(_, val)| val.to_str()) {
                    secrets.add(val);
                }
                (Link::Stdio(Stdio::new(cfg, &env)?), secrets)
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
        let init = client.initialize(gate).await;
        if let Err(err) = init {
            client.close().await?;
            return Err(err);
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
            return Err(Fault("MCP initialization was rejected").into());
        };
        if val["protocolVersion"] != PROTOCOL {
            return Err(Fault("unsupported MCP protocol version").into());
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

    pub async fn close(self) -> Result<(), ToolError> {
        if let Link::Stdio(link) = self.link {
            link.close()
                .await
                .map_err(|err| ToolError::Cleanup(err.0.into()))?;
        }
        Ok(())
    }

    pub async fn request(
        &mut self,
        method: &str,
        params: Value,
        gate: &Gate<'_>,
    ) -> Result<Reply, ToolError> {
        let id = self.next;
        self.next = id.checked_add(1).ok_or(Fault("MCP request ID exhausted"))?;
        let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        self.exchange(msg, Some(id), gate)
            .await?
            .ok_or_else(|| Fault("missing MCP reply").into())
    }

    async fn exchange(
        &mut self,
        msg: Value,
        id: Option<u64>,
        gate: &Gate<'_>,
    ) -> Result<Option<Reply>, ToolError> {
        gate.check()?;
        let reply = match &mut self.link {
            Link::Stdio(link) => gate.wait(link.exchange(&msg, id)).await?,
            Link::Http(link) => gate.wait(link.exchange(&msg, id)).await?,
        };
        Ok(reply?)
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
        if let Some(&first) = s.as_bytes().first() {
            let vals = self.0.entry(first).or_default();
            if !vals.iter().any(|v| v == s) {
                vals.push(s.into());
            }
        }
    }

    fn redact<'a>(&self, s: &'a str, cap: usize) -> Cow<'a, str> {
        if !self.0.values().flatten().any(|needle| s.contains(needle)) {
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

    pub fn redact_result(&self, val: &mut Value) {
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
                    self.redact_result(val);
                }
            }
            Value::Object(obj) => {
                for (key, mut val) in std::mem::take(obj) {
                    self.redact_result(&mut val);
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
