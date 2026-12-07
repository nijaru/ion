use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use ion_runtime::{
    CancellationToken, RestoreTools, RestoredTools, ToolContext, ToolError, ToolOutput,
    capture_limit,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    client::{Client, FRAME_LIMIT, Fault, Gate, Reply, Secrets},
    clip,
    config::{McpConfig, Server},
};
use crate::{CAP, ChildEnv};

const MAX_PAGES: usize = 16;
const MAX_TOOLS: usize = 512;
const CATALOG_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct McpManager {
    pub(super) servers: Arc<BTreeMap<String, Remote>>,
    pub(super) closed: CancellationToken,
}

pub(super) struct Remote {
    cfg: Server,
    env: ChildEnv,
    state: Mutex<State>,
    pub(super) identity: String,
}

#[derive(Default)]
struct State {
    conn: Option<Client>,
    tools: Option<Tools>,
}

type Tools = Arc<BTreeMap<String, Arc<Descriptor>>>;

#[derive(Serialize)]
pub(super) struct Descriptor {
    pub server: String,
    #[serde(rename = "remote_name")]
    pub name: String,
    #[serde(rename = "name")]
    pub ion_name: String,
    pub description: String,
    pub input_schema: Value,
}

impl McpManager {
    /// Stops new requests and joins the owned stdio subprocesses.
    pub async fn close(&self) -> Result<(), ToolError> {
        self.closed.cancel();
        let mut result = Ok(());
        for remote in self.servers.values() {
            let mut state = remote.state.lock().await;
            if let Some(client) = state.conn.take() {
                result = result.and(client.close().await);
            }
            state.tools = None;
        }
        result
    }

    pub(super) async fn call(
        &self,
        tool: &Descriptor,
        args: Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let remote = self
            .servers
            .get(&tool.server)
            .ok_or(Fault::Message("unknown MCP server"))?;
        let gate = Gate::new(&ctx.cancel, &self.closed);
        let mut state = gate.wait(remote.state.lock()).await?;
        if !state
            .tools
            .as_ref()
            .and_then(|tools| tools.get(&tool.ion_name))
            .is_some_and(|current| {
                current.name == tool.name && current.input_schema == tool.input_schema
            })
        {
            return Err(ToolError::InvalidArgs(
                "MCP tool changed after discovery".into(),
            ));
        }
        let mut client = remote.connect(&mut state, &gate).await?;
        let params = json!({"name": tool.name, "arguments": args});
        let reply = match client.request("tools/call", params, &gate).await {
            Ok(reply) => reply,
            Err(err) => return Err(request_failed(err, client.close().await)),
        };
        let res = match reply {
            Reply::Result(mut val) => {
                let is_error = val["isError"] == true;
                client.secrets.redact_value(&mut val);
                let val = val.to_string();
                let cap = capture_limit().min(FRAME_LIMIT);
                let model_view = clip(&val, ctx.byte_budget.min(CAP).min(cap)).into();
                let mut raw = val.into_bytes();
                let raw_truncated = raw.len() > cap;
                raw.truncate(cap);
                Ok(ToolOutput {
                    model_view,
                    raw: Some(raw),
                    raw_truncated,
                    is_error,
                    ..ToolOutput::default()
                })
            }
            Reply::Error(val) => Err(client.secrets.rpc_error(&val)),
        };
        state.conn = Some(client);
        res
    }

    pub(super) async fn descriptor(
        &self,
        name: &str,
        gate: &Gate<'_>,
    ) -> Result<Arc<Descriptor>, ToolError> {
        for (server, remote) in self.servers.iter() {
            if !belongs_to(name, server) {
                continue;
            }
            let state = gate.wait(remote.state.lock()).await?;
            if let Some(tool) = state.tools.as_ref().and_then(|tools| tools.get(name)) {
                return Ok(tool.clone());
            }
        }
        Err(ToolError::InvalidArgs(
            "unknown MCP tool; use mcp_search first".into(),
        ))
    }
}

/// A request error reads as a retryable effect until the connection also fails to
/// close; then both errors must surface together.
fn request_failed(err: ToolError, close: Result<(), ToolError>) -> ToolError {
    match close {
        Err(cleanup) => ToolError::Cleanup(format!("{err}; closing MCP connection: {cleanup}")),
        Ok(()) => err,
    }
}

impl RestoreTools for McpManager {
    fn restore(&self, names: Vec<String>) -> RestoredTools<'_> {
        Box::pin(async move {
            let gate = Gate::new(&self.closed, &self.closed);
            gate.check()?;
            let mut tools = Vec::new();
            let names: BTreeSet<_> = names
                .iter()
                .map(String::as_str)
                .filter(|n| n.starts_with("mcp__"))
                .collect();
            if names.len() > super::discovery::MAX_ACTIVE {
                return Err(ToolError::InvalidArgs("too many recorded MCP tools".into()));
            }
            for (server, remote) in self.servers.iter() {
                let wanted: Vec<_> = names
                    .iter()
                    .copied()
                    .filter(|name| belongs_to(name, server))
                    .collect();
                if wanted.is_empty() {
                    continue;
                }
                let listed = remote.list(server, true, &gate).await?;
                tools.extend(
                    wanted
                        .into_iter()
                        .filter_map(|name| listed.get(name))
                        .map(|tool| self.registration(tool.clone())),
                );
            }
            gate.check()?;
            Ok(tools)
        })
    }
}

impl McpManager {
    /// Stops new requests and joins the owned stdio subprocesses.
    pub async fn close(&self) -> Result<(), ToolError> {
        self.closed.cancel();
        let mut result = Ok(());
        for remote in self.servers.values() {
            let mut state = remote.state.lock().await;
            if let Some(client) = state.conn.take() {
                result = result.and(client.close().await);
            }
            state.tools = None;
        }
        result
    }

    pub(super) async fn call(
        &self,
        tool: &Descriptor,
        args: Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let remote = self
            .servers
            .get(&tool.server)
            .ok_or(Fault::Message("unknown MCP server"))?;
        let gate = Gate::new(&ctx.cancel, &self.closed);
        let mut state = gate.wait(remote.state.lock()).await?;
        if !state
            .tools
            .as_ref()
            .and_then(|tools| tools.get(&tool.ion_name))
            .is_some_and(|current| {
                current.name == tool.name && current.input_schema == tool.input_schema
            })
        {
            return Err(ToolError::InvalidArgs(
                "MCP tool changed after discovery".into(),
            ));
        }
        let mut client = remote.connect(&mut state, &gate).await?;
        let params = json!({"name": tool.name, "arguments": args});
        let reply = match client.request("tools/call", params, &gate).await {
            Ok(reply) => reply,
            Err(err) => return Err(request_failed(err, client.close().await)),
        };
        let res = match reply {
            Reply::Result(mut val) => {
                let is_error = val["isError"] == true;
                client.secrets.redact_value(&mut val);
                let val = val.to_string();
                let cap = capture_limit().min(FRAME_LIMIT);
                let model_view = clip(&val, ctx.byte_budget.min(CAP).min(cap)).into();
                let mut raw = val.into_bytes();
                let raw_truncated = raw.len() > cap;
                raw.truncate(cap);
                Ok(ToolOutput {
                    model_view,
                    raw: Some(raw),
                    raw_truncated,
                    is_error,
                    ..ToolOutput::default()
                })
            }
            Reply::Error(val) => Err(client.secrets.rpc_error(&val)),
        };
        state.conn = Some(client);
        res
    }

    pub(super) async fn descriptor(
        &self,
        name: &str,
        gate: &Gate<'_>,
    ) -> Result<Arc<Descriptor>, ToolError> {
        for (server, remote) in self.servers.iter() {
            if !belongs_to(name, server) {
                continue;
            }
            let state = gate.wait(remote.state.lock()).await?;
            if let Some(tool) = state.tools.as_ref().and_then(|tools| tools.get(name)) {
                return Ok(tool.clone());
            }
        }
        Err(ToolError::InvalidArgs(
            "unknown MCP tool; use mcp_search first".into(),
        ))
    }
}
fn belongs_to(name: &str, server: &str) -> bool {
    name.strip_prefix("mcp__")
        .and_then(|s| s.strip_prefix(server))
        .and_then(|s| s.strip_prefix("__"))
        .is_some_and(|s| !s.is_empty() && !s.starts_with('_'))
}

impl Remote {
    async fn connect(&self, state: &mut State, gate: &Gate<'_>) -> Result<Client, ToolError> {
        gate.check()?;
        if let Some(mut client) = state.conn.take() {
            if !client.dead().await {
                return Ok(client);
            }
            client.close().await?;
        }
        Client::connect(&self.cfg, &self.env, gate).await
    }

    pub async fn list(
        &self,
        server: &str,
        refresh: bool,
        gate: &Gate<'_>,
    ) -> Result<Tools, ToolError> {
        let mut state = gate.wait(self.state.lock()).await?;
        if !refresh
            && let Some(conn) = &mut state.conn
            && !conn.dead().await
            && let Some(tools) = &state.tools
        {
            return Ok(tools.clone());
        }
        let mut client = self.connect(&mut state, gate).await?;
        match list(&mut client, server, gate).await {
            Ok(tools) => {
                let tools = Arc::new(tools);
                state.tools = Some(tools.clone());
                state.conn = Some(client);
                Ok(tools)
            }
            Err(err) => {
                client.close().await?;
                Err(err)
            }
        }
    }
}

async fn list(
    client: &mut Client,
    server: &str,
    gate: &Gate<'_>,
) -> Result<BTreeMap<String, Arc<Descriptor>>, ToolError> {
    let mut out = BTreeMap::new();
    let mut cursors = BTreeSet::new();
    let mut params = json!({});
    let mut size = 0;
    for _ in 0..MAX_PAGES {
        let val = match client.request("tools/list", params, gate).await? {
            Reply::Result(val) => val,
            Reply::Error(err) => return Err(client.secrets.rpc_error(&err)),
        };
        let tools = val["tools"]
            .as_array()
            .ok_or(Fault::Message("invalid MCP tools/list result"))?;
        if tools.len() > MAX_TOOLS - out.len() {
            return Err(Fault::Message("MCP server exceeded the tool count limit").into());
        }
        for tool in tools {
            let (tool, bytes) = Descriptor::parse(server, tool, &client.secrets)?;
            size += bytes;
            if size > CATALOG_BYTES {
                return Err(Fault::Message("MCP catalog exceeds the byte limit").into());
            }
            let key = tool.ion_name.clone();
            if out.insert(key, Arc::new(tool)).is_some() {
                return Err(Fault::Message("MCP tool names collide after namespacing").into());
            }
        }
        match &val["nextCursor"] {
            Value::Null => return Ok(out),
            Value::String(s) if !s.is_empty() && s.len() <= 4096 && cursors.insert(s.clone()) => {
                params = json!({"cursor":s});
            }
            _ => return Err(Fault::Message("invalid or repeated MCP tools/list cursor").into()),
        }
    }
    Err(Fault::Message("MCP server exceeded the tools/list page limit").into())
}

impl Descriptor {
    fn parse(server: &str, val: &Value, secrets: &Secrets) -> Result<(Self, usize), Fault> {
        let name = val["name"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or(Fault::Message("invalid MCP tool name"))?;
        if secrets.contains(name) {
            return Err(Fault::Message(
                "MCP tool name contains a configured credential",
            ));
        }
        let mut suffix = String::with_capacity(name.len());
        for ch in name.chars() {
            suffix.push(if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '_'
            });
        }
        // A suffix starting with '_' could make the server/tool boundary ambiguous.
        let suffix = suffix.trim_start_matches('_');
        let ion_name = format!("mcp__{server}__{suffix}");
        if suffix.is_empty() || ion_name.len() > 64 {
            return Err(Fault::Message("invalid namespaced MCP tool name"));
        }
        let mut input_schema = val["inputSchema"].clone();
        if !input_schema.is_object() || input_schema["type"] != "object" {
            return Err(Fault::Message("invalid MCP tool input schema"));
        }
        secrets.redact_value(&mut input_schema);
        let bytes = input_schema.to_string().len();
        if bytes > 8 * 1024 {
            return Err(Fault::Message(
                "MCP tool input schema exceeds the byte limit",
            ));
        }
        let description = match &val["description"] {
            Value::String(s) => secrets.redact(s, 1024).into_owned(),
            Value::Null => String::new(),
            _ => return Err(Fault::Message("invalid MCP tool description")),
        };
        let bytes = bytes + name.len() + description.len() + ion_name.len() + server.len();
        Ok((
            Self {
                server: server.into(),
                name: name.into(),
                ion_name,
                description,
                input_schema,
            },
            bytes,
        ))
    }
}

mod tests {
    use super::*;

    #[test]
    fn a_failed_request_and_close_surface_both_errors() {
        let err = request_failed(
            ToolError::Failed("MCP RPC error: boom".into()),
            Err(ToolError::Cleanup("could not reap MCP subprocess".into())),
        );
        let ToolError::Cleanup(msg) = &err else {
            panic!("expected a cleanup failure: {err}");
        };
        assert!(msg.contains("MCP RPC error: boom"), "{msg}");
        assert!(msg.contains("closing MCP connection"), "{msg}");
        assert!(msg.contains("could not reap MCP subprocess"), "{msg}");
    }

    #[test]
    fn a_clean_close_keeps_the_request_error_alone() {
        let err = request_failed(ToolError::Failed("transport lost".into()), Ok(()));
        assert!(matches!(err, ToolError::Failed(msg) if msg == "transport lost"));
    }
}
