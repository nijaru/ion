#![cfg(feature = "code-mode")]
#![allow(clippy::unwrap_used)]

use std::{path::PathBuf, sync::Arc, time::Duration};

use ion_coding::code_mode::{
    CodeError, CodeExecTool, CodeLimits, CodeOutcome, CodeRuntime, CodeStep, MontyRuntime,
};
use ion_core::{ReplayPolicy, SqliteHistory};
use ion_runtime::{
    CancellationToken, ContentPart, Entry, Hook, HookDecision, HookFuture, HookPipeline, Message,
    ModelId, ModelRef, PreToolCall, ProviderId, Response, Role, Runtime, ScriptedProvider, Seq,
    StopReason, Tool, ToolContext, ToolError, ToolOutput, ToolSpec, ToolStatus, TurnOutcome,
    fn_tool,
};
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
                name: "code_exec".into(),
                args,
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

fn result(entries: &[ion_core::Record]) -> (ToolStatus, &str) {
    entries
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolResult {
                tool,
                status,
                model_view,
                ..
            } if tool == "code_exec" => Some((*status, model_view.as_str())),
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
available = [tool["name"] for tool in list_tools()]
matches = []
for path in INPUT["paths"]:
    result = call_tool(name="read", args={"path": path})
    assert result["ok"]
    matches.extend(line for line in result["output"].splitlines() if line.startswith("keep "))
print("filtered", len(matches))
{"matches": matches, "has_read": "read" in available, "has_self": "code_exec" in available}
"#;
    let rt = Runtime::builder(
        provider(json!({"code": script, "input": {"paths": ["one", "two"]}})),
        model(),
    )
    .cwd(dir.path())
    .tools(ion_coding::tools())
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
    assert!(view.starts_with("host_calls=3\n") && view.ends_with("stdout:\nfiltered 2\n"));
    let parent = page
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolIntent {
                occ, tool, replay, ..
            } if tool == "code_exec" => {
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
        .tools(vec![Arc::new(CodeExecTool::default()), probe])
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
        let Err(CodeError::Runtime(err)) = complete(&code, CodeLimits::default()).await else {
            panic!("expected OS access error for {code}");
        };
        assert!(
            err.contains("PermissionError") || err.contains("ModuleNotFoundError"),
            "{err}"
        );
    }
    assert!(!path.exists());
}

#[tokio::test]
async fn execution_limits_and_self_call() {
    let limits = CodeLimits {
        max_duration: Duration::from_millis(120),
        max_suspensions: 2,
        ..CodeLimits::default()
    };
    for (code, msg) in [
        ("while True:\n    pass", "time limit"),
        ("def f():\n    return f()\nf()", "recursion depth"),
        ("print('x' * 100000)", "printed bytes"),
        ("'x' * 150000", "serialized JSON bytes"),
        (
            "x = [0]\nfor i in range(40):\n    x = [x, x]\nx",
            "serialized JSON bytes",
        ),
    ] {
        let Err(CodeError::LimitExceeded(err)) = complete(code, limits).await else {
            panic!("expected limit error for {code}");
        };
        assert!(err.contains(msg), "{err}");
    }
    let out = CodeExecTool::new(limits)
        .execute(
            json!({"code": "for i in range(3):\n    list_tools()"}),
            ctx(1024),
        )
        .await
        .unwrap_err();
    assert!(out.to_string().contains("host suspensions"), "{out}");
    let out = CodeExecTool::new(limits)
        .execute(json!({"code": "call_tool('code_exec', {})"}), ctx(1024))
        .await
        .unwrap_err();
    assert!(
        out.to_string()
            .contains("RuntimeError: code_exec cannot call itself"),
        "{out}"
    );
    let err = complete(
        "12345",
        CodeLimits {
            max_code_bytes: 4,
            ..limits
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CodeError::LimitExceeded(_)));
}

#[tokio::test]
async fn host_wait_time_is_excluded_from_vm_budget() {
    let cx = ctx(1024);
    let limits = CodeLimits {
        max_duration: Duration::from_millis(100),
        ..CodeLimits::default()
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
    let out = CodeExecTool::default()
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
    assert!(raw.starts_with(&out.model_view));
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
                complete(code, CodeLimits::default()).await,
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
    .tools(vec![Arc::new(CodeExecTool::default()), slow])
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
