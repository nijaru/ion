use ion_ai::{ToolSpec, WireFormat};
use serde_json::{Value, json};

use crate::{RuntimeProfile, Tool, ToolContext, ToolError, ToolFuture, ToolOutput};

#[derive(Clone, Copy)]
pub(crate) struct Toolbox {
    pub(super) prefix: Option<&'static str>,
}

impl Toolbox {
    fn accepts(self, p: &RuntimeProfile, name: &str) -> bool {
        !matches!(name, "toolbox" | "compact")
            && (p.reserved.contains_key(name) || self.prefix.is_some_and(|s| name.starts_with(s)))
    }

    pub(crate) fn dynamic(self, p: &RuntimeProfile, name: &str) -> bool {
        self.accepts(p, name) && !p.reserved.contains_key(name)
    }

    pub(crate) fn nested(self, p: &RuntimeProfile, mask: Option<WireFormat>) -> Vec<String> {
        // A native allowlist covers reservations, not changes to the namespace.
        if mask == Some(WireFormat::Anthropic)
            || (self.prefix.is_none() && (mask.is_some() || p.reserved.is_empty()))
        {
            return vec!["toolbox".into()];
        }
        p.tools
            .specs()
            .filter(|s| {
                if mask.is_some() {
                    self.dynamic(p, &s.name)
                } else {
                    self.accepts(p, &s.name)
                }
            })
            .map(|s| s.name.clone())
            .collect()
    }

    async fn run(self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let scope = ctx
            .scope
            .as_ref()
            .ok_or_else(|| ToolError::InvalidArgs("toolbox unavailable in this context".into()))?;
        let p = scope.profile();
        let available = |name: &str| {
            self.accepts(p, name)
                && scope.nested(name)
                && p.tools
                    .get(name)
                    .is_some_and(|tool| tool.supports_policy(&p.policy))
        };
        let cap = ctx.byte_budget.min(24 * 1024);
        let result = if let Some(name) = input["name"].as_str() {
            let spec = p
                .tools
                .spec(name)
                .filter(|_| available(name))
                .ok_or_else(|| {
                    ToolError::InvalidArgs(if scope.direct(name) {
                        "tool already declared; call it directly".into()
                    } else {
                        "optional tool unavailable; call toolbox with {} to list available names"
                            .into()
                    })
                })?;
            if let Some(args) = input.get("args") {
                return ctx.invoke_tool(name, args.clone()).await;
            }
            serde_json::to_string(spec)
        } else {
            if input.get("args").is_some() {
                return Err(ToolError::InvalidArgs("args requires a tool name".into()));
            }
            let query = input["query"].as_str().unwrap_or_default().to_lowercase();
            let offset = input["offset"].as_u64().unwrap_or_default();
            let offset = usize::try_from(offset).unwrap_or(usize::MAX);
            let mut names = p
                .tools
                .specs()
                .filter(|t| {
                    available(&t.name)
                        && (query.is_empty() || t.name.to_lowercase().contains(&query))
                })
                .map(|t| &t.name)
                .skip(offset);
            let mut tools: Vec<_> = names.by_ref().take(128).collect();
            let mut more = names.next().is_some();
            loop {
                let mut page = json!({"tools":tools,"truncated":more});
                if more {
                    page["next_offset"] = json!(offset + tools.len());
                }
                let text = page.to_string();
                if text.len() <= cap || tools.is_empty() {
                    break Ok(text);
                }
                if tools.len() == 1 {
                    page["tools"] = json!([]);
                    page["omitted_oversized"] = json!(1);
                    break Ok(page.to_string());
                }
                tools.truncate(tools.len() / 2);
                more = true;
            }
        }
        .map_err(|err| ToolError::Failed(err.to_string()))?;
        if result.len() > cap {
            return Err(ToolError::Failed(
                "tool description exceeds the output budget".into(),
            ));
        }
        Ok(ToolOutput {
            model_view: result,
            ..Default::default()
        })
    }
}

impl Tool for Toolbox {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "toolbox".into(),
            description: "Only for optional tools not already declared. The list may be empty. Use {} to list or query to filter names by case-insensitive substring. Continue with offset=next_offset. Pass name alone for the exact schema, or name and args to run one (use args: {} for no arguments).".into(),
            schema: json!({"type":"object","properties":{"query":{"type":"string"},"offset":{"type":"integer","minimum":0},"name":{"type":"string","minLength":1},"args":{"type":"object"}},"additionalProperties":false}),
        }
    }

    fn execution_identity(&self) -> String {
        format!("ion-runtime:toolbox:v1:{:?}", self.prefix)
    }

    // Toolbox only lists and dispatches into the active catalog; ctx.invoke_tool
    // enforces the target tool's own execution policy before running it.
    fn supports_policy(&self, _: &crate::Policy) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(self.run(args, ctx))
    }
}
