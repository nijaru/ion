use std::{sync::Arc, time::Duration};

use ion_agent::{
    ChildSession, Runtime, RuntimeError, ScriptedProvider, Tool, ToolContext, ToolFuture,
    ToolOutput, ToolSpec, fn_tool,
};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};

use super::{call, calls, model, say};

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

struct Record {
    name: &'static str,
    entered: mpsc::UnboundedSender<&'static str>,
    release: Arc<Semaphore>,
}

impl Tool for Record {
    fn spec(&self) -> ToolSpec {
        spec(self.name)
    }

    fn parallel_group(&self) -> Option<&'static str> {
        match self.name {
            "serial" => None,
            "broken_group" => panic!("cannot determine concurrency"),
            "scan" => Some("reads"),
            _ => Some("default"),
        }
    }

    fn execute(&self, _: Value, _: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            self.entered.send(self.name).unwrap();
            self.release.acquire().await.unwrap().forget();
            Ok(ToolOutput::default())
        })
    }
}

struct Boom;

impl Tool for Boom {
    fn spec(&self) -> ToolSpec {
        spec("boom")
    }

    fn parallel(&self) -> bool {
        true
    }

    fn execute(&self, _: Value, _: ToolContext) -> ToolFuture<'_> {
        Box::pin(async { panic!("boom") })
    }
}

#[tokio::test]
async fn task_commits_parallel_results_before_the_barrier_and_joins_on_stop() {
    use ion_agent::{
        Entry, Hook, HookFuture, HookPipeline, Notice, Seq, ToolStatus, TurnId, TurnOutcome,
    };

    struct Stop {
        right: Arc<Semaphore>,
        observed: Semaphore,
    }

    impl Hook for Stop {
        fn on_stop(&self, _: TurnId) -> HookFuture<'_> {
            Box::pin(async {
                self.right.add_permits(1);
                // The actor must still commit intermediate observations during on_stop.
                self.observed.acquire().await.unwrap().forget();
                Ok(())
            })
        }
    }

    for stop in [false, true] {
        let (entered, mut rx) = mpsc::unbounded_channel();
        let names = ["left", "right", "serial", "after"];
        let gates = names.map(|_| Arc::new(Semaphore::new(0)));
        let tools = names
            .iter()
            .zip(&gates)
            .map(|(&name, release)| {
                Arc::new(Record {
                    name,
                    entered: entered.clone(),
                    release: release.clone(),
                }) as Arc<dyn Tool>
            })
            .collect();
        let script = Arc::new(ScriptedProvider::new([
            calls(names.map(|n| call(n, n, json!({}))).into()),
            say("done"),
        ]));
        let hook = Arc::new(Stop {
            right: gates[1].clone(),
            observed: Semaphore::new(0),
        });
        let runtime = Runtime::builder(script.clone(), model())
            .hooks(HookPipeline::new(vec![hook.clone()]))
            .tools(tools)
            .build()
            .unwrap();
        let s = runtime.open_memory().await.unwrap();
        let mut feed = s.follow(Seq(0));
        let run = s.submit(crate::input("batch")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut pair = [rx.recv().await.unwrap(), rx.recv().await.unwrap()];
            pair.sort();
            assert_eq!(pair, ["left", "right"]);
            if stop {
                run.request_stop().await.unwrap();
            } else {
                gates[1].add_permits(1);
            }
            loop {
                if let Notice::Committed(row) = feed.next().await.unwrap()
                    && let Entry::ToolResult { tool, .. } = row.entry
                {
                    assert_eq!(tool, "right");
                    break;
                }
            }
            assert!(rx.try_recv().is_err());
            hook.observed.add_permits(1);
            gates[0].add_permits(1);
            if !stop {
                for i in 2..4 {
                    assert_eq!(rx.recv().await, Some(names[i]));
                    assert!(rx.try_recv().is_err());
                    gates[i].add_permits(1);
                }
            }
            let end = run.wait().await.unwrap();
            assert_eq!(
                end.outcome,
                if stop {
                    TurnOutcome::Stopped
                } else {
                    TurnOutcome::Completed
                }
            );
        })
        .await
        .unwrap();
        let rows = s.page(Seq(0), 64).await.unwrap();
        let results: Vec<_> = rows
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::ToolResult { tool, status, .. } => Some((tool.as_str(), status)),
                _ => None,
            })
            .collect();
        let tail = if stop {
            &ToolStatus::Skipped
        } else {
            &ToolStatus::Ok
        };
        assert_eq!(
            results,
            [
                ("right", &ToolStatus::Ok),
                ("left", &ToolStatus::Ok),
                ("serial", tail),
                ("after", tail)
            ]
        );
        assert_eq!(script.requests().len(), if stop { 1 } else { 2 });
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn parallel_groups_bound_fanout_and_drain_before_another_group() {
    let (entered, mut rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let tools = ["scan", "child"].map(|name| {
        Arc::new(Record {
            name,
            entered: entered.clone(),
            release: release.clone(),
        }) as Arc<dyn Tool>
    });
    let mut batch: Vec<_> = (0..17)
        .map(|i| call(&format!("c{i}"), "scan", json!({})))
        .collect();
    batch.push(call("last", "child", json!({})));
    let rt = Runtime::builder(ScriptedProvider::new([calls(batch), say("done")]), model())
        .tools(tools.to_vec())
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let run = s.submit(super::input("batch")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..16 {
            assert_eq!(rx.recv().await, Some("scan"));
        }
        assert!(rx.try_recv().is_err());
        release.add_permits(16);
        assert_eq!(rx.recv().await, Some("scan"));
        assert!(rx.try_recv().is_err());
        release.add_permits(1);
        assert_eq!(rx.recv().await, Some("child"));
        release.add_permits(1);
        run.wait().await.unwrap();
    })
    .await
    .unwrap();
    s.close().await.unwrap();
}

#[tokio::test]
async fn parallel_batches_stop_at_a_serial_call_or_panicking_group() {
    let (entered, mut rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let names = ["p1", "serial", "p2", "broken_group", "p3"];
    let p = ScriptedProvider::new([
        calls(
            names
                .iter()
                .map(|name| call(name, name, json!({})))
                .collect(),
        ),
        say("done"),
    ]);
    let tools = names.map(|name| {
        Arc::new(Record {
            name,
            entered: entered.clone(),
            release: release.clone(),
        }) as Arc<dyn Tool>
    });
    let rt = Runtime::builder(p, model())
        .tools(tools.to_vec())
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.submit(super::input("batch")).await.unwrap().turn();
    for name in names {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap(),
            Some(name)
        );
        assert!(rx.try_recv().is_err());
        release.add_permits(1);
    }
    s.wait(turn).await.unwrap();
    s.close().await.unwrap();
}

#[tokio::test]
async fn parallel_results_commit_before_an_earlier_tool_finishes() {
    let (entered, mut rx) = mpsc::unbounded_channel();
    let first = Arc::new(Semaphore::new(0));
    let second = Arc::new(Semaphore::new(0));
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![call("a", "a", json!({})), call("b", "b", json!({}))]),
        say("done"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(Record {
            name: "a",
            entered: entered.clone(),
            release: first.clone(),
        }),
        Arc::new(Record {
            name: "b",
            entered,
            release: second.clone(),
        }),
    ];
    let s = Runtime::builder(p.clone(), model())
        .tools(tools)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let turn = s.submit(super::input("batch")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(5), async {
        rx.recv().await.unwrap();
        rx.recv().await.unwrap();
    })
    .await
    .unwrap();
    second.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if s.page(ion_agent::Seq(0), 100).await.unwrap().iter().any(
                |r| matches!(&r.entry, ion_agent::Entry::ToolResult { tool, .. } if tool == "b"),
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(p.requests().len(), 1);
    let live = s.status_detail().await.unwrap().live;
    assert_eq!(
        live.active_tools
            .iter()
            .map(|t| t.label.as_str())
            .collect::<Vec<_>>(),
        ["a"]
    );
    first.add_permits(1);
    s.wait(turn).await.unwrap();
    let reqs = p.requests();
    let ids: Vec<_> = reqs[1]
        .messages
        .iter()
        .flat_map(|msg| &msg.parts)
        .filter_map(|part| match part {
            ion_agent::ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["a", "b"]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn hook_panics_do_not_erase_completed_calls_or_drop_siblings() {
    use ion_agent::{
        Entry, Hook, HookDecision, HookFuture, HookPipeline, PostToolCall, PreToolCall, Seq,
        ToolStatus,
    };
    struct Fault;
    impl Hook for Fault {
        fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
            if call.tool == "blocked" {
                panic!("preflight");
            }
            Box::pin(async { Ok(HookDecision::Allow) })
        }

        fn post_tool<'a>(&'a self, call: &'a PostToolCall) -> HookFuture<'a> {
            Box::pin(async move {
                if call.tool == "first" {
                    panic!("after execution");
                }
                Ok(())
            })
        }
    }
    let (entered, mut rx) = mpsc::unbounded_channel();
    let names = ["blocked", "first", "second"];
    let tools = names.map(|name| {
        Arc::new(Record {
            name,
            entered: entered.clone(),
            release: Arc::new(Semaphore::new(1)),
        }) as Arc<dyn Tool>
    });
    let batch = calls(names.map(|name| call(name, name, json!({}))).into());
    let rt = Runtime::builder(ScriptedProvider::new([batch, say("done")]), model())
        .tools(tools.into())
        .hooks(HookPipeline::new(vec![Arc::new(Fault)]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.submit(super::input("batch")).await.unwrap().turn();
    assert_eq!(s.wait(turn).await.unwrap().text, "done");
    let records = s.page(Seq(0), 32).await.unwrap();
    assert!(
        !records
            .iter()
            .any(|r| matches!(&r.entry, Entry::ToolIntent { tool, .. } if tool == "blocked"))
    );
    let mut results: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult { tool, status, .. } => Some((tool.as_str(), *status)),
            _ => None,
        })
        .collect();
    results.sort_by_key(|r| r.0);
    assert_eq!(
        results,
        [
            ("blocked", ToolStatus::Error),
            ("first", ToolStatus::Ok),
            ("second", ToolStatus::Ok)
        ]
    );
    let mut executed = [rx.try_recv().unwrap(), rx.try_recv().unwrap()];
    executed.sort_unstable();
    assert_eq!(executed, ["first", "second"]);
    assert!(rx.is_empty());
    assert_eq!(
        s.close().await.unwrap().cleanup_errors,
        ["post-tool hook panicked"]
    );
}

#[tokio::test]
async fn panicking_parallel_tool_keeps_sibling_observation() {
    let (entered, mut rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("x", "boom", json!({})),
            call("y", "slow", json!({})),
        ]),
        say("done"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(Boom),
        Arc::new(Record {
            name: "slow",
            entered,
            release: release.clone(),
        }),
    ];
    let s = Runtime::builder(p.clone(), model())
        .tools(tools)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let turn = s.submit(super::input("batch")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap();
    // The panic commits as this call's observation while the sibling is
    // still gated: it must not fail the actor or discard the batch.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if s.page(ion_agent::Seq(0), 100).await.unwrap().iter().any(|r| {
                matches!(&r.entry, ion_agent::Entry::ToolResult { tool, status, .. } if tool == "boom" && *status != ion_agent::ToolStatus::Ok)
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.add_permits(1);
    s.wait(turn).await.unwrap();
    let reqs = p.requests();
    let ids: Vec<_> = reqs[1]
        .messages
        .iter()
        .flat_map(|msg| &msg.parts)
        .filter_map(|part| match part {
            ion_agent::ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["x", "y"]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn nested_child_fanout_shares_the_root_capacity() {
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let block = fn_tool(spec("block"), {
        let (entered, release) = (entered.clone(), release.clone());
        move |_: Value, _| {
            let (entered, release) = (entered.clone(), release.clone());
            async move {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
                Ok(ToolOutput::default())
            }
        }
    });
    let fanout = fn_tool(spec("fanout"), move |_: Value, cx: ToolContext| {
        let (entered, release) = (entered.clone(), release.clone());
        async move {
            let child = || ChildSession {
                tools: Some(vec!["block".into()]),
                memory: true,
                model: Some(ion_agent::ResolvedModel::new(
                    Arc::new(ScriptedProvider::new([
                        calls(vec![call("b", "block", json!({}))]),
                        say("released"),
                    ])),
                    model(),
                )),
                ..ChildSession::new("grandchild")
            };
            let jobs: Vec<_> = (0..15)
                .map(|_| {
                    let (cx, child) = (cx.clone(), child());
                    tokio::spawn(async move { cx.spawn_child(child).await })
                })
                .collect();
            entered.acquire_many(15).await.unwrap().forget();
            // Capacity must be reserved before starting workspace I/O.
            let mut extra = child();
            extra.cwd = Some("nonexistent-child-workspace".into());
            let excess = cx.spawn_child(extra).await;
            release.add_permits(15);
            for job in jobs {
                assert_eq!(
                    job.await.unwrap().unwrap().summary().unwrap().text,
                    "released"
                );
            }
            assert!(
                matches!(excess, Err(RuntimeError::InvalidConfig(msg)) if msg.contains("active child session limit"))
            );
            release.add_permits(1);
            assert_eq!(
                cx.spawn_child(child())
                    .await
                    .unwrap()
                    .summary()
                    .unwrap()
                    .text,
                "released"
            );
            Ok(ToolOutput {
                model_view: "verified".into(),
                ..ToolOutput::default()
            })
        }
    });
    let parent = fn_tool(spec("parent"), |_: Value, cx: ToolContext| async move {
        let child = cx
            .spawn_child(ChildSession {
                tools: Some(vec!["fanout".into(), "block".into()]),
                ..ChildSession::new("child")
            })
            .await
            .unwrap();
        Ok(ToolOutput {
            model_view: child.summary().unwrap().text.clone(),
            ..ToolOutput::default()
        })
    });
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![call("p", "parent", json!({}))]),
        calls(vec![call("f", "fanout", json!({}))]),
        say("child done"),
        say("parent done"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(parent), Arc::new(fanout), Arc::new(block)];
    let rt = Runtime::builder(p.clone(), model())
        .tools(tools)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.prompt("fanout"))
        .await
        .unwrap()
        .unwrap();
    assert!(p.requests()[2].messages.iter().flat_map(|msg| &msg.parts).any(|part| {
        matches!(part, ion_agent::ContentPart::ToolResult { text, .. } if text == "verified")
    }));
    s.close().await.unwrap();
}
