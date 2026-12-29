#![allow(clippy::unwrap_used)]

#[path = "subagent/background.rs"]
mod background;
#[path = "subagent/fork.rs"]
mod fork;
#[path = "subagent/messages.rs"]
mod messages;
#[path = "subagent/parallel.rs"]
mod parallel;
#[path = "subagent/structured.rs"]
mod structured;

use std::sync::Arc;

use ion_agent::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, Request, Response, Role, Runtime,
    ScriptedProvider, Seq, Session, StopReason, Tool, ToolCatalog, ToolContext, ToolError,
    ToolOutput, ToolSpec, ToolStatus, TurnOutcome, Usage, fn_tool,
};
use ion_harness::{SubagentTool, WriteTool, tools};
use serde_json::{Value, json};
use tempfile::tempdir;

fn model(provider: &str, name: &str) -> ModelRef {
    ModelRef {
        provider: ProviderId(provider.into()),
        model: ModelId(name.into()),
    }
}

struct TestRoutes(Vec<ion_agent::ResolvedModel>);

impl ion_harness::SubagentRoutes for TestRoutes {
    fn resolve(&self, id: &str) -> Result<ion_agent::ResolvedModel, String> {
        self.0
            .iter()
            .find(|r| format!("{}/{}", r.model.provider.0, r.model.model.0) == id)
            .cloned()
            .ok_or_else(|| "unknown route".into())
    }
    fn list(&self) -> Vec<ion_harness::SubagentModelInfo> {
        self.0
            .iter()
            .map(|r| ion_harness::SubagentModelInfo {
                id: format!("{}/{}", r.model.provider.0, r.model.model.0),
                efforts: vec![ion_ai::Effort::Low, ion_ai::Effort::XHigh],
                default_effort: r.effort,
                active: false,
            })
            .collect()
    }
}

fn routed(provider: Arc<ScriptedProvider>, model: ModelRef) -> SubagentTool {
    SubagentTool::with_routes(Arc::new(TestRoutes(vec![ion_agent::ResolvedModel::new(
        provider, model,
    )])))
}

#[tokio::test]
async fn models_lists_only_route_metadata_without_launching_a_child() {
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"action":"models"})),
        say("done"),
    ]));
    let mut route = ion_agent::ResolvedModel::new(p.clone(), model("script", "test"));
    route.effort = Some(ion_ai::Effort::Low);
    let tool = SubagentTool::with_routes(Arc::new(TestRoutes(vec![route])));
    let s = rt(p.clone())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    s.prompt("list").await.unwrap();
    assert_eq!(p.requests().len(), 2);
    let view: Value = serde_json::from_str(&results(&s).await[0].1).unwrap();
    assert_eq!(
        view,
        json!({"models":[{"id":"script/test","active":true,"efforts":["low","xhigh"],"default_effort":"low"}],"truncated":false})
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn models_budget_keeps_whole_entries_and_counts_json_escaping() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let routes = ["é\"\n", "second", "third"]
        .map(|name| ion_agent::ResolvedModel::new(provider.clone(), model("script", name)));
    let tool = SubagentTool::with_routes(Arc::new(TestRoutes(routes.into())));
    let list = |budget| {
        tool.execute(
            json!({"action":"models"}),
            ToolContext::new(Default::default(), Default::default(), budget),
        )
    };
    let full = list(1024).await.unwrap();
    let all: Value = serde_json::from_str(&full.model_view).unwrap();
    let entries = all["models"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    let pages: Vec<_> = (0..=entries.len())
        .rev()
        .map(|n| json!({"models": &entries[..n], "truncated": n < entries.len()}))
        .collect();
    for budget in 2..=full.model_view.len() {
        let out = list(budget).await.unwrap();
        assert!(out.model_view.len() <= budget);
        let view: Value = serde_json::from_str(&out.model_view).unwrap();
        if let Some(expected) = pages.iter().find(|page| page.to_string().len() <= budget) {
            assert_eq!(&view, expected);
            assert_eq!(view["truncated"], out.truncated);
        } else {
            assert!(out.truncated);
        }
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

fn rt(p: Arc<ScriptedProvider>) -> ion_agent::RuntimeBuilder {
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
async fn default_child_can_search_but_not_write_or_run_shell() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("input"), "child can read this").unwrap();
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"inspect"})),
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
        ion_harness::read_only_tools()
            .into_iter()
            .filter(|tool| tool.spec().name == "ls"),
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
        expected.insert(0, "codemode");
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
async fn read_only_child_codemode_sees_only_its_active_tools() {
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
        delegate(json!({"prompt":"inspect"})),
        calls(vec![call("c", "codemode", json!({"code":code}))]),
        say("inspected"),
        say("parent finished"),
    ]));
    let mut ts = ion_harness::base_tools_with_env(ion_harness::ChildEnv::default());
    ts.push(Arc::new(ion_harness::code_mode::CodeExecTool::new(
        ion_harness::code_mode::CodeLimits::default().allow_untracked_memory(),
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
        ["codemode", "find", "grep", "read"]
    );
    let child_result = text_parts(&reqs[2], Role::Tool).join("\n");
    assert!(
        child_result.contains(r#""available":["find","grep","read"]"#),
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
        delegate(json!({"prompt":"inspect", "tools":["stage"]})),
        calls(vec![call("s", "stage", json!({}))]),
        calls(vec![call(
            "w",
            "write",
            json!({"path":"marker", "content":"bad"}),
        )]),
        say("inspected"),
        say("parent finished"),
    ]));
    let stage = probe("stage", |_, ctx| async move {
        ctx.catalog()
            .unwrap()
            .stage(ToolCatalog::new([Arc::new(WriteTool::default()) as Arc<dyn Tool>]).unwrap())?;
        Ok(ToolOutput::default())
    });
    let mut ts = tools();
    ts.extend([stage, Arc::new(SubagentTool::new()) as Arc<dyn Tool>]);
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
    assert!(reqs[1].tools.iter().any(|t| t.name == "stage"));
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
async fn four_rounds_of_discovery_leave_room_for_the_final_report() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("input"), "evidence").unwrap();
    let mut steps = vec![delegate(
        json!({"prompt":"investigate", "label":"Check boundaries"}),
    )];
    for i in 0..4 {
        steps.push(calls(vec![
            ContentPart::Text("progress 界 ".repeat(200)),
            call(&format!("read{i}"), "read", json!({"path":"input"})),
        ]));
    }
    steps.extend([say("verified input:1"), say("parent finished")]);
    let p = Arc::new(ScriptedProvider::new(steps));
    let mut ts = tools();
    ts.push(Arc::new(SubagentTool::new()));
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(ts)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    let requests = p.requests();
    assert_eq!(requests.len(), 7);
    let schema = &requests[0]
        .tools
        .iter()
        .find(|t| t.name == "subagent")
        .unwrap()
        .schema;
    for name in ["read_only", "role"] {
        assert!(schema["properties"].get(name).is_none());
    }
    let report: Value = serde_json::from_str(text_parts(&requests[6], Role::Tool)[0]).unwrap();
    assert_eq!(report["text"], "verified input:1");
    assert_eq!(report["truncated"], false);
    assert!(report.get("resume").is_none());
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
                "override",
                "subagent",
                json!({"prompt":"inspect", "read_only":false}),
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
            json!({"prompt":"inspect", "tools":[]}),
        )]),
        say("reasoning child finished"),
        say("parent finished"),
    ]));
    let mut ts = tools();
    ts.push(Arc::new(SubagentTool::new()));
    let dir = tempdir().unwrap();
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
    assert!(
        text_parts(&reqs[2], Role::Tool)
            .join("\n")
            .contains("unknown tool")
    );
    assert!(!dir.path().join("marker").exists());
    assert!(reqs[4].tools.is_empty());
    let rows = results(&s).await;
    for want in ["inspected", "reasoning child finished"] {
        assert!(
            rows.iter()
                .any(|(status, view)| *status == ToolStatus::Ok && view.contains(want)),
            "{rows:?}"
        );
    }
    for want in [
        "unlisted",
        "no model route resolver",
        "read_only",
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
async fn model_override_dispatches_with_child_workspace_and_parent_instructions() {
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
            format!("---\nname: {skill}\ndescription: {skill}\n---\nUse {skill}."),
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
                    "prompt":"review", "model":"oracle/m2", "label":"Reviewer",
                    "cwd":"../child/nested",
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
    let alternate = Arc::new(ScriptedProvider::new([
        calls(vec![call("r", "read", json!({"path":"input"}))]),
        say("reviewed"),
    ]));
    let subagent = routed(alternate.clone(), model("oracle", "m2"));
    let mut ts = tools();
    ts.push(Arc::new(subagent));
    let prompt = ion_harness::prompt::WorkspacePrompt {
        append_prompt: Some("Keep explicit profile addendum".into()),
        ..Default::default()
    };
    let profile = rt(p.clone())
        .cwd(&parent)
        .effort(ion_agent::Effort::High)
        .system(vec!["Parent instructions".into()])
        .tools(ts)
        .build_profile()
        .unwrap()
        .with_workspace_prompt(move |cwd| {
            let (render, resources) = prompt.load(cwd)?;
            assert!(resources.warnings.is_empty());
            Ok(render)
        })
        .unwrap();
    let s = Runtime::new(profile)
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    assert_eq!(p.requests().len(), 2);
    let reqs = alternate.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].model, model("oracle", "m2"));
    assert_eq!(reqs[0].effort, None);
    let [explicit, workspace] = reqs[0].system.as_slice() else {
        panic!("expected explicit constraints, and workspace prompt");
    };
    assert_eq!(explicit, "Parent instructions");
    let cwd = cwd.canonicalize().unwrap();
    let parent = parent.canonicalize().unwrap();
    assert!(workspace.contains(&format!("<cwd>{}</cwd>", cwd.display())));
    for text in [
        "Child repo rule",
        "Nested rule",
        "<name>child-skill</name>",
        "Keep explicit profile addendum",
        "Use read to load",
    ] {
        assert!(workspace.contains(text), "missing {text}");
    }
    assert!(reqs[0].tools.iter().any(|tool| tool.name == "read"));
    assert!(!reqs[0].tools.iter().any(|tool| tool.name == "write"));
    for text in ["Parent repo rule", "<name>parent-skill</name>"] {
        assert!(!workspace.contains(text), "inherited {text}");
    }
    assert!(p.requests()[0].system[1].contains(&format!("<cwd>{}</cwd>", parent.display())));
    assert!(p.requests()[0].system[1].contains("Parent repo rule"));
    let [(status, view), (missing, err)] = results(&s).await.try_into().unwrap();
    assert_eq!(status, ToolStatus::Ok);
    assert_eq!(missing, ToolStatus::Error);
    assert!(err.contains("oracle/unknown") && err.contains("unknown route"));
    let view: Value = serde_json::from_str(&view).unwrap();
    assert_eq!(view["outcome"], "completed");
    assert_eq!(view["text"], "reviewed");
    let child = ion_agent::SqliteHistory::open(view["journal"].as_str().unwrap()).unwrap();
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
        calls(vec![call("a", "subagent", json!({"prompt":"review"}))]),
        say("child done"),
        say("parent done"),
    ]));
    let mut ts = tools();
    ts.push(Arc::new(SubagentTool::new()));
    let profile = rt(p.clone())
        .effort(ion_agent::Effort::High)
        .cwd(dir.path())
        .tools(ts)
        .build_profile()
        .unwrap()
        .with_workspace_prompt(|cwd| {
            Ok(ion_harness::prompt::WorkspacePrompt::default().load(cwd)?.0)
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
    assert_eq!(child.effort, Some(ion_agent::Effort::High));
    assert!(parent.system[0].contains(&cwd) && child.system[0].contains(&cwd));
    for rule in [
        "command_id",
        "Read a file before editing",
        "New child defaults:",
    ] {
        assert!(parent.system[0].contains(rule));
        assert!(!child.system[0].contains(rule));
    }
    for name in ["bash", "edit", "write"] {
        assert!(parent.tools.iter().any(|tool| tool.name == name));
        assert!(!child.tools.iter().any(|tool| tool.name == name));
    }
    assert!(child.tools.iter().any(|tool| tool.name == "read"));
    if cfg!(feature = "code-mode") {
        assert!(child.system[0].contains("bash tool is disabled"));
        assert!(child.tools.iter().any(|tool| tool.name == "codemode"));
    }
    s.close().await.unwrap();
}

#[path = "subagent/resume.rs"]
mod resume;
