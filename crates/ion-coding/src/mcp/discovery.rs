use std::{collections::BTreeSet, sync::Arc};

use ion_runtime::{
    Policy, ReplayPolicy, Tool, ToolContext, ToolError, ToolFuture, ToolOutput, fn_tool,
};
use ion_wire::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{McpManager, client::Gate, clip, manager::Descriptor};
use crate::spec;

const SEARCH_BYTES: usize = 24 * 1024;
const MAX_RESULTS: usize = 32;
pub(super) const REMOTE_PREFIX: &str = "ion-coding:mcp:";
pub(super) const MAX_ACTIVE: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: Option<String>,
    server: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    refresh: bool,
}

#[derive(Serialize, Default)]
struct Matches {
    tools: Vec<Value>,
    errors: Vec<SearchError>,
    truncated: bool,
}

#[derive(Serialize)]
struct SearchError {
    server: String,
    error: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Activate {
    tools: Vec<String>,
}

struct RemoteTool {
    mcp: McpManager,
    identity: String,
    tool: Arc<Descriptor>,
}

impl McpManager {
    pub fn discovery_tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        let mcp = self.clone();
        let search = fn_tool(
            spec("mcp_search", "Find MCP tools and their input schemas. Activate a returned name with mcp_activate.", json!({
                "query":{"type":"string","maxLength":1024},
                "server":{"type":"string","maxLength":48},
                "limit":{"type":"integer","minimum":0},
                "refresh":{"type":"boolean"}
            }), &[]),
            move |args: Search, ctx| {
                let mcp = mcp.clone();
                async move { mcp.search(args, ctx).await }
            },
        ).with_execution_policy(self.policy.clone()).with_replay(ReplayPolicy::Idempotent).with_execution_identity("ion-coding:mcp_search:v1");
        let mcp = self.clone();
        let activate = fn_tool(
            spec(
                "mcp_activate",
                "Make discovered MCP tools callable on the next model attempt (directly or via toolbox).",
                json!({
                    "tools":{"type":"array","items":{"type":"string","maxLength":64},"maxItems":32}
                }),
                &["tools"],
            ),
            move |args: Activate, ctx| {
                let mcp = mcp.clone();
                async move { mcp.activate(args, ctx).await }
            },
        )
        .with_execution_policy(self.policy.clone())
        .with_execution_identity("ion-coding:mcp_activate:v1");
        vec![Arc::new(search), Arc::new(activate)]
    }

    pub fn tools_with_discovery(
        self: &Arc<Self>,
        mut base: Vec<Arc<dyn Tool>>,
    ) -> Vec<Arc<dyn Tool>> {
        base.extend(self.discovery_tools());
        base
    }

    async fn search(
        self: &Arc<Self>,
        args: Search,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let gate = Gate::new(&ctx.cancel, &self.closed);
        gate.check()?;
        if args
            .server
            .as_ref()
            .is_some_and(|s| !self.servers.contains_key(s))
        {
            return Err(ToolError::InvalidArgs("unknown MCP server".into()));
        }
        if args.query.as_ref().is_some_and(|s| s.len() > 1024) {
            return Err(ToolError::InvalidArgs(
                "MCP search query exceeds the byte limit".into(),
            ));
        }
        let query = args.query.unwrap_or_default().to_lowercase();
        let limit = args.limit.unwrap_or(10).min(MAX_RESULTS);
        let cap = ctx.byte_budget.min(SEARCH_BYTES);
        let mut out = Matches::default();
        let mut used = serde_json::to_vec(&out).map_err(output_err)?.len() + 1;
        let mut failed = false;
        let mut listed = false;
        for (name, server) in self.servers.iter() {
            if args.server.as_ref().is_some_and(|s| s != name) {
                continue;
            }
            if out.tools.len() == limit && !args.refresh {
                out.truncated = true;
                break;
            }
            let tools = match server.list(name, args.refresh, &gate).await {
                Ok(tools) => {
                    listed = true;
                    tools
                }
                Err(err @ (ToolError::Cancelled | ToolError::Cleanup(_))) => return Err(err),
                Err(err) => {
                    failed = true;
                    let error = SearchError {
                        server: name.clone(),
                        error: err.to_string(),
                    };
                    out.truncated |= !push(&mut out.errors, error, &mut used, cap)?;
                    continue;
                }
            };
            if let Some(handle) = ctx.catalog() {
                handle
                    .reconcile(&format!("{REMOTE_PREFIX}{name}:"), |name| {
                        tools.get(name).map(|tool| self.registration(tool.clone()))
                    })
                    .map_err(catalog_err)?;
            }
            for tool in tools.values().filter(|t| t.matches(&query)) {
                if out.tools.len() == limit {
                    out.truncated = true;
                    break;
                }
                let desc = serde_json::to_value(tool.as_ref()).map_err(output_err)?;
                out.truncated |= !push(&mut out.tools, desc, &mut used, cap)?;
            }
        }
        let model_view = serde_json::to_string(&out).map_err(output_err)?;
        Ok(ToolOutput {
            truncated: out.truncated || model_view.len() > cap,
            model_view: if model_view.len() <= cap {
                model_view
            } else {
                String::new()
            },
            is_error: failed && !listed,
            ..ToolOutput::default()
        })
    }
    async fn activate(
        self: &Arc<Self>,
        args: Activate,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let handle = ctx.catalog().ok_or_else(|| {
            ToolError::InvalidArgs("MCP activation requires a session tool context".into())
        })?;
        if args.tools.len() > MAX_RESULTS || args.tools.iter().any(|s| s.len() > 64) {
            return Err(ToolError::InvalidArgs(
                "MCP activation exceeds the tool limit".into(),
            ));
        }
        let gate = Gate::new(&ctx.cancel, &self.closed);
        gate.check()?;
        let mut tools = Vec::new();
        for name in args.tools.into_iter().collect::<BTreeSet<_>>() {
            let tool = self.descriptor(&name, &gate).await?;
            tools.push(self.registration(tool));
        }
        gate.check()?;
        let accepted = handle
            .extend_bounded(tools, REMOTE_PREFIX, MAX_ACTIVE)
            .map_err(catalog_err)?;
        let msg = serde_json::to_string(&json!({"activated": accepted})).map_err(output_err)?;
        Ok(ToolOutput {
            model_view: clip(&msg, ctx.byte_budget).into(),
            ..ToolOutput::default()
        })
    }

    pub(super) fn registration(&self, tool: Arc<Descriptor>) -> Arc<dyn Tool> {
        Arc::new(RemoteTool {
            mcp: self.clone(),
            identity: format!(
                "{REMOTE_PREFIX}{}:{}:v1:{}",
                tool.server, tool.name, self.servers[&tool.server].identity
            ),
            tool,
        })
    }
}

impl Tool for RemoteTool {
    // Stdio servers spawn through the sandbox launch seam (enforce or
    // hard-refuse); http servers execute nothing locally.
    fn supports_policy(&self, policy: &Policy) -> bool {
        &self.mcp.policy == policy
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.tool.ion_name.clone(),
            description: self.tool.description.clone(),
            schema: self.tool.input_schema.clone(),
        }
    }

    fn execution_identity(&self) -> String {
        self.identity.clone()
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(self.mcp.call(&self.tool, args, ctx))
    }
}

impl Descriptor {
    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || [&self.server, &self.ion_name, &self.name, &self.description]
                .iter()
                .any(|s| s.to_lowercase().contains(query))
    }
}

fn catalog_err(err: ion_runtime::RuntimeError) -> ToolError {
    ToolError::InvalidArgs(err.to_string())
}

fn output_err(_: serde_json::Error) -> ToolError {
    ToolError::Failed("could not serialize MCP discovery output".into())
}

fn push<T: Serialize>(
    out: &mut Vec<T>,
    val: T,
    used: &mut usize,
    cap: usize,
) -> Result<bool, ToolError> {
    let n = serde_json::to_vec(&val).map_err(output_err)?.len() + 1;
    if n > cap.saturating_sub(*used) {
        return Ok(false);
    }
    *used += n;
    out.push(val);
    Ok(true)
}
