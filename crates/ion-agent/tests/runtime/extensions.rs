use std::{sync::Arc, time::Duration};

use ion_agent::{
    Approval, Entry, ExecutionId, Hook, HookDecision, HookFuture, HookPipeline, HttpProvider,
    PreToolCall, ReplayPolicy, Runtime, RuntimeError, ScriptedProvider, Seq, Tool, ToolCatalog,
    ToolContext, ToolError, ToolOutput, ToolSpec, ToolStatus, TurnOutcome, WallMs, fn_tool,
};
use ion_session::{Event, Journal, MachineError, SqliteJournal, TurnMachine};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Semaphore;

use super::{call, calls, input, model, say};

pub(super) fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

pub(super) fn unit(name: &str) -> Arc<dyn Tool> {
    Arc::new(fn_tool(spec(name), |_: Value, _| async {
        Ok(ToolOutput::default())
    }))
}

pub(super) async fn started(signal: &Semaphore) {
    tokio::time::timeout(Duration::from_secs(5), signal.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
}

#[tokio::test]
async fn enabling_a_group_cannot_relax_an_active_tools_replay_policy() {
    let write = |replay| -> Arc<dyn Tool> {
        Arc::new(
            fn_tool(spec("write"), |_: Value, _| async {
                Ok(ToolOutput::default())
            })
            .with_execution_identity("write-v1")
            .with_replay(replay),
        )
    };
    let rt = Runtime::builder(ScriptedProvider::new([]), model())
        .tools(vec![write(ReplayPolicy::Unsafe)])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let result = s
        .set_tools_enabled(vec![unit("first"), write(ReplayPolicy::Idempotent)], true)
        .await;
    assert!(
        matches!(result, Err(RuntimeError::InvalidConfig(msg)) if msg.contains("conflicting tool write"))
    );
    assert_eq!(
        s.catalog()
            .active()
            .specs()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>(),
        ["write"]
    );
    s.set_tool_enabled(write(ReplayPolicy::Unsafe), true)
        .await
        .unwrap();
    s.close().await.unwrap();
}

#[tokio::test]
async fn rejected_tool_group_never_installs_a_prefix() {
    let rt = Runtime::builder(ScriptedProvider::new([]), model())
        .tools(vec![unit("existing")])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert!(
        s.set_tools_enabled(vec![unit("first"), unit("first")], true)
            .await
            .is_err()
    );
    let mut conflict = spec("existing");
    conflict.description = "different".into();
    let other = Arc::new(fn_tool(conflict, |_: Value, _| async {
        Ok(ToolOutput::default())
    }));
    assert!(
        s.set_tools_enabled(vec![unit("first"), other], true)
            .await
            .is_err()
    );
    assert_eq!(
        s.catalog()
            .active()
            .specs()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>(),
        ["existing"]
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn rejected_commands_leave_tools_staged_until_admission() {
    let script = Arc::new(ScriptedProvider::new([say("ok")]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![unit("old")])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.stage_tools(ToolCatalog::new([unit("new")]).unwrap());
    let active = || {
        s.catalog()
            .active()
            .specs()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };
    let mut invalid = input("bad role");
    invalid.role = ion_ai::Role::Assistant;
    assert!(s.submit(invalid).await.is_err());
    assert_eq!(active(), ["old"]);
    assert!(
        s.run_tool(ion_session::OperatorCall {
            tool: "old".into(),
            args: json!({}),
            include_in_context: false,
        })
        .await
        .is_err()
    );
    assert_eq!(active(), ["old"]);
    let mut conflict = spec("new");
    conflict.description = "different".into();
    let tool = fn_tool(conflict, |_: Value, _| async { Ok(ToolOutput::default()) });
    assert!(s.set_tool_enabled(Arc::new(tool), true).await.is_err());
    assert_eq!(active(), ["old"]);
    assert_eq!(s.status().await.unwrap(), (Seq(0), None));
    s.prompt("valid").await.unwrap();
    assert_eq!(active(), ["new"]);
    assert_eq!(script.requests()[0].tools[0].name, "new");
    s.close().await.unwrap();
}

#[tokio::test]
async fn model_switch_publishes_the_same_tools_the_next_request_uses() {
    use ion_agent::ToolUpdate;

    let script = Arc::new(ScriptedProvider::new([say("ok"), say("ok")]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![unit("old")])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let catalog = |name| ToolCatalog::new([unit(name)]).unwrap();
    for (name, update, expected) in [
        (
            "overlay",
            ToolUpdate::Patch {
                remove: vec![],
                install: catalog("added"),
            },
            vec!["added", "staged"],
        ),
        (
            "replace",
            ToolUpdate::Replace(catalog("only"), None),
            vec!["only"],
        ),
    ] {
        s.stage_tools(catalog("staged"));
        let mut selected = model();
        selected.model.0 = name.into();
        s.set_model(script.clone(), selected.clone(), None, None, Some(update))
            .await
            .unwrap();
        let active = s.catalog().active().specs().cloned().collect::<Vec<_>>();
        assert_eq!(
            active.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            expected
        );
        s.prompt("check").await.unwrap();
        let requests = script.requests();
        let req = requests.last().unwrap();
        assert_eq!(req.model, selected);
        assert_eq!(req.tools, active);
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn stage_tools_keeps_the_current_batch_frozen_and_commits_next_authority() {
    let discovered = ToolCatalog::new([unit("discovered")]).unwrap();
    let discover: Arc<dyn Tool> = Arc::new(fn_tool(
        spec("discover"),
        move |_: Value, ctx: ToolContext| {
            let tools = discovered.clone();
            async move {
                ctx.catalog().unwrap().stage(tools)?;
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
    let markers: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ModelContext { change: None, .. } => Some(r.seq),
            _ => None,
        })
        .collect();
    assert!(matches!(markers.as_slice(), [first, next] if *first < rev && rev < *next));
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

#[tokio::test]
async fn context_changes_survive_reopen_and_fork_at_the_original_boundary() {
    use ion_ai::{ContextChange, Effort};
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let stream = |text, effort| {
        let path = path.clone();
        let events = futures_util::stream::once(async move {
            let head = ion_session::SqliteHistory::open(path)
                .unwrap()
                .head()
                .unwrap();
            assert!(head.active.is_some());
            assert_eq!(head.model_context.unwrap().effort, effort);
            Ok(ion_ai::StreamEvent::Done(say(text)))
        });
        Ok(Box::pin(events) as ion_agent::EventStream)
    };
    let provider = Arc::new(ScriptedProvider::from_streams([
        stream("one", None),
        stream("two", Some(Effort::High)),
        stream("three", Some(Effort::High)),
    ]));
    let rt = Runtime::builder(provider.clone(), model())
        .system(vec!["private instructions".into()])
        .tools(vec![unit("old")])
        .build()
        .unwrap();
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("first").await.unwrap();
    let history = s.history().unwrap();
    let start = history.head().unwrap();
    let cut = history.fork_cut(start.rev).unwrap();
    s.set_effort(Some(Effort::Low)).await.unwrap();
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.stage_tools(ToolCatalog::new([unit("new")]).unwrap());
    assert_eq!(history.rev().unwrap(), start.rev);
    s.prompt("second").await.unwrap();
    let changed = history.head().unwrap();
    let ctx = changed.model_context.as_ref().unwrap();
    assert_eq!(ctx.tools, provider.requests()[1].tools);
    assert_eq!(ctx.effort, Some(Effort::High));
    assert_eq!(ctx.system, ["private instructions"]);
    s.close().await.unwrap();

    let fork = SqliteJournal::fork_journal(
        &path,
        &dir.path().join("fork.db"),
        ion_session::SessionId("fork".into()),
        &cut,
    )
    .unwrap();
    assert_eq!(fork.model_context, start.model_context);
    assert_eq!(
        fork.model_context.unwrap().tools,
        provider.requests()[0].tools
    );
    let s = rt.open_existing(&path).await.unwrap();
    s.stage_tools(ToolCatalog::new([unit("new")]).unwrap());
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.prompt("same settings").await.unwrap();
    s.close().await.unwrap();
    let db = SqliteJournal::open_existing(&path).unwrap();
    let mut records = db.all_records().unwrap();
    assert_eq!(history.head().unwrap(), db.head().unwrap());
    let changes: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ModelContext {
                change: Some(change),
                ..
            } => Some(change.as_ref()),
            _ => None,
        })
        .collect();
    assert!(matches!(changes.as_slice(), [ContextChange::Checkpoint(_),
        ContextChange::Update { removed, declared, effort: Some(Effort::High), .. }]
        if removed == &["old"] && declared == &[spec("new")]));
    let rec = records
        .iter_mut()
        .find(|r| matches!(r.entry, Entry::ModelContext { .. }))
        .unwrap();
    let Entry::ModelContext {
        change: Some(change),
        ..
    } = &mut rec.entry
    else {
        unreachable!()
    };
    let ContextChange::Checkpoint(initial) = change.as_mut() else {
        unreachable!()
    };
    initial.tools[0].schema = json!({"type":"string"});
    assert!(ion_session::fold_head(start.session, &records).is_err());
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
    fn approve<'a>(&'a self, request: ion_agent::ApprovalRequest<'a>) -> HookFuture<'a, bool> {
        let (call, why) = (request.call, request.reason);
        Box::pin(async move { Ok(call.args == json!({"n":7}) && why == "confirm inner") })
    }
}

#[tokio::test]
async fn catalog_writes_end_with_each_tool_call() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let inner = {
        let tx = tx.clone();
        fn_tool(spec("inner"), move |_: Value, ctx: ToolContext| {
            tx.send(ctx).unwrap();
            async { Ok(ToolOutput::default()) }
        })
    };
    let go = Arc::new(tokio::sync::Notify::new());
    let resume = go.clone();
    let outer = fn_tool(spec("outer"), move |_: Value, ctx: ToolContext| {
        let tx = tx.clone();
        let resume = resume.clone();
        async move {
            ctx.invoke_tool("inner", json!({})).await?;
            tx.send(ctx).unwrap();
            resume.notified().await;
            Ok(ToolOutput::default())
        }
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([
            calls(vec![call("1", "outer", json!({}))]),
            say("done"),
            say("next"),
        ]),
        model(),
    )
    .tools(vec![Arc::new(outer), Arc::new(inner)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.submit(input("run")).await.unwrap().turn();
    let (inner_ctx, outer_ctx) = tokio::time::timeout(Duration::from_secs(5), async {
        (rx.recv().await.unwrap(), rx.recv().await.unwrap())
    })
    .await
    .unwrap();
    let inner = inner_ctx.catalog().unwrap();
    let outer = outer_ctx.catalog().unwrap();
    assert!(matches!(
        inner.extend(vec![unit("late")]),
        Err(RuntimeError::Tool(ToolError::Cancelled))
    ));
    outer.extend(vec![unit("during")]).unwrap();
    // Discovery can skip a staged registration, but neither call path
    // gains authority until the next attempt.
    assert!(outer.registered_names("").unwrap().contains("during"));
    let surface = outer_ctx.active_tools().unwrap();
    assert!(!surface.has("during"));
    assert!(surface.nested_spec("outer", "during").is_none());
    assert!(surface.nested("outer").eq([&spec("inner")]));
    assert!(outer.active().spec("during").is_none());
    go.notify_one();
    s.wait_task(turn).await.unwrap();
    assert!(matches!(
        outer.extend(vec![unit("late")]),
        Err(RuntimeError::Tool(ToolError::Cancelled))
    ));
    assert!(matches!(
        outer.stage(ToolCatalog::default()),
        Err(ToolError::Cancelled)
    ));
    assert!(matches!(
        outer.reconcile("", |_| panic!("late lookup")),
        Err(RuntimeError::Tool(ToolError::Cancelled))
    ));
    assert!(matches!(
        outer.registered_names(""),
        Err(ToolError::Cancelled)
    ));
    assert!(outer.active().spec("during").is_none());
    assert!(s.catalog().active().spec("during").is_some());
    s.catalog().extend(vec![unit("owner")]).unwrap();
    s.prompt("next").await.unwrap();
    let names = s
        .catalog()
        .active()
        .specs()
        .map(|t| t.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(names, ["during", "inner", "outer", "owner"]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn nested_cleanup_failure_blocks_dependent_work_even_if_the_waiter_leaves() {
    for mode in ["ignore", "detach", "propagate", "siblings"] {
        let entered = Arc::new(Semaphore::new(0));
        let signal = entered.clone();
        let inner = fn_tool(spec("inner"), move |_: Value, ctx: ToolContext| {
            let signal = signal.clone();
            async move {
                signal.add_permits(1);
                if mode == "detach" {
                    ctx.cancel.cancelled().await;
                }
                Err(ToolError::Cleanup("join failed".into()))
            }
        });
        // A fast cleanup failure can release the task before submit's
        // caller runs again. Queue the dependent input in that task's generation.
        let gate = Arc::new(tokio::sync::Notify::new());
        let release = gate.clone();
        let outer = fn_tool(spec("outer"), move |_: Value, ctx: ToolContext| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                release.notified().await;
                let call = ctx.invoke_tool("inner", json!({}));
                match mode {
                    "detach" => tokio::select! {
                        _ = started(&entered) => {},
                        _ = call => panic!("inner must wait for cancellation"),
                    },
                    "ignore" => {
                        let _ = call.await;
                    }
                    "siblings" => {
                        let _ = tokio::join!(call, ctx.invoke_tool("inner", json!({})));
                    }
                    _ => return call.await,
                }
                Ok(ToolOutput::default())
            }
        });
        let provider = Arc::new(ScriptedProvider::new([
            calls(vec![call("1", "outer", json!({}))]),
            say("done"),
            say("fresh reply"),
        ]));
        let rt = Runtime::builder(provider.clone(), model())
            .tools(vec![Arc::new(outer), Arc::new(inner)])
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        let run = s.submit(input("run")).await.unwrap();
        let mut next = Box::pin(s.follow_up(input("dependent")));
        assert!(futures_util::poll!(&mut next).is_pending());
        gate.notify_one();
        let result = run.wait().await;
        assert!(
            matches!(&result, Err(RuntimeError::Tool(ToolError::Cleanup(_)))),
            "{mode}: {result:?}"
        );
        assert!(
            matches!(next.await, Err(RuntimeError::AdmissionCancelled)),
            "{mode}"
        );
        assert_eq!(provider.requests().len(), 2);
        let fresh = s.follow_up(input("fresh")).await.unwrap();
        assert_eq!(fresh.wait().await.unwrap().text, "fresh reply");
        assert_eq!(
            s.close().await.unwrap().cleanup_errors,
            vec!["join failed"; if mode == "siblings" { 2 } else { 1 }],
            "{mode}"
        );
    }
}

#[tokio::test]
async fn nested_calls_share_one_limit_across_the_entire_root_call() {
    let root = fn_tool(spec("root"), |_: Value, ctx: ToolContext| async move {
        ctx.invoke_tool("helper", json!({})).await
    });
    let helper = fn_tool(spec("helper"), |_: Value, ctx: ToolContext| async move {
        for _ in 1..ion_session::transcript::MAX_CHILDREN {
            ctx.invoke_tool("leaf", json!({})).await?;
        }
        ctx.invoke_tool("leaf", json!({})).await
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("1", "root", json!({}))]), say("done")]),
        model(),
    )
    .tools(vec![Arc::new(root), Arc::new(helper), unit("leaf")])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    let records = s.page(Seq(0), 512).await.unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::ChildToolIntent { .. }))
            .count(),
        ion_session::transcript::MAX_CHILDREN
    );
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { status: ToolStatus::Error, model_view, .. } if model_view.contains("nested tool call limit"))));
    s.close().await.unwrap();
}

#[tokio::test]
async fn nested_intent_uses_the_registered_replay_policy() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Inner(AtomicBool);
    impl Tool for Inner {
        fn spec(&self) -> ToolSpec {
            spec("inner")
        }
        fn replay(&self) -> ReplayPolicy {
            if self.0.swap(true, Ordering::Relaxed) {
                ReplayPolicy::Idempotent
            } else {
                ReplayPolicy::Unsafe
            }
        }
        fn execute(&self, _: Value, _: ToolContext) -> ion_agent::ToolFuture<'_> {
            Box::pin(async { Ok(ToolOutput::default()) })
        }
    }
    let outer = fn_tool(spec("outer"), |_: Value, ctx: ToolContext| async move {
        ctx.invoke_tool("inner", json!({})).await
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("1", "outer", json!({}))]), say("done")]),
        model(),
    )
    .tools(vec![
        Arc::new(outer),
        Arc::new(Inner(AtomicBool::new(false))),
    ])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("run").await.unwrap();
    assert!(s.page(Seq(0), 64).await.unwrap().iter().any(|r| matches!(
        r.entry,
        Entry::ChildToolIntent {
            replay: ReplayPolicy::Unsafe,
            ..
        }
    )));
    s.close().await.unwrap();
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
                    let h = ion_session::SqliteHistory::open(db).unwrap();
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
async fn repeated_approval_denials_return_errors_without_intent() {
    let denied = || calls(vec![call("same", "inner", json!({"n":1}))]);
    let script = ScriptedProvider::new([denied(), denied(), say("blocked")]);
    let rt = Runtime::builder(script, model())
        .tools(vec![unit("inner")])
        .hooks(HookPipeline::new(vec![
            Arc::new(Authorize),
            Arc::new(Normalize),
        ]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let out = s.prompt("run").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    assert_eq!(out.text, "blocked");
    let rows = s.page(Seq(0), 64).await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| matches!(
                r.entry,
                Entry::ToolResult {
                    status: ToolStatus::Error,
                    ..
                }
            ))
            .count(),
        2
    );
    assert!(
        !rows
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
                        Err(ToolError::Cleanup("blocking cleanup failed".into()))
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
    assert_eq!(
        stop.await.unwrap().cleanup_errors,
        ["blocking cleanup failed"]
    );
    assert_eq!(settled.await.unwrap().outcome, TurnOutcome::Stopped);
    assert_eq!(
        s.close().await.unwrap().cleanup_errors,
        ["blocking cleanup failed"]
    );
}

#[tokio::test]
async fn changing_cwd_http_route_or_tool_implementation_refuses_pending_recovery() {
    use ion_agent::ToolUpdate;
    let dir = tempdir().unwrap();
    let other = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let build = |cwd: &std::path::Path, port, identity: &str| {
        let provider = HttpProvider::new(ion_agent::Endpoint {
            wire: ion_agent::WireFormat::Responses,
            base_url: format!("http://127.0.0.1:{port}").parse().unwrap(),
            api_key: Some("secret".into()),
            headers: vec![],
            chat_token_field: None,
            chat_reasoning: None,
        })
        .unwrap();
        Runtime::builder(provider, model())
            .cwd(cwd)
            .tools(vec![Arc::new(
                fn_tool(spec("effect"), |_: Value, _| async {
                    Ok(ToolOutput::default())
                })
                .with_execution_identity(identity),
            )])
            .build()
            .unwrap()
    };
    let rt = build(dir.path(), 10000, "original");
    let mut db = SqliteJournal::open_new(&path, ion_agent::SessionId("test".into())).unwrap();
    for ev in [
        Event::Submit {
            key: None,
            input: input("start"),
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
        Event::ModelDone {
            turn: ion_agent::TurnId(1),
            attempt: ion_session::AttemptId(1),
            resp: calls(vec![call("1", "effect", json!({}))]),
            rejected: vec![],
            wall_ms: WallMs(2),
        },
    ] {
        let p = TurnMachine::step(&db.head().unwrap(), None, ev)
            .unwrap()
            .into_plan()
            .unwrap();
        db.commit(p).unwrap();
    }
    let rev = db.head().unwrap().rev;
    drop(db);
    // Credential repair may change membership on a passive turn. It cannot
    // authorize the original intent under that altered catalog.
    let session = rt.open_existing(&path).await.unwrap();
    session
        .refresh_providers_with_tools(
            None,
            None,
            Some(ToolUpdate::Patch {
                remove: vec!["effect".into()],
                install: ToolCatalog::default(),
            }),
        )
        .await
        .unwrap();
    assert!(session.catalog().active().spec("effect").is_none());
    let proof = ExecutionId {
        session_id: session.id().clone(),
        turn: ion_agent::TurnId(1),
        generation: 1,
    };
    assert!(matches!(
        session.resume(proof, Default::default()).await,
        Err(RuntimeError::Machine(MachineError::AuthorityMismatch))
    ));
    assert_eq!(session.status().await.unwrap().0, rev);
    session.close().await.unwrap();
    for rt in [
        build(other.path(), 10000, "original"),
        build(dir.path(), 10001, "original"),
        build(dir.path(), 10000, "changed"),
    ] {
        let s = rt.open_existing(&path).await.unwrap();
        let proof = ExecutionId {
            session_id: s.id().clone(),
            turn: ion_agent::TurnId(1),
            generation: 1,
        };
        assert!(matches!(
            s.resume(proof, Default::default()).await,
            Err(RuntimeError::Machine(MachineError::AuthorityMismatch))
        ));
        assert_eq!(s.status().await.unwrap().0, rev);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn passive_turn_restores_the_deferred_catalog_before_recovery() {
    use futures_util::stream;
    use ion_agent::{EventStream, StreamEvent};

    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let name = "mcp__example__inspect";
    let deferred = unit(name);
    let discover: Arc<dyn Tool> = Arc::new(fn_tool(spec("discover"), {
        let deferred = deferred.clone();
        move |_: Value, ctx: ToolContext| {
            let deferred = deferred.clone();
            async move {
                ctx.catalog().unwrap().extend(vec![deferred]).unwrap();
                Ok(ToolOutput::default())
            }
        }
    }));
    let first = Box::pin(stream::iter([Ok(StreamEvent::Done(calls(vec![call(
        "a",
        "discover",
        json!({}),
    )])))])) as EventStream;
    let lost = Box::pin(stream::poll_fn(|_| {
        panic!("simulated model worker loss after tool activation")
    })) as EventStream;
    let rt = Runtime::builder(
        ScriptedProvider::from_streams([Ok(first), Ok(lost)]),
        model(),
    )
    .tools(vec![discover.clone()])
    .build()
    .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    assert!(s.passive_authority().await.unwrap().is_none());
    let turn = s.submit(input("activate tool")).await.unwrap().turn();
    assert!(matches!(s.close().await, Err(RuntimeError::Io(_))));

    let script = Arc::new(ScriptedProvider::new([
        calls(vec![call("b", name, json!({}))]),
        say("recovered"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![discover.clone()])
        .build()
        .unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    let status = s.status_detail().await.unwrap();
    assert!(status.passive());
    let authority = s.passive_authority().await.unwrap().unwrap();
    assert!(authority.tools().iter().any(|tool| tool.name == name));
    let proof = || status.recovery().unwrap();
    s.stage_tools(ToolCatalog::new([unit("unrelated")]).unwrap());
    assert!(matches!(
        s.resume(proof(), Default::default()).await,
        Err(RuntimeError::Machine(MachineError::AuthorityMismatch))
    ));
    assert!(s.catalog().active().spec("discover").is_some());
    s.stage_tools(ToolCatalog::new([discover, deferred]).unwrap());
    let stale = ExecutionId {
        session_id: s.id().clone(),
        turn,
        generation: status.generation().unwrap() - 1,
    };
    assert!(matches!(
        s.resume(stale, Default::default()).await,
        Err(RuntimeError::Machine(MachineError::StaleGeneration))
    ));
    assert!(s.catalog().active().spec(name).is_none());
    assert_eq!(
        s.resume(proof(), Default::default())
            .await
            .unwrap()
            .map(|run| run.turn()),
        Some(turn)
    );
    assert_eq!(s.wait(turn).await.unwrap().text, "recovered");
    assert!(s.passive_authority().await.unwrap().is_none());
    assert!(
        script.requests()[0]
            .tools
            .iter()
            .any(|tool| tool.name == name)
    );
    s.close().await.unwrap();
}
