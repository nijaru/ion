use std::sync::Arc;

use ion_agent::{Policy, Tool, ToolContext, ToolError, ToolFuture, ToolOutput, fn_tool};
use ion_ai::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{McpManager, client::Gate, manager::Descriptor};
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
    tools: Vec<String>,
    errors: Vec<SearchError>,
    truncated: bool,
}

#[derive(Serialize)]
struct SearchError {
    server: String,
    error: String,
}

struct RemoteTool {
    mcp: McpManager,
    identity: String,
    tool: Arc<Descriptor>,
}

impl McpManager {
    pub fn search_tool(self: &Arc<Self>) -> Arc<dyn Tool> {
        let mcp = self.clone();
        let search = fn_tool(
            spec(
                "mcp_search",
                "Find and load relevant MCP tools by keywords in names and descriptions. Call them by name starting with the next model request, not in the same batch or script. Set refresh to update existing definitions.",
                json!({
                    "query":{"type":"string","maxLength":1024},
                    "server":{"type":"string","maxLength":48},
                    "limit":{"type":"integer","minimum":1,"maximum":MAX_RESULTS,"default":5},
                    "refresh":{"type":"boolean"}
                }),
                &[],
            ),
            move |args: Search, ctx| {
                let mcp = mcp.clone();
                async move { mcp.search(args, ctx).await }
            },
        )
        .with_execution_policy(self.policy.clone())
        .with_execution_identity("ion-coding:mcp_search:v2");
        Arc::new(search)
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
        let query = args.query.unwrap_or_default().trim().to_lowercase();
        let mut terms: Vec<_> = query
            .split_whitespace()
            .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric()))
            .filter(|s| {
                !matches!(
                    *s,
                    "" | "a" | "an" | "and" | "for" | "in" | "of" | "or" | "the" | "to" | "with"
                )
            })
            .collect();
        terms.sort_unstable();
        terms.dedup();
        let limit = args.limit.unwrap_or(5).clamp(1, MAX_RESULTS);
        let Some(handle) = ctx.catalog() else {
            return Err(ToolError::InvalidArgs(
                "MCP search requires a session tool context".into(),
            ));
        };
        // Successive searches in a batch share staged registrations, but
        // dispatch still sees only the frozen catalog for this attempt.
        let registered = handle.registered_names(REMOTE_PREFIX)?;
        let remaining = MAX_ACTIVE.saturating_sub(registered.len());
        if remaining == 0 && !args.refresh {
            return Err(ToolError::InvalidArgs(format!(
                "catalog limit of {MAX_ACTIVE} active tools for MCP; use refresh to retire unavailable tools"
            )));
        }
        let cap = ctx.byte_budget.min(SEARCH_BYTES);
        let mut out = Matches::default();
        let mut ranked = Vec::new();
        let mut used = ion_ai::json_len(&out).map_err(output_err)? + 1;
        let mut failed = false;
        let mut listed = false;
        for (name, server) in self.servers.iter() {
            if args.server.as_ref().is_some_and(|s| s != name) {
                continue;
            }
            if query.is_empty() && ranked.len() >= limit.min(remaining) && !args.refresh {
                out.truncated = true;
                break;
            }
            if gate.expired() {
                failed = true;
                let error = SearchError {
                    server: name.clone(),
                    error: "MCP operation timed out".into(),
                };
                out.truncated |= !push(&mut out.errors, error, &mut used, cap)?;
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
            handle
                .reconcile(&format!("{REMOTE_PREFIX}{name}:"), |name| {
                    tools.get(name).map(|tool| self.registration(tool.clone()))
                })
                .map_err(catalog_err)?;
            for tool in tools.values().filter(|t| !registered.contains(&t.ion_name)) {
                let score = tool.score(&query, &terms);
                if query.is_empty() || score != 0 {
                    ranked.push((std::cmp::Reverse(score), tool.clone()));
                }
            }
        }
        gate.check_open()?;
        // Reconciliation may have retired tools. The bounded merge still
        // enforces the cap if another caller stages changes in the meantime.
        let limit =
            limit.min(MAX_ACTIVE.saturating_sub(handle.registered_names(REMOTE_PREFIX)?.len()));
        ranked.sort_by_key(|(score, _)| *score);
        let mut matches = Vec::new();
        for (_, tool) in ranked {
            if matches.len() == limit {
                out.truncated = true;
                break;
            }
            // Bound the schemas added to the next request, not just the returned names.
            out.truncated |= !push(&mut matches, tool, &mut used, cap)?;
        }
        let tools = matches
            .into_iter()
            .map(|tool| self.registration(tool))
            .collect();
        out.tools = handle
            .extend_bounded(tools, REMOTE_PREFIX, MAX_ACTIVE)
            .map_err(catalog_err)?;
        let model_view = serde_json::to_string(&out).map_err(output_err)?;
        Ok(ToolOutput {
            truncated: out.truncated || model_view.len() > cap,
            model_view: if model_view.len() <= cap {
                model_view
            } else {
                String::new()
            },
            outcome: ion_agent::ToolOutcome::from_error(failed && !listed),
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
    fn score(&self, query: &str, terms: &[&str]) -> usize {
        if query.is_empty() {
            return 0;
        }
        let name = self.ion_name.to_lowercase();
        let remote = self.name.to_lowercase();
        if query == name || query == remote {
            return usize::MAX;
        }
        let description = self.description.to_lowercase();
        terms
            .iter()
            .filter(|&&word| {
                name.contains(word) || remote.contains(word) || description.contains(word)
            })
            .count()
    }
}

fn catalog_err(err: ion_agent::RuntimeError) -> ToolError {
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
    let n = ion_ai::json_len(&val).map_err(output_err)? + 1;
    if n > cap.saturating_sub(*used) {
        return Ok(false);
    }
    *used += n;
    out.push(val);
    Ok(true)
}
