#![allow(clippy::unwrap_used)]

#[path = "subagent/parallel.rs"]
mod parallel;

use std::sync::Arc;

use ion_coding::{SubagentTool, WriteTool, tools};
use ion_runtime::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, Request, Response, Role, Runtime,
    ScriptedProvider, Seq, Session, StopReason, Tool, ToolCatalog, ToolContext, ToolError,
    ToolOutput, ToolSpec, ToolStatus, TurnOutcome, Usage, fn_tool,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn model(provider: &str, name: &str) -> ModelRef {
    ModelRef {
        provider: ProviderId(provider.into()),
        model: ModelId(name.into()),
    }
}

fn say(s: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(s.into())],
        stop: StopReason::EndTurn,
        usage: Some(Usage {
            input: 3,
            output: 1,
            ..Usage::default()
        }),
        response_id: None,
    }
}

fn call(id: &str, name: &str, args: Value) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
        replay: None,
    }
}

fn calls(parts: Vec<ContentPart>) -> Response {
    Response {
        parts,
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    }
}

fn delegate(args: Value) -> Response {
    calls(vec![call("child", "subagent", args)])
}

fn rt(p: Arc<ScriptedProvider>) -> ion_runtime::RuntimeBuilder {
    Runtime::builder(p, model("script", "test"))
}

async fn results(s: &Session) -> Vec<(ToolStatus, String)> {
    let mut rows: Vec<_> = s
        .page(Seq(0), 256)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|rec| match rec.entry {
            Entry::ToolResult {
                occ,
                status,
                model_view,
                ..
            } => Some((occ, status, model_view)),
            _ => None,
        })
        .collect();
    rows.sort_unstable_by_key(|(occ, _, _)| *occ);
    rows.into_iter()
        .map(|(_, status, view)| (status, view))
        .collect()
}

fn text_parts(req: &Request, role: Role) -> Vec<&str> {
    req.messages
        .iter()
        .filter(|msg| msg.role == role)
        .flat_map(|msg| {
            msg.parts.iter().filter_map(|part| match part {
                ContentPart::Text(s) | ContentPart::ToolResult { text: s, .. } => Some(s.as_str()),
                _ => None,
            })
        })
        .collect()
}

fn probe<F, Fut>(name: &str, exec: F) -> Arc<dyn Tool>
where
    F: Fn(Value, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
{
    Arc::new(fn_tool(
        ToolSpec {
            name: name.into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        exec,
    ))
}

#[tokio::test]
async fn read_only_intersects_tools_and_blocks_writes_and_shell() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("input"), "child can read this").unwrap();
    let p = Arc::new(ScriptedProvider::new([
        delegate(
            json!({"prompt":"inspect", "read_only":true, "tools":["read","grep","find","ls","write","bash","subagent","code_exec"]}),
        ),
        calls(vec![
            call("r", "read", json!({"path":"input"})),
            call("g", "grep", json!({"pattern":"child can"})),
            call(
                "w",
                "write",
                json!({"path":"write-marker", "content":"bad"}),
            ),
            call("b", "bash", json!({"command":"touch bash-marker"})),
        ]),
        say("inspected"),
        say("parent finished"),
    ]));
    let mut ts = tools();
    ts.extend(
        ion_coding::read_only_tools()
            .into_iter()
            .filter(|tool| matches!(tool.spec().name.as_str(), "grep" | "find" | "ls")),
    );
    ts.push(Arc::new(SubagentTool::new()));
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(ts)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    assert_eq!(
        s.prompt("parent").await.unwrap().outcome,
        TurnOutcome::Completed
    );
    let reqs = p.requests();
    let mut expected = vec!["find", "grep", "ls", "read"];
    if cfg!(feature = "code-mode") {
        expected.insert(0, "code_exec");
    }
    assert_eq!(
        reqs[1]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    let child_results = text_parts(&reqs[2], Role::Tool).join("\n");
    assert!(
        child_results.contains("child can read this"),
        "{child_results}"
    );
    assert!(
        child_results.contains("input:1:child can read this"),
        "{child_results}"
    );
    assert_eq!(
        child_results.matches("unknown tool").count(),
        2,
        "{child_results}"
    );
    assert!(!dir.path().join("write-marker").exists());
    assert!(!dir.path().join("bash-marker").exists());
    let [(status, view)] = results(&s).await.try_into().unwrap();
    assert_eq!(status, ToolStatus::Ok);
    let view: Value = serde_json::from_str(&view).unwrap();
    assert_eq!(view["text"], "inspected");
    assert_eq!(view["usage"]["output"], 1);
    assert!(view.get("journal").is_none());
    s.close().await.unwrap();
}

#[cfg(feature = "code-mode")]
#[tokio::test]
async fn read_only_child_code_exec_sees_only_its_active_tools() {
    let dir = tempdir().unwrap();
    let code = r#"
available = sorted(tool["name"] for tool in list_tools())
try:
    call_tool("write", {"path": "marker", "content": "bad"})
    blocked = False
except Exception:
    blocked = True
{"available": available, "blocked": blocked}
"#;
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"inspect", "read_only":true})),
        calls(vec![call("c", "code_exec", json!({"code":code}))]),
        say("inspected"),
        say("parent finished"),
    ]));
    let mut ts = ion_coding::base_tools_with_env(ion_coding::ChildEnv::default());
    ts.push(Arc::new(ion_coding::code_mode::CodeExecTool::new(
        ion_coding::code_mode::CodeLimits::default().allow_untracked_memory(),
    )));
    ts.push(Arc::new(SubagentTool::new()));
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(ts)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    assert_eq!(
        s.prompt("parent").await.unwrap().outcome,
        TurnOutcome::Completed
    );
    let reqs = p.requests();
    assert_eq!(
        reqs[1]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["code_exec", "read"]
    );
    let child_result = text_parts(&reqs[2], Role::Tool).join("\n");
    assert!(
        child_result.contains(r#""available":["read"]"#),
        "{child_result}"
    );
    assert!(child_result.contains(r#""blocked":true"#), "{child_result}");
    assert!(!dir.path().join("marker").exists());
    s.close().await.unwrap();
}

#[tokio::test]
async fn catalog_staging_cannot_expand_child_authority() {
    let dir = tempdir().unwrap();
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"inspect", "read_only":true})),
        calls(vec![call("s", "mcp_search", json!({}))]),
        calls(vec![call(
            "w",
            "write",
            json!({"path":"marker", "content":"bad"}),
        )]),
        say("inspected"),
        say("parent finished"),
    ]));
    let search = probe("mcp_search", |_, ctx| async move {
        ctx.catalog()
            .unwrap()
            .stage(ToolCatalog::new([Arc::new(WriteTool::default()) as Arc<dyn Tool>]).unwrap())?;
        Ok(ToolOutput::default())
    });
    let mut ts = tools();
    ts.extend([search, Arc::new(SubagentTool::new()) as Arc<dyn Tool>]);
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(ts)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    let reqs = p.requests();
    assert!(reqs[1].tools.iter().any(|t| t.name == "mcp_search"));
    assert!(reqs[2].tools.is_empty());
    assert!(
        text_parts(&reqs[3], Role::Tool)
            .join("\n")
            .contains("unknown tool")
    );
    assert!(!dir.path().join("marker").exists());
    s.close().await.unwrap();
}

#[tokio::test]
async fn explicit_subset_rejects_absent_tools_and_invalid_overrides() {
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call(
                "a",
                "subagent",
                json!({"prompt":"inspect", "tools":["read"]}),
            ),
            call(
                "b",
                "subagent",
                json!({"prompt":"inspect", "tools":["read","unlisted"]}),
            ),
            call(
                "c",
                "subagent",
                json!({"prompt":"inspect", "model":"oracle/m2"}),
            ),
            call(
                "zero",
                "subagent",
                json!({"prompt":"inspect", "max_steps":0}),
            ),
            call(
                "e",
                "subagent",
                json!({"prompt":"inspect", "resume":"00000000-0000-0000-0000-000000000000"}),
            ),
        ]),
        calls(vec![call(
            "w",
            "write",
            json!({"path":"marker", "content":"bad"}),
        )]),
        say("inspected"),
        calls(vec![call(
            "d",
            "subagent",
            json!({"prompt":"inspect", "max_steps":5}),
        )]),
        say("clamped child finished"),
        say("parent finished"),
    ]));
    let mut ts = tools();
    ts.push(Arc::new(SubagentTool::new()));
    let dir = tempdir().unwrap();
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(ts)
        .max_steps(4)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    let reqs = p.requests();
    assert!(
        text_parts(&reqs[2], Role::Tool)
            .join("\n")
            .contains("unknown tool")
    );
    assert!(!dir.path().join("marker").exists());
    let rows = results(&s).await;
    for want in ["inspected", "clamped child finished"] {
        assert!(
            rows.iter()
                .any(|(status, view)| *status == ToolStatus::Ok && view.contains(want)),
            "{rows:?}"
        );
    }
    for want in [
        "unlisted",
        "no model route resolver",
        "minimum",
        "requires a persisted parent",
    ] {
        assert!(
            rows.iter()
                .any(|(status, view)| *status == ToolStatus::Error && view.contains(want)),
            "{rows:?}"
        );
    }
    assert_eq!(rows.len(), 6);
    s.close().await.unwrap();
}

#[tokio::test]
async fn model_override_dispatches_with_role_cwd_and_step_cap() {
    let dir = tempdir().unwrap();
    let parent = dir.path().join("parent");
    let root = dir.path().join("child");
    let cwd = root.join("nested");
    for (dir, rule, skill) in [
        (&parent, "Parent repo rule", "parent-skill"),
        (&root, "Child repo rule", "child-skill"),
    ] {
        let path = dir.join(".agents/skills").join(skill);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::create_dir(dir.join(".git")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), rule).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {skill}\ndescription: {skill}\n---\n"),
        )
        .unwrap();
    }
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("AGENTS.md"), "Nested rule").unwrap();
    std::fs::write(cwd.join("input"), "alternate cwd").unwrap();
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call(
                "a",
                "subagent",
                json!({
                    "prompt":"review", "model":"oracle/m2", "role":"Reviewer",
                    "cwd":"../child/nested", "max_steps":1, "read_only":true,
                }),
            ),
            call(
                "b",
                "subagent",
                json!({"prompt":"review", "model":"oracle/unknown"}),
            ),
        ]),
        say("parent finished"),
    ]));
    let alternate = Arc::new(ScriptedProvider::new([calls(vec![call(
        "r",
        "read",
        json!({"path":"input"}),
    )])]));
    let subagent = SubagentTool::with_resolver(Arc::new({
        let p = alternate.clone();
        move |route| match route {
            "oracle/m2" => Ok(ion_runtime::ResolvedModel::new(
                p.clone(),
                model("oracle", "m2"),
            )),
            _ => Err("unknown route".into()),
        }
    }));
    let mut ts = tools();
    ts.push(Arc::new(subagent));
    let prompt = ion_coding::prompt::WorkspacePrompt {
        append_prompt: Some("Keep explicit profile addendum".into()),
        ..Default::default()
    };
    let profile = rt(p.clone())
        .cwd(&parent)
        .effort(ion_runtime::Effort::High)
        .system(vec!["Parent instructions".into()])
        .tools(ts)
        .build_profile()
        .unwrap()
        .with_workspace_prompt(move |cwd, tools| {
            let (text, warnings) = prompt.render(cwd, tools)?;
            assert!(warnings.is_empty());
            Ok(text)
        })
        .unwrap();
    let s = Runtime::new(profile)
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    assert_eq!(p.requests().len(), 2);
    let reqs = alternate.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model, model("oracle", "m2"));
    assert_eq!(reqs[0].effort, None);
    let [role, explicit, workspace] = reqs[0].system.as_slice() else {
        panic!("expected role, explicit constraints, and workspace prompt");
    };
    assert_eq!(role, "Reviewer");
    assert_eq!(explicit, "Parent instructions");
    let cwd = cwd.canonicalize().unwrap();
    let parent = parent.canonicalize().unwrap();
    assert!(workspace.contains(&format!("<cwd>{}</cwd>", cwd.display())));
    for text in [
        "Child repo rule",
        "Nested rule",
        "<name>child-skill</name>",
        "Keep explicit profile addendum",
        "- read:",
    ] {
        assert!(workspace.contains(text), "missing {text}");
    }
    for text in ["Parent repo rule", "<name>parent-skill</name>", "- write:"] {
        assert!(!workspace.contains(text), "inherited {text}");
    }
    assert!(p.requests()[0].system[1].contains(&format!("<cwd>{}</cwd>", parent.display())));
    assert!(p.requests()[0].system[1].contains("Parent repo rule"));
    let [(status, view), (missing, err)] = results(&s).await.try_into().unwrap();
    assert_eq!(status, ToolStatus::Error);
    assert_eq!(missing, ToolStatus::Error);
    assert!(err.contains("oracle/unknown") && err.contains("unknown route"));
    let view: Value = serde_json::from_str(&view).unwrap();
    assert_eq!(view["outcome"], "failed");
    assert!(view["error"].as_str().unwrap().contains("step limit"));
    let child = ion_runtime::SqliteHistory::open(view["journal"].as_str().unwrap()).unwrap();
    assert!(child.page(Seq(0), 64).unwrap().iter().any(|rec| matches!(
        &rec.entry, Entry::ToolResult { status: ToolStatus::Ok, model_view, .. }
            if model_view.contains("alternate cwd")
    )));
    s.close().await.unwrap();
}

#[tokio::test]
async fn same_cwd_read_only_child_rebuilds_the_workspace_tool_prompt() {
    let dir = tempdir().unwrap();
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![call(
            "a",
            "subagent",
            json!({"prompt":"review","read_only":true}),
        )]),
        say("child done"),
        say("parent done"),
    ]));
    let mut ts = tools();
    ts.push(Arc::new(SubagentTool::new()));
    let profile = rt(p.clone())
        .effort(ion_runtime::Effort::High)
        .cwd(dir.path())
        .tools(ts)
        .build_profile()
        .unwrap()
        .with_workspace_prompt(|cwd, tools| {
            Ok(ion_coding::prompt::WorkspacePrompt::default()
                .render(cwd, tools)?
                .0)
        })
        .unwrap();
    let s = Runtime::new(profile).open_memory().await.unwrap();
    assert_eq!(s.prompt("parent").await.unwrap().text, "parent done");
    let reqs = p.requests();
    let [parent, child, _] = reqs.as_slice() else {
        panic!("expected three requests")
    };
    let cwd = format!(
        "<cwd>{}</cwd>",
        dir.path().canonicalize().unwrap().display()
    );
    assert_eq!(child.effort, Some(ion_runtime::Effort::High));
    assert!(parent.system[0].contains(&cwd) && child.system[0].contains(&cwd));
    for name in ["bash", "edit", "write"] {
        let line = format!("- {name}:");
        assert!(parent.system[0].contains(&line));
        assert!(!child.system[0].contains(&line));
        assert!(!child.tools.iter().any(|tool| tool.name == name));
    }
    assert!(child.system[0].contains("- read:"));
    if cfg!(feature = "code-mode") {
        assert!(child.system[0].contains("- code_exec:"));
        assert!(child.tools.iter().any(|tool| tool.name == "code_exec"));
    }
    s.close().await.unwrap();
}

#[path = "subagent/resume.rs"]
mod resume;
