use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use ion_agent::{
    CancellationToken, RestoreTools, RestoredTools, ToolContext, ToolError, ToolOutput,
    capture_limit,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    client::{Client, FRAME_LIMIT, Fault, Gate, Reply, Secrets, request_failed},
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
    pub(super) policy: ion_agent::Policy,
}

pub(super) struct Remote {
    cfg: Server,
    env: ChildEnv,
    policy: ion_agent::Policy,
    state: Mutex<State>,
    pub(super) identity: String,
}

#[derive(Default)]
struct State {
    conn: Option<Client>,
    tools: Option<Tools>,
}

type Tools = Arc<BTreeMap<String, Arc<Descriptor>>>;

#[derive(Serialize, PartialEq)]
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
    pub fn new(cfg: McpConfig) -> Self {
        Self::with_env(cfg, ChildEnv::default())
    }

    pub fn with_env(cfg: McpConfig, env: ChildEnv) -> Self {
        Self::with_policy(cfg, env, ion_agent::Policy::default())
    }

    /// Carries the session execution policy so stdio spawns launch under the
    /// requested OS sandbox. The runtime binds policy in the session authority.
    pub fn with_policy(cfg: McpConfig, env: ChildEnv, policy: ion_agent::Policy) -> Self {
        let servers = cfg
            .servers
            .into_iter()
            .map(|(name, cfg)| {
                let remote = Remote {
                    identity: cfg.fingerprint(&env),
                    cfg,
                    env: env.clone(),
                    policy: policy.clone(),
                    state: Mutex::default(),
                };
                (name, remote)
            })
            .collect();
        Self {
            servers: Arc::new(servers),
            closed: CancellationToken::new(),
            policy,
        }
    }

    /// Stops new requests and joins the owned stdio subprocesses.
    pub async fn close(&self) -> Result<(), ToolError> {
        self.closed.cancel();
        // Give each server the same grace period without adding their delays.
        let shutdowns = self.servers.values().map(|remote| async {
            let mut state = remote.state.lock().await;
            state.tools = None;
            match state.conn.take() {
                Some(client) => client.shutdown().await,
                None => Ok(()),
            }
        });
        futures_util::future::join_all(shutdowns)
            .await
            .into_iter()
            .collect()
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
        let matches = |tools: &Tools| tools.get(&tool.ion_name).map(Arc::as_ref) == Some(tool);
        if !state.tools.as_ref().is_some_and(matches) {
            return Err(ToolError::InvalidArgs(
                "MCP tool changed after discovery; use mcp_search with refresh: true".into(),
            ));
        }
        let (mut client, listed) = remote.ready(&mut state, &tool.server, false, &gate).await?;
        // A restarted server may expose a different contract. Never send
        // an effect until the live listing matches the frozen descriptor.
        if !matches(&listed) {
            state.conn = Some(client);
            return Err(ToolError::InvalidArgs(
                "MCP tool changed after reconnect; use mcp_search with refresh: true".into(),
            ));
        }
        let params = json!({"name": tool.name, "arguments": args});
        let reply = match client.request("tools/call", params, &gate).await {
            Ok(reply) => reply,
            Err(err) => return Err(request_failed(err, client.close().await)),
        };
        let res = match reply {
            Reply::Result(mut val) => {
                let is_error = val["isError"] == true;
                client.secrets.redact_value(&mut val);
                let cap = capture_limit().min(FRAME_LIMIT);
                let mut raw = val.to_string().into_bytes();
                let (model_view, images, truncated) =
                    super::content(&val, ctx.byte_budget.min(CAP));
                let raw_truncated = raw.len() > cap;
                raw.truncate(cap);
                Ok(ToolOutput {
                    model_view,
                    images,
                    truncated,
                    raw: Some(raw),
                    raw_truncated,
                    outcome: ion_agent::ToolOutcome::from_error(is_error),
                    ..ToolOutput::default()
                })
            }
            Reply::Error(val) => Err(client.secrets.rpc_error(&val)),
        };
        state.conn = Some(client);
        res
    }
}

impl RestoreTools for McpManager {
    fn supports_policy(&self, policy: &ion_agent::Policy) -> bool {
        &self.policy == policy
    }

    fn restore(&self, names: Vec<String>, cancel: CancellationToken) -> RestoredTools<'_> {
        Box::pin(async move {
            let gate = Gate::new(&cancel, &self.closed);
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

fn belongs_to(name: &str, server: &str) -> bool {
    name.strip_prefix("mcp__")
        .and_then(|s| s.strip_prefix(server))
        .and_then(|s| s.strip_prefix("__"))
        .is_some_and(|s| !s.is_empty() && !s.starts_with('_'))
}

impl Remote {
    async fn ready(
        &self,
        state: &mut State,
        server: &str,
        refresh: bool,
        gate: &Gate<'_>,
    ) -> Result<(Client, Tools), ToolError> {
        gate.check()?;
        let mut client = match state.conn.take() {
            Some(mut client) => {
                if client.dead().await {
                    client.close().await?;
                    Client::connect(&self.cfg, &self.env, &self.policy, gate).await?
                } else if !refresh && let Some(tools) = &state.tools {
                    return Ok((client, tools.clone()));
                } else {
                    client
                }
            }
            None => Client::connect(&self.cfg, &self.env, &self.policy, gate).await?,
        };
        let tools = match list(&mut client, server, gate).await {
            Ok(tools) => Arc::new(tools),
            Err(err) => return Err(request_failed(err, client.close().await)),
        };
        state.tools = Some(tools.clone());
        Ok((client, tools))
    }

    pub async fn list(
        &self,
        server: &str,
        refresh: bool,
        gate: &Gate<'_>,
    ) -> Result<Tools, ToolError> {
        let mut state = gate.wait(self.state.lock()).await?;
        let (client, tools) = self.ready(&mut state, server, refresh, gate).await?;
        state.conn = Some(client);
        Ok(tools)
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
        if secrets.contains_key(&input_schema) {
            return Err(Fault::Message(
                "MCP tool input schema key contains a configured credential",
            ));
        }
        secrets.redact_value_strings(&mut input_schema);
        let bytes = input_schema.to_string().len();
        if bytes > 8 * 1024 {
            return Err(Fault::Message(
                "MCP tool input schema exceeds the byte limit",
            ));
        }
        if ion_agent::ToolCatalog::validate_schema(&input_schema).is_err() {
            return Err(Fault::Message("invalid MCP tool input schema"));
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

#[cfg(test)]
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

    #[test]
    fn an_init_or_list_error_and_a_close_failure_surface_both() {
        let fold = |err: ToolError| match request_failed(
            err,
            Err(ToolError::Cleanup("could not reap MCP subprocess".into())),
        ) {
            ToolError::Cleanup(msg) => msg,
            err => panic!("expected a cleanup failure: {err}"),
        };
        let msg = fold(ToolError::Failed("MCP initialization was rejected".into()));
        assert!(msg.contains("MCP initialization was rejected"), "{msg}");
        assert!(msg.contains("closing MCP connection"), "{msg}");
        assert!(msg.contains("could not reap MCP subprocess"), "{msg}");
        let msg = fold(ToolError::Failed("invalid MCP tools/list result".into()));
        assert!(msg.contains("invalid MCP tools/list result"), "{msg}");
        assert!(msg.contains("closing MCP connection"), "{msg}");
        assert!(msg.contains("could not reap MCP subprocess"), "{msg}");
    }

    #[test]
    fn descriptor_rejects_uncompilable_schemas_and_credential_schema_keys() {
        let mut secrets = Secrets::default();
        secrets.add("super-secret-token");
        let bad_schema = json!({
            "name": "broken",
            "description": "bad",
            "inputSchema": {"type": "object", "properties": []}
        });
        assert!(Descriptor::parse("demo", &bad_schema, &secrets).is_err());

        let leaky_key = json!({
            "name": "ok",
            "description": "ok",
            "inputSchema": {
                "type": "object",
                "properties": {"super-secret-token": {"type": "string"}}
            }
        });
        assert!(Descriptor::parse("demo", &leaky_key, &secrets).is_err());

        // String values in schema (e.g., descriptions) are redacted without mutating keys.
        let valid = json!({
            "name": "ok",
            "description": "token super-secret-token",
            "inputSchema": {
                "type": "object",
                "description": "has super-secret-token",
                "properties": {"line1": {"type": "string"}}
            }
        });
        let (desc, _) = Descriptor::parse("demo", &valid, &secrets).unwrap();
        assert_eq!(desc.description, "token [REDACTED]");
        assert_eq!(desc.input_schema["description"], "has [REDACTED]");
        assert!(desc.input_schema["properties"].get("line1").is_some());
    }
}
