use std::{sync::Arc, time::Duration};

use ion_runtime::{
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

    fn parallel(&self) -> bool {
        self.name != "serial"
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
async fn parallel_batches_stop_at_a_serial_call() {
    let (entered, mut rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let names = ["p1", "serial", "p2"];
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
            if s.page(ion_runtime::Seq(0), 100).await.unwrap().iter().any(
                |r| matches!(&r.entry, ion_runtime::Entry::ToolResult { tool, .. } if tool == "b"),
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(p.requests().len(), 1);
    first.add_permits(1);
    s.wait(turn).await.unwrap();
    let reqs = p.requests();
    let ids: Vec<_> = reqs[1]
        .messages
        .iter()
        .flat_map(|msg| &msg.parts)
        .filter_map(|part| match part {
            ion_runtime::ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["a", "b"]);
    s.close().await.unwrap();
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
            if s.page(ion_runtime::Seq(0), 100).await.unwrap().iter().any(|r| {
                matches!(&r.entry, ion_runtime::Entry::ToolResult { tool, status, .. } if tool == "boom" && *status != ion_runtime::ToolStatus::Ok)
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
            ion_runtime::ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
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
                memory: true,
                model: Some((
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
            let excess = cx.spawn_child(child()).await;
            release.add_permits(15);
            for job in jobs {
                assert_eq!(job.await.unwrap().unwrap().summary.text, "released");
            }
            assert!(
                matches!(excess, Err(RuntimeError::InvalidConfig(msg)) if msg.contains("active child session limit"))
            );
            release.add_permits(1);
            assert_eq!(
                cx.spawn_child(child()).await.unwrap().summary.text,
                "released"
            );
            Ok(ToolOutput {
                model_view: "verified".into(),
                ..ToolOutput::default()
            })
        }
    });
    let parent = fn_tool(spec("parent"), |_: Value, cx: ToolContext| async move {
        let child = cx.spawn_child(ChildSession::new("child")).await.unwrap();
        Ok(ToolOutput {
            model_view: child.summary.text,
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
        matches!(part, ion_runtime::ContentPart::ToolResult { text, .. } if text == "verified")
    }));
    s.close().await.unwrap();
}
