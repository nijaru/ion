use super::*;
use std::time::Duration;
use tokio::{sync::Semaphore, time::timeout};

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn fan_out_runs_two_children_before_either_finishes() {
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let gate = probe("gate", {
        let (entered, release) = (entered.clone(), release.clone());
        move |_, _| {
            let (entered, release) = (entered.clone(), release.clone());
            async move {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
                Ok(ToolOutput::default())
            }
        }
    });
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "subagent", json!({"prompt":"first", "tools":["gate"]})),
            call(
                "b",
                "subagent",
                json!({"prompt":"second", "tools":["gate"]}),
            ),
            call("serial", "serial", json!({})),
        ]),
        calls(vec![call("g1", "gate", json!({}))]),
        calls(vec![call("g2", "gate", json!({}))]),
        say("answer one"),
        say("answer two"),
        say("parent finished"),
    ]));
    let serial = probe("serial", |_, _| async {
        Ok(ToolOutput {
            model_view: "ran serially".into(),
            ..ToolOutput::default()
        })
    });
    let s = rt(p)
        .tools(vec![Arc::new(SubagentTool::new()), gate, serial])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let mut prompt = Box::pin(s.prompt("fan out"));
    tokio::select! {
        permits = timeout(WAIT, entered.acquire_many(2)) => permits.unwrap().unwrap().forget(),
        out = &mut prompt => panic!("parent finished before fan-out: {out:?}"),
    }
    release.add_permits(2);
    timeout(WAIT, prompt).await.unwrap().unwrap();
    let rows = results(&s).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2], (ToolStatus::Ok, "ran serially".into()));
    let views: Vec<Value> = rows[..2]
        .iter()
        .map(|(status, s)| {
            assert_eq!(*status, ToolStatus::Ok);
            serde_json::from_str(s).unwrap()
        })
        .collect();
    assert!(views.iter().all(|view| view.get("resume").is_none()));
    let mut summaries = views
        .iter()
        .map(|v| v["text"].as_str().unwrap())
        .collect::<Vec<_>>();
    summaries.sort_unstable();
    assert_eq!(summaries, ["answer one", "answer two"]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn children_cannot_delegate_even_when_requested_explicitly() {
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"delegate again","tools":["subagent"]})),
        say("finished"),
    ]));
    let s = rt(p.clone())
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    s.prompt("parent").await.unwrap();
    assert_eq!(p.requests().len(), 2);
    assert!(results(&s).await[0].1.contains("cannot delegate"));
    s.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_joins_all_active_subagents_before_settling() {
    let entered = Arc::new(Semaphore::new(0));
    let cancelled = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let gate = probe("gate", {
        let (entered, cancelled, release) = (entered.clone(), cancelled.clone(), release.clone());
        move |_, ctx| {
            let (entered, cancelled, release) =
                (entered.clone(), cancelled.clone(), release.clone());
            async move {
                entered.add_permits(1);
                ctx.cancel.cancelled().await;
                cancelled.add_permits(1);
                release.acquire().await.unwrap().forget();
                Err(ToolError::Cancelled)
            }
        }
    });
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "subagent", json!({"prompt":"first", "tools":["gate"]})),
            call(
                "b",
                "subagent",
                json!({"prompt":"second", "tools":["gate"]}),
            ),
        ]),
        calls(vec![call("g1", "gate", json!({}))]),
        calls(vec![call("g2", "gate", json!({}))]),
    ]));
    let s = Arc::new(
        rt(p.clone())
            .tools(vec![Arc::new(SubagentTool::new()), gate])
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap(),
    );
    let run = tokio::spawn({
        let s = s.clone();
        async move { s.prompt("interrupt me").await }
    });
    timeout(WAIT, entered.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    let stop = tokio::spawn({
        let s = s.clone();
        async move { s.interrupt().await }
    });
    timeout(WAIT, cancelled.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(!stop.is_finished());
    assert!(!run.is_finished());
    assert!(s.status().await.unwrap().1.is_some());
    release.add_permits(2);
    assert!(
        timeout(WAIT, stop)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .cleanup_errors
            .is_empty()
    );
    assert_eq!(
        timeout(WAIT, run).await.unwrap().unwrap().unwrap().outcome,
        TurnOutcome::Stopped
    );
    assert_eq!(p.requests().len(), 3);
    // Both children joined with a stopped turn, not just a stop request.
    let rows = results(&s).await;
    assert_eq!(rows.len(), 2);
    for (status, body) in rows {
        assert_eq!(status, ToolStatus::Interrupted);
        let report: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(report["outcome"], "stopped");
        assert_eq!(report["turn"], 1);
    }
    Arc::into_inner(s).unwrap().close().await.unwrap();
}
