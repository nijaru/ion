use std::path::PathBuf;

use ion_agent::Tool;
use ion_harness::{
    BashTool, ChildEnv, EditTool, FindTool, GrepTool, LsTool, ReadTool, SubagentTool, WriteTool,
};

#[test]
fn builtins_have_stable_identities_and_scope_custom_settings() {
    let tools: [(&dyn Tool, &str); 9] = [
        (&ReadTool::default(), "read:v2"),
        (&WriteTool::default(), "write:v3"),
        (&EditTool::default(), "edit:v6"),
        (&FindTool::default(), "find:v3"),
        (&GrepTool::default(), "grep:v3"),
        (&LsTool::default(), "ls:v3"),
        (&BashTool::default(), "bash:v3"),
        (&SubagentTool::default(), "subagent:v7"),
        (&ion_harness::MessageTool, "message:v1"),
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
fn code_identity_tracks_limits() {
    use ion_harness::code_mode::{CodeExecTool, CodeLimits};
    let id = CodeExecTool::default().execution_identity();
    assert!(id.starts_with("ion-coding:code_exec:v2:"));
    assert_ne!(
        id,
        CodeExecTool::new(CodeLimits::default().allow_untracked_memory()).execution_identity()
    );
}
