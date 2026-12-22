//! W3-1 launch seam: policy gating and macOS Seatbelt enforcement. The bash
//! tool exercises the same `sandbox::launch` seam as MCP stdio spawns.

use std::path::Path;

use ion_agent::{CancellationToken, HostPermissions, Policy, Tool, ToolContext, ToolError};
use serde_json::json;
use tempfile::tempdir;

fn ctx(root: &Path, policy: Policy) -> ToolContext {
    let mut ctx = ToolContext::new(root.to_path_buf(), CancellationToken::new(), 1 << 16);
    ctx.policy = policy;
    ctx
}

fn policy(permissions: HostPermissions) -> Policy {
    Policy {
        permissions,
        worktree: false,
    }
}

fn bash(root: &Path) -> ion_harness::BashTool {
    ion_harness::BashTool::new(root.to_path_buf())
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_write_preflights_all_paths_before_creating_or_publishing() {
    use ion_harness::{EditTool, WriteTool};
    use std::{fs, os::unix::fs::symlink};

    let dir = tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("work");
    let outside = base.join("sibling");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "original").unwrap();
    symlink(&outside, root.join("alias")).unwrap();
    symlink(outside.join("file"), root.join("target")).unwrap();
    let context = || {
        ctx(
            &root,
            policy(if cfg!(target_os = "linux") {
                HostPermissions::LandlockSeccomp
            } else {
                HostPermissions::Seatbelt
            }),
        )
    };
    let write = WriteTool::default();
    for path in [
        "alias/new/file",
        "target",
        "../sibling/new/file",
        outside.join("file").to_str().unwrap(),
    ] {
        let result = write
            .execute(json!({"path":path,"content":"replacement"}), context())
            .await;
        assert!(
            matches!(result, Err(ToolError::Denied(_))),
            "{path}: {result:?}"
        );
    }
    assert!(!outside.join("new").exists());
    write
        .execute(
            json!({"path":"src/nested/file","content":"original"}),
            context(),
        )
        .await
        .unwrap();
    let edits = json!([{"old_text":"original","new_text":"replacement"}]);
    let edit = EditTool::default();
    let result = edit.execute(json!({"path":"src/nested/file","edits":edits,"additional_files":[{"path":"alias/file","edits":edits}]}), context()).await;
    assert!(matches!(result, Err(ToolError::Denied(_))), "{result:?}");
    assert_eq!(
        fs::read_to_string(root.join("src/nested/file")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(outside.join("file")).unwrap(),
        "original"
    );
    edit.execute(json!({"path":"src/nested/file","edits":edits}), context())
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("src/nested/file")).unwrap(),
        "replacement"
    );
}

#[tokio::test]
async fn unsandboxed_default_runs_unchanged() {
    let dir = tempdir().unwrap();
    let out = bash(dir.path())
        .execute(
            json!({"command": "echo hi > inside.txt"}),
            ctx(dir.path(), Policy::default()),
        )
        .await
        .unwrap();
    assert!(!out.is_error());
    assert!(dir.path().join("inside.txt").exists());
}

#[cfg(target_vendor = "apple")]
mod seatbelt {
    use super::*;

    #[tokio::test]
    async fn shell_redirection_to_dev_null_succeeds() {
        let dir = tempdir().unwrap();
        let out = bash(dir.path())
            .execute(
                json!({"command": "echo ignored >/dev/null && echo ok"}),
                ctx(dir.path(), policy(HostPermissions::Seatbelt)),
            )
            .await
            .unwrap();
        assert!(!out.is_error(), "{}", out.model_view);
        assert_eq!(out.model_view.trim(), "ok");
    }

    #[tokio::test]
    async fn writes_inside_the_granted_root_succeed() {
        let dir = tempdir().unwrap();
        let out = bash(dir.path())
            .execute(
                json!({"command": "echo hi > inside.txt"}),
                ctx(dir.path(), policy(HostPermissions::Seatbelt)),
            )
            .await
            .unwrap();
        assert!(!out.is_error(), "{}", out.model_view);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("inside.txt")).unwrap(),
            "hi\n"
        );
    }

    #[tokio::test]
    async fn writes_outside_the_granted_root_are_denied() {
        let grant = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("canary.txt");
        let out = bash(grant.path())
            .execute(
                json!({"command": format!("echo hi > {}", target.display())}),
                ctx(grant.path(), policy(HostPermissions::Seatbelt)),
            )
            .await
            .unwrap();
        assert!(out.is_error());
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn network_is_refused_under_seatbelt() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempdir().unwrap();
        // bash's /dev/tcp connect: instant against a listening port, so no
        // timeout is needed in either direction.
        let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");

        let open = bash(dir.path())
            .execute(
                json!({"command": probe.clone()}),
                ctx(dir.path(), Policy::default()),
            )
            .await
            .unwrap();
        assert!(
            !open.is_error(),
            "unsandboxed probe should reach the listener"
        );

        let sealed = bash(dir.path())
            .execute(
                json!({"command": probe}),
                ctx(dir.path(), policy(HostPermissions::Seatbelt)),
            )
            .await
            .unwrap();
        assert!(sealed.is_error());
    }

    #[tokio::test]
    async fn seatbelt_policy_runs_bash_through_dispatch() {
        use ion_agent::{
            ContentPart, ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider,
            StopReason,
        };
        use std::sync::Arc;

        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("canary.txt");
        let call = |id: &str, command: String| ContentPart::ToolCall {
            id: id.into(),
            name: "bash".into(),
            args: json!({"command": command}),
            replay: None,
        };
        let script = Arc::new(ScriptedProvider::new([
            Response {
                parts: vec![
                    call("a", "echo hi > inside.txt".into()),
                    call("b", format!("echo hi > {}", target.display())),
                ],
                stop: StopReason::ToolUse,
                usage: None,
                response_id: None,
            },
            Response {
                parts: vec![ContentPart::Text("done".into())],
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            },
        ]));
        let s = Runtime::builder(
            script.clone(),
            ModelRef {
                provider: ProviderId("script".into()),
                model: ModelId("test".into()),
            },
        )
        .cwd(dir.path())
        .policy(policy(HostPermissions::Seatbelt))
        .tools(vec![Arc::new(bash(dir.path())) as Arc<dyn Tool>])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
        assert_eq!(s.prompt("run").await.unwrap().text, "done");
        // Dispatch admitted bash under the Seatbelt policy; the OS
        // sandbox, not the policy gate, shapes the outcomes.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("inside.txt")).unwrap(),
            "hi\n"
        );
        assert!(!target.exists());
        let reqs = script.requests();
        let results: Vec<_> = reqs[1]
            .messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .filter_map(|part| match part {
                ContentPart::ToolResult {
                    call_id, is_error, ..
                } => Some((call_id.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(results, [("a", false), ("b", true)]);
        s.close().await.unwrap();
    }
}

#[cfg(not(target_vendor = "apple"))]
#[tokio::test]
async fn seatbelt_request_hard_refuses_instead_of_downgrading() {
    let dir = tempdir().unwrap();
    let err = bash(dir.path())
        .execute(
            json!({"command": "echo hi"}),
            ctx(dir.path(), policy(HostPermissions::Seatbelt)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::Failed(ref msg) if msg.contains("Seatbelt")),
        "{err}"
    );
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn unimplemented_landlock_hard_refuses_instead_of_downgrading() {
    let dir = tempdir().unwrap();
    let err = bash(dir.path())
        .execute(
            json!({"command": "echo hi"}),
            ctx(dir.path(), policy(HostPermissions::LandlockSeccomp)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::Failed(ref msg) if msg.contains("Landlock")),
        "{err}"
    );
}

#[cfg(target_os = "linux")]
mod landlock {
    use super::*;

    #[tokio::test]
    async fn writes_inside_the_granted_root_succeed() {
        let dir = tempdir().unwrap();
        let out = bash(dir.path())
            .execute(
                json!({"command": "echo hi > inside.txt"}),
                ctx(dir.path(), policy(HostPermissions::LandlockSeccomp)),
            )
            .await
            .unwrap();
        assert!(!out.is_error(), "{}", out.model_view);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("inside.txt")).unwrap(),
            "hi\n"
        );
    }

    #[tokio::test]
    async fn writes_outside_the_granted_root_are_denied() {
        let grant = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("canary.txt");
        let out = bash(grant.path())
            .execute(
                json!({"command": format!("echo hi > {}", target.display())}),
                ctx(grant.path(), policy(HostPermissions::LandlockSeccomp)),
            )
            .await
            .unwrap();
        assert!(out.is_error());
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn network_is_refused_under_landlock() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempdir().unwrap();
        let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
        let sealed = bash(dir.path())
            .execute(
                json!({"command": probe}),
                ctx(dir.path(), policy(HostPermissions::LandlockSeccomp)),
            )
            .await
            .unwrap();
        assert!(sealed.is_error());
    }
}
