use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use ion_runtime::{
    ReplayPolicy, Tool, ToolCatalog, ToolContext, ToolError, ToolFuture, ToolOutput, fn_tool,
};
use ion_wire::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{McpManager, client::Gate, clip, manager::Descriptor};
use crate::spec;

const SEARCH_BYTES: usize = 24 * 1024;
const MAX_RESULTS: usize = 32;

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

type Active = BTreeMap<String, Arc<Descriptor>>;

struct Binding {
    mcp: Arc<McpManager>,
    base: Vec<Arc<dyn Tool>>,
    active: Mutex<Active>,
}

struct RemoteTool {
    mcp: Arc<McpManager>,
    tool: Arc<Descriptor>,
}

impl McpManager {
    /// Creates the two discovery tools for a session with no other active tools.
    pub fn discovery_tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        self.tools_with_discovery(vec![])
    }

    /// Composes one session's initial catalog. Supply every pre-existing tool so
    /// the replacement staged by activation preserves the original catalog.
    pub fn tools_with_discovery(self: &Arc<Self>, base: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
        let binding = Arc::new(Binding {
            mcp: self.clone(),
            base,
            active: Mutex::default(),
        });
        binding.tools(&Active::new())
    }

    async fn search(&self, args: Search, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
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
        for (name, server) in &self.servers {
            if args.server.as_ref().is_some_and(|s| s != name) {
                continue;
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
            model_view: if model_view.len() <= cap {
                model_view
            } else {
                String::new()
            },
            is_error: failed && !listed,
            ..ToolOutput::default()
        })
    }
}

impl Binding {
    fn tools(self: &Arc<Self>, active: &Active) -> Vec<Arc<dyn Tool>> {
        let mcp = self.mcp.clone();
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
        ).with_replay(ReplayPolicy::Idempotent);
        let binding = self.clone();
        let activate = fn_tool(
            spec(
                "mcp_activate",
                "Make discovered MCP tools callable on the next model attempt.",
                json!({
                    "tools":{"type":"array","items":{"type":"string","maxLength":64},"maxItems":32}
                }),
                &["tools"],
            ),
            move |args: Activate, ctx| {
                let binding = binding.clone();
                async move { binding.activate(args, ctx).await }
            },
        );
        let mut tools = self.base.clone();
        tools.push(Arc::new(search));
        tools.push(Arc::new(activate));
        tools.extend(active.values().map(|tool| {
            Arc::new(RemoteTool {
                mcp: self.mcp.clone(),
                tool: tool.clone(),
            }) as Arc<dyn Tool>
        }));
        tools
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
        let gate = Gate::new(&ctx.cancel, &self.mcp.closed);
        gate.check()?;
        let mut resolved = Active::new();
        for name in args.tools {
            let tool = self.mcp.descriptor(&name, &gate).await?;
            resolved.insert(name, tool);
        }
        let msg = serde_json::to_string(&json!({"activated": resolved.keys().collect::<Vec<_>>()}))
            .map_err(output_err)?;
        let mut active = self.active.lock().unwrap_or_else(|err| err.into_inner());
        if !resolved.is_empty() {
            let mut next = active.clone();
            for (name, tool) in resolved {
                next.entry(name).or_insert(tool);
            }
            let catalog = ToolCatalog::new(self.tools(&next)).map_err(|_| {
                ToolError::InvalidArgs(
                    "MCP activation conflicts with the active catalog or uses an invalid schema"
                        .into(),
                )
            })?;
            gate.check()?;
            handle.stage(catalog);
            *active = next;
        }
        Ok(ToolOutput {
            model_view: clip(&msg, ctx.byte_budget).into(),
            ..ToolOutput::default()
        })
    }
}

impl Tool for RemoteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.tool.ion_name.clone(),
            description: self.tool.description.clone(),
            schema: self.tool.input_schema.clone(),
        }
    }

    fn execution_identity(&self) -> String {
        format!("mcp:{}:{}", self.tool.server, self.tool.name)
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
