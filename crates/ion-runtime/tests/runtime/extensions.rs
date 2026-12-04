use std::{path::PathBuf, sync::Arc, time::Duration};

use ion_core::{Event, Journal, MachineError, SqliteJournal, TurnMachine};
use ion_runtime::{
    Approval, ChildSession, Entry, Hook, HookDecision, HookFuture, HookPipeline, HttpProvider,
    PreToolCall, RecoveryProof, ReplayPolicy, Runtime, RuntimeError, ScriptedProvider, Seq, Tool,
    ToolCatalog, ToolContext, ToolError, ToolOutput, ToolSpec, ToolStatus, TurnOutcome, WallMs,
    fn_tool,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Semaphore;

use super::{call, calls, input, model, say};

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

fn unit(name: &str) -> Arc<dyn Tool> {
    Arc::new(fn_tool(spec(name), |_: Value, _| async {
        Ok(ToolOutput::default())
    }))
}

async fn started(signal: &Semaphore) {
    tokio::time::timeout(Duration::from_secs(5), signal.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
}

#[tokio::test]
async fn stage_tools_keeps_the_current_batch_frozen_and_commits_next_authority() {
    let discovered = ToolCatalog::new([unit("discovered")]).unwrap();
    let discover: Arc<dyn Tool> = Arc::new(fn_tool(
        spec("discover"),
        move |_: Value, ctx: ToolContext| {
            let tools = discovered.clone();
            async move {
                ctx.catalog().unwrap().stage(tools);
                assert!(ctx.invoke_tool("discovered", json!({})).await.is_err());
                Ok(ToolOutput::default())
            }
        },
    ));
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("1", "discover", json!({})),
            call("2", "old", json!({})),
        ]),
        calls(vec![call("3", "discovered", json!({}))]),
        say("done"),
        say("again"),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    session.stage_tools(ToolCatalog::new([discover, unit("old")]).unwrap());
    assert_eq!(session.prompt("enable").await.unwrap().text, "done");

    let records = session.page(Seq(0), 64).await.unwrap();
    let first = records
        .iter()
        .find_map(|r| match &r.entry {
            Entry::TurnResumed { authority, .. } => Some(authority.hash()),
            _ => None,
        })
        .unwrap();
    let (rev, next) = records
        .iter()
        .find_map(|r| match &r.entry {
            Entry::AuthorityUpdated { authority, .. } => Some((r.seq, authority.hash())),
            _ => None,
        })
        .unwrap();
    assert_ne!(first, next);
    assert!(records.iter().any(|r| r.seq < rev
        && matches!(&r.entry,
        Entry::ToolResult { tool, status: ToolStatus::Ok, .. } if tool == "old")));
    let req = script.requests();
    assert_eq!(
        req[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["discover", "old"]
    );
    assert_eq!(req[1].tools[0].name, "discovered");
    session.stage_tools(ToolCatalog::default());
    assert_eq!(session.prompt("reset").await.unwrap().text, "again");
    assert!(script.requests()[3].tools.is_empty());
    session.close().await.unwrap();
}

struct Normalize;

impl Hook for Normalize {
    fn normalize_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, Option<Value>> {
        Box::pin(async move {
            Ok((call.tool == "inner" && call.args["n"] == 1).then(|| json!({"n":7})))
        })
    }
}

struct Authorize;

impl Hook for Authorize {
    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(async move {
            Ok(match call.tool.as_str() {
                "inner" if call.args["n"] == 7 => HookDecision::RequireApproval {
                    reason: "confirm inner".into(),
                },
                "inner" => HookDecision::Deny("wrong arguments".into()),
                _ => HookDecision::Allow,
            })
        })
    }
}

struct Approve;

impl Approval for Approve {
    fn approve<'a>(&'a self, call: &'a PreToolCall, why: &'a str) -> HookFuture<'a, bool> {
        Box::pin(async move { Ok(call.args == json!({"n":7}) && why == "confirm inner") })
    }
}

#[tokio::test]
async fn nested_call_uses_frozen_schema_final_authorization_and_committed_custody() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("session.db");
    let inner: Arc<dyn Tool> = Arc::new(fn_tool(
        ToolSpec { schema: json!({"type":"object", "properties":{"n":{"type":"integer"}}, "required":["n"]}), ..spec("inner") },
        {
            let db = db.clone();
            move |args: Value, _| {
                let db = db.clone();
                async move {
                    assert_eq!(args, json!({"n":7}));
                    let h = ion_core::SqliteHistory::open(db).unwrap();
                    assert!(h.page(Seq(0), 64).unwrap().iter().any(|r| matches!(&r.entry,
                        Entry::ChildToolIntent { tool, args, .. } if tool == "inner" && *args == json!({"n":7}))));
                    Ok(ToolOutput { model_view: "verified".into(), raw: Some(b"raw".to_vec()), ..ToolOutput::default() })
                }
            }
        },
    ).with_replay(ReplayPolicy::Idempotent));
    let outer: Arc<dyn Tool> = Arc::new(fn_tool(
        spec("outer"),
        |_: Value, ctx: ToolContext| async move {
            assert!(ctx.invoke_tool("inner", json!({"n":"bad"})).await.is_err());
            assert!(ctx.invoke_tool("inner", json!({"n":2})).await.is_err());
            ctx.invoke_tool("inner", json!({"n":1})).await
        },
    ));
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("1", "outer", json!({}))]), say("done")]),
        model(),
    )
    .tools(vec![outer, inner])
    .hooks(HookPipeline::new(vec![
        Arc::new(Authorize),
        Arc::new(Normalize),
    ]))
    .approval(Approve)
    .build()
    .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    s.prompt("run").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    let intents: Vec<_> = page
        .iter()
        .filter(|r| matches!(&r.entry, Entry::ChildToolIntent { .. }))
        .collect();
    let [intent] = intents.as_slice() else {
        panic!("expected one child intent")
    };
    let Entry::ChildToolIntent { parent, replay, .. } = intent.entry else {
        unreachable!()
    };
    assert_eq!(replay, ReplayPolicy::Idempotent);
    assert!(page.iter().any(|r| matches!(&r.entry,
        Entry::ChildToolObserved { occ, artifact: Some(_), status: ToolStatus::Ok, .. } if occ.seq == intent.seq)));
    assert!(page.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { occ, model_view, .. } if *occ == parent && model_view == "verified")));
    s.close().await.unwrap();
}

#[tokio::test]
async fn denied_approval_stops_at_step_limit_without_intent() {
    let script = Arc::new(ScriptedProvider::new(
        (0..3).map(|_| calls(vec![call("same", "inner", json!({"n":1}))])),
    ));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![unit("inner")])
        .hooks(HookPipeline::new(vec![
            Arc::new(Authorize),
            Arc::new(Normalize),
        ]))
        .max_steps(2)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let out = s.prompt("run").await.unwrap();
    assert!(
        matches!(out.outcome, TurnOutcome::Failed(err) if err.contains("turn step limit reached"))
    );
    assert_eq!(script.requests().len(), 2);
    assert!(
        !s.page(Seq(0), 64)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(r.entry, Entry::ToolIntent { .. }))
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn dropped_blocking_wait_keeps_custody_until_the_effect_exits() {
    let begin = Arc::new(Semaphore::new(0));
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
    let tool: Arc<dyn Tool> = Arc::new(fn_tool(spec("block"), {
        let signal = begin.clone();
        move |_: Value, ctx: ToolContext| {
            let signal = signal.clone();
            let wait = wait.lock().unwrap().take().unwrap();
            async move {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                    out = ctx.spawn_blocking(move || {
                        signal.add_permits(1);
                        wait.recv().unwrap();
                        Ok(ToolOutput::default())
                    }) => out,
                }
            }
        }
    }));
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("1", "block", json!({}))])]),
        model(),
    )
    .tools(vec![tool])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.submit(input("run")).await.unwrap().turn();
    started(&begin).await;
    let mut stop = Box::pin(s.interrupt());
    assert!(futures_util::poll!(&mut stop).is_pending());
    loop {
        let records = s.page(Seq(0), 32).await.unwrap();
        if records
            .iter()
            .any(|r| matches!(r.entry, Entry::TurnStopRequested { .. }))
        {
            break;
        }
    }
    let mut settled = Box::pin(s.wait(turn));
    assert!(futures_util::poll!(&mut stop).is_pending());
    assert!(futures_util::poll!(&mut settled).is_pending());
    assert_eq!(s.status().await.unwrap().1, Some(turn));
    release.send(()).unwrap();
    stop.await.unwrap();
    assert_eq!(settled.await.unwrap().outcome, TurnOutcome::Stopped);
    s.close().await.unwrap();
}

#[tokio::test]
async fn child_inherits_profile_and_joins_on_parent_cancellation() {
    let dir = tempdir().unwrap();
    let cwd = dir.path().join("child");
    std::fs::create_dir(&cwd).unwrap();
    let enter = Arc::new(Semaphore::new(0));
    let cancel = Arc::new(Semaphore::new(0));
    let exit = Arc::new(Semaphore::new(0));
    let child: Arc<dyn Tool> = Arc::new(fn_tool(spec("block"), {
        let (enter, cancel, exit) = (enter.clone(), cancel.clone(), exit.clone());
        let cwd = cwd.canonicalize().unwrap();
        move |_: Value, ctx: ToolContext| {
            assert_eq!(ctx.cwd, cwd);
            let (enter, cancel, exit) = (enter.clone(), cancel.clone(), exit.clone());
            async move {
                enter.add_permits(1);
                ctx.cancel.cancelled().await;
                cancel.add_permits(1);
                started(&exit).await;
                Err(ToolError::Cancelled)
            }
        }
    }));
    let parent: Arc<dyn Tool> = Arc::new(fn_tool(
        spec("parent"),
        |_: Value, ctx: ToolContext| async move {
            for spec in [
                ChildSession {
                    tools: Some(vec!["missing".into()]),
                    ..ChildSession::new("child")
                },
                ChildSession {
                    memory: true,
                    resume: Some("00000000-0000-0000-0000-000000000000".into()),
                    ..ChildSession::new("child")
                },
                ChildSession {
                    cwd: Some(PathBuf::from("parent.db")),
                    ..ChildSession::new("child")
                },
            ] {
                assert!(matches!(
                    ctx.spawn_child(spec).await,
                    Err(RuntimeError::InvalidConfig(_))
                ));
            }
            let child = ctx.spawn_child(ChildSession {
                cwd: Some(PathBuf::from("child")),
                ..ChildSession::new("child")
            });
            tokio::select! {
                _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                out = child => out.map(|_| ToolOutput::default()).map_err(|e| ToolError::Failed(e.to_string())),
            }
        },
    ));
    let rt = Runtime::builder(
        ScriptedProvider::new([
            calls(vec![call("1", "parent", json!({}))]),
            calls(vec![call("2", "block", json!({}))]),
        ]),
        model(),
    )
    .cwd(dir.path())
    .tools(vec![parent, child])
    .build()
    .unwrap();
    let s = rt
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();
    let turn = s.submit(input("parent")).await.unwrap().turn();
    started(&enter).await;
    let mut stop = Box::pin(s.interrupt());
    assert!(futures_util::poll!(&mut stop).is_pending());
    started(&cancel).await;
    assert!(futures_util::poll!(&mut stop).is_pending());
    let child = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "db")
                && path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("child-")
        })
        .unwrap();
    assert!(SqliteJournal::open_existing(&child).is_err());
    exit.add_permits(1);
    stop.await.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    assert!(
        SqliteJournal::open_existing(&child)
            .unwrap()
            .head()
            .unwrap()
            .active
            .is_none()
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn changing_cwd_or_http_route_refuses_pending_recovery() {
    let dir = tempdir().unwrap();
    let other = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let build = |cwd: &std::path::Path, port| {
        let provider = HttpProvider::new(ion_runtime::Endpoint {
            wire: ion_runtime::WireFormat::Responses,
            base_url: format!("http://127.0.0.1:{port}").parse().unwrap(),
            api_key: Some("secret".into()),
            headers: vec![],
            chat_token_field: None,
        })
        .unwrap();
        Runtime::builder(provider, model())
            .cwd(cwd)
            .tools(vec![unit("effect")])
            .build()
            .unwrap()
    };
    let rt = build(dir.path(), 10000);
    let mut db = SqliteJournal::open_new(&path, ion_runtime::SessionId("test".into())).unwrap();
    for ev in [
        Event::Submit {
            key: None,
            input: input("start"),
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
        Event::ModelDone {
            turn: ion_runtime::TurnId(1),
            attempt: ion_core::AttemptId(1),
            resp: calls(vec![call("1", "effect", json!({}))]),
            rejected: vec![],
            wall_ms: WallMs(2),
        },
    ] {
        let p = TurnMachine::step(&db.head().unwrap(), None, ev)
            .unwrap()
            .plan
            .unwrap();
        db.commit(p).unwrap();
    }
    let rev = db.head().unwrap().rev;
    drop(db);
    for rt in [build(other.path(), 10000), build(dir.path(), 10001)] {
        let s = rt.open_existing(&path).await.unwrap();
        let proof = RecoveryProof::CustodyLost {
            session_id: s.id().clone(),
            turn: ion_runtime::TurnId(1),
            generation: 1,
        };
        assert!(matches!(
            s.resume(proof).await,
            Err(RuntimeError::Machine(MachineError::AuthorityMismatch))
        ));
        assert_eq!(s.status().await.unwrap().0, rev);
        s.close().await.unwrap();
    }
}
