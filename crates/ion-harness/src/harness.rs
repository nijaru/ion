use std::sync::Arc;

use ion_agent::{Runtime, RuntimeBuilder, RuntimeError, Tool, ToolCatalog, ToolSpec};

use crate::{
    ChildEnv, SubagentTool, ToolSelection,
    mcp::McpManager,
    prompt::{WorkspacePrompt, WorkspaceResources},
    select_tools,
};

/// The stock coding capabilities for one launch. Resolve selection before creating
/// a worktree, but discover instructions and skills in the final workspace.
pub struct CodingHarness {
    catalog: ToolCatalog,
    permissions: Option<ion_agent::HostPermissions>,
    reserved: Option<ToolSpec>,
    mcp: Option<Arc<McpManager>>,
}

impl CodingHarness {
    pub fn prepare(
        selection: ToolSelection<'_>,
        env: ChildEnv,
        subagent: SubagentTool,
        mcp: Option<Arc<McpManager>>,
    ) -> Result<Self, RuntimeError> {
        let permissions = if !selection.workspace_write {
            None
        } else if cfg!(target_os = "macos") {
            Some(ion_agent::HostPermissions::Seatbelt)
        } else if cfg!(target_os = "linux") {
            Some(ion_agent::HostPermissions::LandlockSeccomp)
        } else {
            return Err(RuntimeError::InvalidConfig(
                "workspace-write requires macOS or Linux".into(),
            ));
        };
        let restricted = selection.read_only || selection.workspace_write || selection.no_tools;
        let reserved =
            (!restricted && selection.tools.is_none() && selection.exclude_tools.is_none())
                .then(|| subagent.spec());
        let mut tools = select_tools(env, selection, vec![Arc::new(subagent)])?;
        if !selection.compact {
            tools.retain(|tool| tool.spec().name != "compact");
        }
        let mcp = mcp.filter(|_| !restricted);
        if let Some(manager) = &mcp {
            tools.push(manager.search_tool());
        }
        Ok(Self {
            catalog: ToolCatalog::new(tools)?,
            permissions,
            reserved,
            mcp,
        })
    }

    /// Replace tool authority and the corresponding recovery source together.
    pub fn into_update(self) -> ion_agent::ToolUpdate {
        ion_agent::ToolUpdate::Replace(
            self.catalog,
            self.mcp.map(|m| m as Arc<dyn ion_agent::RestoreTools>),
        )
    }

    /// Bind the model-facing instructions to the effective catalog, including
    /// subsequent workspace and tool changes. Hosts decide how to show warnings.
    pub fn build(
        self,
        builder: RuntimeBuilder,
        mut prompt: WorkspacePrompt,
        warn: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<(Runtime, WorkspaceResources), RuntimeError> {
        let mut builder = builder.identify_model(true).catalog(self.catalog);
        if let Some(permissions) = self.permissions {
            builder = builder.policy(ion_agent::Policy {
                permissions,
                ..Default::default()
            });
            prompt.append_prompt.get_or_insert_default().push_str("\nWorkspace-write mode: write only inside the working directory. Shell network access is restricted. Native reads use host access.");
        }
        if let Some(spec) = self.reserved {
            builder = builder.reserve_tool(spec);
        }
        let (profile, resources) =
            builder
                .build_profile()?
                .with_workspace_resources(move |cwd| {
                    let (render, resources) = prompt.load(cwd)?;
                    for warning in &resources.warnings {
                        warn(warning);
                    }
                    Ok((render, resources))
                })?;
        let mut runtime = Runtime::new(profile);
        if let Some(manager) = self.mcp {
            runtime = runtime.with_tool_restorer(manager);
        }
        Ok((runtime, resources))
    }
}
