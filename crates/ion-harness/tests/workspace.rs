use std::sync::Arc;

use ion_agent::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider, ToolUpdate};
use ion_harness::{
    CodingHarness, SubagentTool, ToolSelection,
    mcp::{McpConfig, McpManager},
    prompt::WorkspacePrompt,
};

#[test]
fn restricted_workspaces_keep_discovery_and_recovery_under_the_same_authority()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("AGENTS.md"), "Use the workspace formatter.")?;
    let manager = Arc::new(McpManager::new(McpConfig::default()));
    for (no_tools, workspace_write, tools) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (false, false, Some("read")),
    ] {
        if workspace_write && !cfg!(any(target_os = "macos", target_os = "linux")) {
            continue;
        }
        let prepare = || {
            CodingHarness::prepare(
                ToolSelection {
                    tools,
                    access: if tools.is_some() {
                        ion_harness::Access::FullAccess
                    } else if workspace_write {
                        ion_harness::Access::WorkspaceWrite
                    } else {
                        ion_harness::Access::ReadOnly
                    },
                    defaults: workspace_write.then_some("+subagent"),
                    no_tools,
                    ..Default::default()
                },
                Default::default(),
                &Default::default(),
                SubagentTool::default(),
                None,
                Some(manager.clone()),
            )
        };
        let ToolUpdate::Replace(catalog, None) = prepare()?.into_update() else {
            panic!("restricted reload must not restore external tools");
        };
        let builder = Runtime::builder(
            ScriptedProvider::default(),
            ModelRef {
                provider: ProviderId("test".into()),
                model: ModelId("offline".into()),
            },
        )
        .cwd(dir.path());
        let (runtime, _) = prepare()?.build(builder, WorkspacePrompt::default(), |_| {})?;
        let profile = runtime.profile();
        assert!(
            profile
                .system()
                .any(|text| text.contains("Use the workspace formatter."))
        );
        let names: Vec<_> = profile.tools.specs().map(|s| s.name.as_str()).collect();
        assert!(
            catalog
                .specs()
                .map(|s| s.name.as_str())
                .eq(names.iter().copied())
        );
        assert_eq!(names.is_empty(), no_tools);
        if tools.is_some() {
            assert_eq!(names, ["read"]);
        }
        assert_eq!(
            profile.policy.permissions != ion_agent::HostPermissions::Unsandboxed,
            workspace_write
        );
        for tool in ["bash", "write", "edit"] {
            assert_eq!(names.contains(&tool), workspace_write);
        }
        assert!(
            !names
                .iter()
                .any(|name| matches!(*name, "mcp_search" | "subagent"))
        );
    }
    Ok(())
}
