#![cfg(feature = "code-mode")]
#![allow(clippy::unwrap_used)]

use std::{path::PathBuf, sync::Arc, time::Duration};

use ion_agent::{
    CancellationToken, ContentPart, Entry, Hook, HookDecision, HookFuture, HookPipeline, Message,
    ModelId, ModelRef, PreToolCall, ProviderId, Response, Role, Runtime, ScriptedProvider, Seq,
    StopReason, Tool, ToolContext, ToolError, ToolOutput, ToolSpec, ToolStatus, TurnOutcome,
    fn_tool,
};
use ion_harness::code_mode::{
    CodeError, CodeExecTool, CodeLimits, CodeOutcome, CodeRuntime, CodeStep, MontyRuntime,
};
use ion_session::{ReplayPolicy, SqliteHistory};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Semaphore;

fn response(parts: Vec<ContentPart>, stop: StopReason) -> Response {
    Response {
        parts,
        stop,
        usage: None,
        response_id: None,
    }
}

fn provider(args: Value) -> ScriptedProvider {
    ScriptedProvider::new([
        response(
            vec![ContentPart::ToolCall {
                id: "script".into(),
                name: "codemode".into(),
                args,
                replay: None,
            }],
            StopReason::ToolUse,
        ),
        response(vec![ContentPart::Text("done".into())], StopReason::EndTurn),
    ])
}

fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    }
}

fn ctx(budget: usize) -> ToolContext {
    ToolContext::new(PathBuf::new(), CancellationToken::new(), budget)
}

fn result(entries: &[ion_session::Record]) -> (ToolStatus, &str) {
    entries
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolResult {
                tool,
                status,
                model_view,
                ..
            } if tool == "codemode" => Some((*status, model_view.as_str())),
            _ => None,
        })
        .unwrap()
}

fn read_result(view: &str) -> Value {
    serde_json::from_str(
        view.lines()
            .nth(1)
            .unwrap()
            .strip_prefix("result=")
            .unwrap(),
    )
    .unwrap()
}

async fn complete(code: &str, limits: CodeLimits) -> Result<CodeOutcome, CodeError> {
    let step = MontyRuntime
        .start(code.into(), json!({}), limits, &ctx(1024))
        .await?;
    let CodeStep::Complete(out) = step else {
        panic!("unexpected host call")
    };
    Ok(out)
}

#[tokio::test]
async fn scratchpad_commits_only_successful_scripts_and_follows_the_fork_cut() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let fork = dir.path().join("fork.db");
    let run = async |db: &std::path::Path, code: &str| {
        let rt = Runtime::builder(provider(json!({"code":code})), model())
            .tools(vec![Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )) as Arc<dyn Tool>])
            .build()
            .unwrap();
        let s = rt.open_or_create(db).await.unwrap();
        let history = SqliteHistory::open(db).unwrap();
        let start = history.rev().unwrap();
        s.prompt("run").await.unwrap();
        s.close().await.unwrap();
        let page = history.page(start, 64).unwrap();
        assert!(!page.iter().any(|r| matches!(
            r.entry,
            Entry::ToolResult {
                scratch: Some(_),
                ..
            }
        )));
        let (status, view) = result(&page);
        (status, view.to_owned())
    };
    let check = async |db: &std::path::Path, code: &str, expected: Value| {
        let (status, view) = run(db, code).await;
        assert_eq!(status, ToolStatus::Ok, "{view}");
        assert_eq!(read_result(&view), expected);
    };
    check(
        &db,
        "store('k', {'a': [1]})\nx = load('k')\nx['a'].append(2)\nload('k')",
        json!({"a":[1]}),
    )
    .await;
    let history = SqliteHistory::open(&db).unwrap();
    let cut = history.fork_cut(history.rev().unwrap()).unwrap();
    for script in [
        "store('k', 99)\nraise ValueError('boom')",
        "store('k', 99)\nstore('a', 'a'*70000)\nstore('b', 'b'*70000)",
    ] {
        let (status, view) = run(&db, script).await;
        assert_eq!(status, ToolStatus::Error, "{view}");
    }
    check(&db, "load('k')", json!({"a":[1]})).await;
    check(&db, "store('k', None)\nload('k')", Value::Null).await;
    check(&db, "load('k')", Value::Null).await;
    ion_session::SqliteJournal::fork_journal(
        &db,
        &fork,
        ion_session::SessionId("fork".into()),
        &cut,
    )
    .unwrap();
    check(&fork, "load('k')", json!({"a":[1]})).await;
}

#[tokio::test]
async fn reads_and_aggregates_under_wal_custody() {
    let dir = tempdir().unwrap();
    for (path, text) in [
        ("one", "keep cat\ndrop dog\n"),
        ("two", "drop elm\nkeep oak\n"),
    ] {
        std::fs::write(dir.path().join(path), text).unwrap();
    }
    let db = dir.path().join("session.db");
    let script = r#"
try:
    call_tool("list_tools", {})
    assert False
except RuntimeError as err:
    assert "print(list_tools())" in str(err)
available = [tool["name"] for tool in list_tools("READ")]
assert "read" in available
assert "bash" not in available
assert list_tools("toolbox") == []
try:
    api("toolbox")
    assert False
except RuntimeError:
    pass
try:
    call_tool("toolbox", {})
    assert False
except RuntimeError:
    pass
schema = api("read")["schema"]
assert "path" in schema["properties"]
try:
    api("codemode")
    assert False
except RuntimeError:
    pass
matches = []
for path in INPUT["paths"]:
    result = call_tool(name="read", args={"path": path})
    assert result["ok"]
    matches.extend(line for line in result["output"].splitlines() if line.startswith("keep "))
print("filtered", len(matches))
{"matches": matches, "has_read": "read" in available, "has_self": "codemode" in available}
"#;
    let mut tools = ion_harness::base_tools_with_env(ion_harness::ChildEnv::default());
    tools.push(Arc::new(CodeExecTool::new(
        CodeLimits::default().allow_untracked_memory(),
    )));
    let rt = Runtime::builder(
        provider(json!({"code": script, "input": {"paths": ["one", "two"]}})),
        model(),
    )
    .cwd(dir.path())
    .catalog(
        ion_agent::ToolCatalog::new(tools)
            .unwrap()
            .with_toolbox(Some("mcp__"))
            .unwrap(),
    )
    .build()
    .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    assert_eq!(s.prompt("run").await.unwrap().text, "done");

    let h = SqliteHistory::open(&db).unwrap();
    let page = h.page(Seq(0), 64).unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert_eq!(
        read_result(view),
        json!({
            "matches": ["keep cat", "keep oak"], "has_read": true, "has_self": false
        })
    );
    assert!(view.starts_with("host_calls=9\n") && view.ends_with("stdout:\nfiltered 2\n"));
    let parent = page
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolIntent {
                occ, tool, replay, ..
            } if tool == "codemode" => {
                assert_eq!(*replay, ReplayPolicy::Unsafe);
                Some(*occ)
            }
            _ => None,
        })
        .unwrap();
    let mut intents = Vec::new();
    let mut observed = Vec::new();
    for r in &page {
        match &r.entry {
            Entry::ChildToolIntent {
                parent: p,
                tool,
                args,
                ..
            } => {
                assert_eq!((*p, tool.as_str()), (parent, "read"));
                intents.push((r.seq, args["path"].as_str().unwrap()));
            }
            Entry::ChildToolObserved { occ, status, .. } => {
                assert_eq!(*status, ToolStatus::Ok);
                assert!(occ.seq < r.seq);
                observed.push(occ.seq);
            }
            _ => {}
        }
    }
    assert_eq!(
        intents.iter().map(|i| i.1).collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert_eq!(observed, intents.iter().map(|i| i.0).collect::<Vec<_>>());
    s.close().await.unwrap();
}

struct Deny;

impl Hook for Deny {
    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(async move {
            Ok(if call.tool == "probe" && call.args["path"] == "private" {
                HookDecision::Deny("private path blocked".into())
            } else {
                HookDecision::Allow
            })
        })
    }
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("Test tool {name}"),
        schema: json!({"type": "object"}),
    }
}

#[tokio::test]
async fn code_mode_can_collect_a_managed_command_without_parsing_output() {
    let script = r#"
job = call_tool("bash", {"command": "read value; echo got-$value", "yield_ms": 0})
assert job["ok"] and job["command_id"]
result = call_tool("bash", {"command_id": job["command_id"], "stdin": "ok\n", "yield_ms": 5000})
assert result["ok"] and result["command_id"] is None
"got-ok" in result["output"]
"#;
    let rt = Runtime::builder(provider(json!({"code":script})), model())
        .tools(vec![
            Arc::new(ion_harness::BashTool::default()),
            Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )),
        ])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert_eq!(read_result(view), true);
    s.close().await.unwrap();
}

#[tokio::test]
async fn failed_wrapper_keeps_exact_child_publication_and_diff_on_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("value");
    std::fs::write(&path, "old\n").unwrap();
    let db = dir.path().join("work.db");
    let code = r#"
call_tool("edit", {"path":"value", "edits":[{"old_text":"old","new_text":"new"}]})
1 / 0
"#;
    let rt = Runtime::builder(provider(json!({"code":code})), model())
        .cwd(dir.path())
        .tools(vec![
            Arc::new(ion_harness::EditTool::default()),
            Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )),
        ])
        .build()
        .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    s.prompt("run").await.unwrap();
    s.close().await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    std::fs::write(&path, "external\n").unwrap();
    let history = SqliteHistory::open(&db).unwrap();
    let records = history.page(Seq(0), 64).unwrap();
    assert_eq!(result(&records).0, ToolStatus::Error);
    let mut transcript = ion_session::Transcript::new();
    for rec in &records {
        assert!(transcript.apply(rec));
    }
    let changes: Vec<_> = transcript
        .items()
        .iter()
        .filter(|i| transcript.change_paths(i.id).is_some())
        .collect();
    let [item] = changes.as_slice() else {
        panic!("expected one published edit")
    };
    assert_eq!(transcript.change_paths(item.id).unwrap(), ["value"]);
    let ion_session::ItemKind::Tool {
        artifact: Some(diff),
        ..
    } = &item.kind
    else {
        panic!("missing child artifact")
    };
    let raw = String::from_utf8(history.artifact_slice(&diff.id, 0, 4096).unwrap()).unwrap();
    assert!(raw.contains("-old") && raw.contains("+new") && !raw.contains("external"));
    let cfg = ion_session::ContextConfig {
        keep_recent_turns: 0,
        max_input_bytes: 32768,
        reply_reserve_bytes: 512,
    };
    let plan = ion_session::prepare_compaction_prefix(&records, &cfg, None).unwrap();
    assert_eq!(plan.files.modified, ["value"]);
}

#[tokio::test]
async fn failed_script_keeps_nested_commands_discoverable_without_exposing_computed_text() {
    let code = r#"
for i in range(8):
    command = "echo private" + "tail; read value; echo private" + "command"
    job = call_tool("bash", {"command": command, "yield_ms": 0, "timeout_secs": 30})
    assert job["command_id"]
1 / 0
"#;
    let invoke = |name: &str, args| {
        response(
            vec![ContentPart::ToolCall {
                id: name.into(),
                name: name.into(),
                args,
                replay: None,
            }],
            StopReason::ToolUse,
        )
    };
    let provider = Arc::new(ScriptedProvider::new([
        invoke("codemode", json!({"code":code})),
        invoke("bash", json!({"command":"echo extra","yield_ms":0})),
        response(vec![ContentPart::Text("done".into())], StopReason::EndTurn),
    ]));
    let rt = Runtime::builder(provider.clone(), model())
        .tools(vec![
            Arc::new(ion_harness::BashTool::default()),
            Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )),
        ])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    assert_eq!(result(&page).0, ToolStatus::Error);
    let ids: Vec<_> = page
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ChildToolObserved {
                status: ToolStatus::Yielded,
                model_view,
                ..
            } => model_view
                .lines()
                .next()?
                .strip_prefix("Running: command_id="),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 8);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    for req in &requests[1..] {
        let text = serde_json::to_string(&req.messages).unwrap();
        assert!(!text.contains("privatetail") && !text.contains("privatecommand"));
        for id in &ids {
            assert!(text.contains(id));
        }
    }
    let full = page
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolResult {
                tool, model_view, ..
            } if tool == "bash" => Some(model_view),
            _ => None,
        })
        .unwrap();
    assert!(full.contains("8 active"));
    for id in &ids {
        assert!(full.contains(id));
    }
    // One explicit collection frees exactly one slot. Shutdown still owns
    // the rest and must account for them as model-launched.
    s.run_tool(ion_session::OperatorCall {
        tool: "bash".into(),
        args: json!({"command_id":ids[0], "stdin":"ok\n", "yield_ms":5000}),
        include_in_context: false,
    })
    .await
    .unwrap()
    .wait()
    .await
    .unwrap();
    let closed = s.close().await.unwrap();
    assert!(closed.cleanup_errors.is_empty());
    assert_eq!(closed.commands.len(), 7);
    assert!(
        closed
            .commands
            .iter()
            .all(|c| c.model_launched && c.id.to_string() != ids[0])
    );
}

#[tokio::test]
async fn nested_edit_reports_a_cut_preview_even_when_the_artifact_fits() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("value");
    std::fs::write(&path, "old\n").unwrap();
    let code = r#"
r = call_tool("edit", {"path":"value", "edits":[{"old_text":"old","new_text":"x" * 4000}]})
[r["ok"], "[diff cut; read file]" in r["output"], r["truncated"]]
"#;
    let rt = Runtime::builder(provider(json!({"code":code})), model())
        .cwd(dir.path())
        .tools(vec![
            Arc::new(ion_harness::EditTool::default()),
            Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )),
        ])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    s.close().await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "x".repeat(4000) + "\n"
    );
    assert_eq!(read_result(view), json!([true, true, true]));
}

#[tokio::test]
async fn bash_truncation_depends_on_capture_not_stdout() {
    let script = r#"
literal = call_tool("bash", {"command": "echo '[Truncated]'"})
large = call_tool("bash", {"command": "printf '%1000000s' x"})
assert literal["ok"] and large["ok"]
[literal["truncated"], large["truncated"]]
"#;
    let mut tools = ion_harness::base_tools_with_env(ion_harness::ChildEnv::default());
    tools.push(Arc::new(CodeExecTool::new(
        CodeLimits::default().allow_untracked_memory(),
    )));
    let rt = Runtime::builder(provider(json!({"code": script})), model())
        .tools(tools)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert_eq!(read_result(view), json!([false, true]));
    s.close().await.unwrap();
}

#[tokio::test]
async fn nested_tool_reports_runtime_clipping_but_not_an_exact_fit() {
    for extra in [0, 1] {
        let probe = fn_tool(spec("probe"), move |_: Value, ctx| async move {
            Ok(ToolOutput {
                model_view: "x".repeat(ctx.byte_budget + extra),
                ..Default::default()
            })
        });
        let script = "call_tool('probe')['truncated']";
        let rt = Runtime::builder(provider(json!({"code": script})), model())
            .tools(vec![
                Arc::new(CodeExecTool::new(
                    CodeLimits::default().allow_untracked_memory(),
                )),
                Arc::new(probe),
            ])
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        s.prompt("run").await.unwrap();
        let page = s.page(Seq(0), 64).await.unwrap();
        let (status, view) = result(&page);
        assert_eq!(status, ToolStatus::Ok, "{view}");
        assert_eq!(read_result(view), extra != 0);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn nested_tool_discloses_clipping_after_a_child_spends_shared_budget() {
    let child = fn_tool(spec("child"), |_: Value, _| async {
        Ok(ToolOutput {
            model_view: "x".into(),
            ..Default::default()
        })
    });
    let probe = fn_tool(spec("probe"), |_: Value, ctx| async move {
        ctx.invoke_tool("child", json!({})).await?;
        Ok(ToolOutput {
            model_view: "x".repeat(ctx.byte_budget),
            ..Default::default()
        })
    });
    // The probe spends the shared budget. Even a single omitted byte on the
    // next call must be marked, despite the longer replacement notice.
    let script = "call_tool('probe')['truncated'] and call_tool('child')['truncated']";
    let rt = Runtime::builder(provider(json!({"code": script})), model())
        .tools(vec![
            Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )),
            Arc::new(probe),
            Arc::new(child),
        ])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert_eq!(read_result(view), true);
    s.close().await.unwrap();
}

#[tokio::test]
async fn hook_denial_raises_runtime_error_before_execution() {
    let probe: Arc<dyn Tool> = Arc::new(fn_tool(spec("probe"), |_: Value, _| async {
        panic!("denied tool executed");
        #[allow(unreachable_code)]
        Ok(ToolOutput::default())
    }));
    let script = r#"
error = ""
try:
    call_tool("probe", {"path": "private"})
except RuntimeError as e:
    error = str(e)
error
"#;
    let rt = Runtime::builder(provider(json!({"code": script})), model())
        .tools(vec![
            Arc::new(CodeExecTool::new(
                CodeLimits::default().allow_untracked_memory(),
            )),
            probe,
        ])
        .hooks(HookPipeline::new(vec![Arc::new(Deny)]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    let (status, view) = result(&page);
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert!(
        read_result(view)
            .as_str()
            .unwrap()
            .contains("private path blocked")
    );
    assert!(!page.iter().any(|r| matches!(
        r.entry,
        Entry::ChildToolIntent { .. } | Entry::ChildToolObserved { .. }
    )));
    s.close().await.unwrap();
}

#[tokio::test]
async fn sandbox_denies_os_suspensions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("untouched");
    let path_literal = serde_json::to_string(&path).unwrap();
    for code in [
        "import os\nos.getenv('HOME')".into(),
        format!("open({path_literal}, 'w')"),
        "import time\ntime.sleep(1)".into(),
        "import socket".into(),
    ] {
        let Err(CodeError::Runtime(err)) =
            complete(&code, CodeLimits::default().allow_untracked_memory()).await
        else {
            panic!("expected OS access error for {code}");
        };
        if err.contains("PermissionError") {
            assert!(
                err.contains("call_tool(") && err.contains("list_tools()"),
                "{err}"
            );
        }
        assert!(
            err.contains("PermissionError") || err.contains("ModuleNotFoundError"),
            "{err}"
        );
    }
    assert!(!path.exists());
}

#[tokio::test]
async fn host_wait_time_is_excluded_from_vm_budget() {
    let cx = ctx(1024);
    let limits = CodeLimits {
        max_duration: Duration::from_millis(100),
        ..CodeLimits::default().allow_untracked_memory()
    };
    let CodeStep::Yield { state, .. } = MontyRuntime
        .start(
            "reply = list_tools()\nlen(reply)".into(),
            json!({}),
            limits,
            &cx,
        )
        .await
        .unwrap()
    else {
        panic!("expected a suspension")
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    let CodeStep::Complete(out) = MontyRuntime
        .resume(state, Ok(json!(["tool"])), &cx)
        .await
        .unwrap()
    else {
        panic!("expected completion")
    };
    assert_eq!(out.value, 1);
}

#[tokio::test]
async fn conversion_and_utf8_artifact_output() {
    let out = CodeExecTool::new(CodeLimits::default().allow_untracked_memory())
        .execute(
            json!({"code": "print('é' * 30)\n(INPUT['number'], None, True, 1.5)",
               "input": {"number": u64::MAX}}),
            ctx(63),
        )
        .await
        .unwrap();
    let raw = String::from_utf8(out.raw.unwrap()).unwrap();
    assert_eq!(read_result(&raw), json!([u64::MAX, null, true, 1.5]));
    assert!(raw.ends_with(&format!("{}\n", "é".repeat(30))));
    let prefix = out
        .model_view
        .strip_suffix("\n[output truncated]")
        .expect("truncated codemode output should include truncation marker");
    assert!(raw.starts_with(prefix));
    assert!(out.model_view.len() <= 63);
    assert!(!out.raw_truncated);
    for code in [
        "{1: 'bad key'}",
        "float('nan')",
        "float('inf')",
        "x = []\nx.append(x)\nx",
    ] {
        assert!(
            matches!(
                complete(code, CodeLimits::default().allow_untracked_memory()).await,
                Err(CodeError::Conversion(_) | CodeError::LimitExceeded(_))
            ),
            "{code}"
        );
    }
}

async fn wait(signal: &Semaphore) {
    tokio::time::timeout(Duration::from_secs(5), signal.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
}

#[tokio::test]
async fn cancellation_waits_for_the_nested_tool_to_exit() {
    let entered = Arc::new(Semaphore::new(0));
    let cancelled = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (a, b, c) = (entered.clone(), cancelled.clone(), release.clone());
    let slow: Arc<dyn Tool> = Arc::new(fn_tool(spec("slow"), move |_: Value, ctx: ToolContext| {
        let (a, b, c) = (a.clone(), b.clone(), c.clone());
        async move {
            a.add_permits(1);
            ctx.cancel.cancelled().await;
            b.add_permits(1);
            wait(&c).await;
            Err(ToolError::Cancelled)
        }
    }));
    let rt = Runtime::builder(
        provider(json!({"code": "call_tool('slow')\ncall_tool('slow')"})),
        model(),
    )
    .tools(vec![
        Arc::new(CodeExecTool::new(
            CodeLimits::default().allow_untracked_memory(),
        )),
        slow,
    ])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("run".into())],
        })
        .await
        .unwrap()
        .turn();
    wait(&entered).await;
    let (stopped, ()) = tokio::join!(s.interrupt(), async {
        wait(&cancelled).await;
        assert_eq!(s.status().await.unwrap().1, Some(turn));
        release.add_permits(1);
    });
    stopped.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    let page = s.page(Seq(0), 64).await.unwrap();
    assert_eq!(
        page.iter()
            .filter(|r| matches!(r.entry, Entry::ChildToolIntent { .. }))
            .count(),
        1
    );
    assert_eq!(
        page.iter()
            .filter(|r| matches!(
                r.entry,
                Entry::ChildToolObserved {
                    status: ToolStatus::Unknown,
                    ..
                }
            ))
            .count(),
        1
    );
    s.close().await.unwrap();
}

#[path = "code_mode/limits.rs"]
mod limits;
