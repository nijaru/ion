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
    s.page(Seq(0), 256)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|rec| match rec.entry {
            Entry::ToolResult {
                status, model_view, ..
            } => Some((status, model_view)),
            _ => None,
        })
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
            json!({"prompt":"inspect", "read_only":true, "tools":["read","write","bash","subagent","code_exec"]}),
        ),
        calls(vec![
            call("r", "read", json!({"path":"input"})),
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
        ["read"]
    );
    let child_results = text_parts(&reqs[2], Role::Tool).join("\n");
    assert!(
        child_results.contains("child can read this"),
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
            .stage(ToolCatalog::new([Arc::new(WriteTool::default()) as Arc<dyn Tool>]).unwrap());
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
            call("d", "subagent", json!({"prompt":"inspect", "max_steps":5})),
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
    assert_eq!(rows[0].0, ToolStatus::Ok);
    for ((status, view), msg) in rows[1..].iter().zip([
        "unlisted",
        "no model route resolver",
        "between 1 and 4",
        "requires a persisted parent",
    ]) {
        assert_eq!(*status, ToolStatus::Error);
        assert!(view.contains(msg), "{view}");
    }
    assert_eq!(rows.len(), 5);
    s.close().await.unwrap();
}

#[tokio::test]
async fn resume_reopens_journal_and_seals_full_truncated_output() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let answer = "\"🦀\n".repeat(3000);
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"remember the first task"})),
        say(&answer),
        say("parent finished"),
    ]));
    let s = rt(p)
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    let hist = s.history().unwrap();
    let first = s.prompt("first").await.unwrap();
    let rows = results(&s).await;
    let view: Value = serde_json::from_str(&rows[0].1).unwrap();
    let id = view["child_id"].as_str().unwrap();
    let journal = dir
        .path()
        .canonicalize()
        .unwrap()
        .join(format!("child-{id}.db"));
    assert_eq!(view["journal"], journal.to_str().unwrap());
    assert!(journal.is_file());
    let preview = view["text"].as_str().unwrap();
    assert!(preview.len() < answer.len() && answer.starts_with(preview));
    let artifact = hist
        .page(Seq(0), 64)
        .unwrap()
        .into_iter()
        .find_map(|rec| match rec.entry {
            Entry::ToolResult { artifact, .. } => artifact,
            _ => None,
        })
        .unwrap();
    assert!(artifact.complete);
    assert_eq!(
        hist.artifact_slice(&artifact.id, 0, answer.len()).unwrap(),
        answer.as_bytes()
    );
    s.close().await.unwrap();

    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "subagent", json!({"prompt":"continue", "resume":id})),
            call(
                "b",
                "subagent",
                json!({"prompt":"invalid", "resume":"../parent"}),
            ),
            call(
                "c",
                "subagent",
                json!({"prompt":"missing", "resume":"00000000-0000-0000-0000-000000000000"}),
            ),
        ]),
        say("continued"),
        say("parent finished"),
    ]));
    let s = rt(p.clone())
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_existing(&db)
        .await
        .unwrap();
    s.prompt("follow up").await.unwrap();
    let reqs = p.requests();
    assert_eq!(
        text_parts(&reqs[1], Role::User),
        ["remember the first task", "continue"]
    );
    assert_eq!(text_parts(&reqs[1], Role::Assistant), [answer.as_str()]);
    let rows = results(&s).await;
    let next: Value = serde_json::from_str(&rows[1].1).unwrap();
    assert_eq!(next["child_id"], id);
    assert_eq!(next["journal"], view["journal"]);
    assert_eq!(next["turn"], 2);
    assert_eq!(next["text"], "continued");
    assert_eq!(rows[2].0, ToolStatus::Error);
    assert!(rows[2].1.contains("invalid child resume ID"));
    assert_eq!(rows[3].0, ToolStatus::Error);
    assert!(
        !journal
            .with_file_name("child-00000000-0000-0000-0000-000000000000.db")
            .exists()
    );
    assert_eq!(s.wait(first.turn).await.unwrap(), first);
    s.close().await.unwrap();
}

#[tokio::test]
async fn model_override_dispatches_with_role_cwd_and_step_cap() {
    let dir = tempdir().unwrap();
    let cwd = dir.path().join("nested");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("input"), "alternate cwd").unwrap();
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call(
                "a",
                "subagent",
                json!({
                    "prompt":"review", "model":"oracle/m2", "role":"Reviewer",
                    "cwd":"nested", "max_steps":1,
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
            "oracle/m2" => Ok((p.clone(), model("oracle", "m2"))),
            _ => Err("unknown route".into()),
        }
    }));
    let mut ts = tools();
    ts.push(Arc::new(subagent));
    let s = rt(p.clone())
        .cwd(dir.path())
        .system(vec!["Parent instructions".into()])
        .tools(ts)
        .build()
        .unwrap()
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    assert_eq!(p.requests().len(), 2);
    let reqs = alternate.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model, model("oracle", "m2"));
    assert_eq!(reqs[0].system, ["Reviewer\n\nParent instructions"]);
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
