use std::path::PathBuf;

use ion_coding::{BashTool, ChildEnv, EditTool, ReadTool, SubagentTool, WriteTool};
use ion_runtime::Tool;

#[test]
fn builtins_have_stable_identities_and_scope_custom_settings() {
    let tools: [(&dyn Tool, &str); 5] = [
        (&ReadTool::default(), "read:v1"),
        (&WriteTool::default(), "write:v2"),
        (&EditTool::default(), "edit:v1"),
        (&BashTool::default(), "bash:v1"),
        (&SubagentTool::default(), "subagent:v1"),
    ];
    for (tool, id) in tools {
        assert_eq!(tool.execution_identity(), format!("ion-coding:{id}"));
    }
    assert_ne!(
        ReadTool::new(PathBuf::from("nested")).execution_identity(),
        ReadTool::default().execution_identity()
    );
    let bash = |keys: &[&str]| {
        BashTool::with_env(
            PathBuf::new(),
            ChildEnv::new(Vec::new(), keys.iter().map(|s| (*s).into()).collect()),
        )
        .execution_identity()
    };
    let id = bash(&["CUSTOM_SECRET", "ignored"]);
    assert_eq!(id, bash(&["IGNORED", "custom_secret", "CUSTOM_SECRET"]));
    assert_ne!(id, bash(&["CUSTOM_SECRET"]));
    assert!(!id.contains("CUSTOM_SECRET"));
}

#[cfg(feature = "code-mode")]
#[test]
fn code_identity_tracks_limits_without_the_standalone_tool_descriptions() {
    use ion_coding::code_mode::{CodeExecTool, CodeLimits};
    let id = CodeExecTool::default().execution_identity();
    assert!(id.starts_with("ion-coding:code_exec:v1:"));
    assert_eq!(
        id,
        CodeExecTool::default()
            .with_tools([ReadTool::default().spec()])
            .execution_identity()
    );
    assert_ne!(
        id,
        CodeExecTool::new(CodeLimits::default().allow_untracked_memory()).execution_identity()
    );
}
