use super::*;
use ion_agent::Notice;
use std::time::Duration;
use tokio::{sync::Semaphore, time::timeout};

const WAIT: Duration = Duration::from_secs(5);

struct Trial {
    runtime: Runtime,
    parent: Arc<ScriptedProvider>,
    child: Arc<ScriptedProvider>,
    entered: Arc<Semaphore>,
    cancelled: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl Trial {
    fn new() -> Self {
        let parent = Arc::new(ScriptedProvider::new([
            delegate(
                json!({"prompt":"review", "model":"other/model", "tools":["gate"], "background":true}),
            ),
            delegate(json!({"action":"status"})),
            say("independent work done"),
            say("integrated"),
        ]));
        let child = Arc::new(ScriptedProvider::new([
            calls(vec![call("effect", "gate", json!({}))]),
            say("findings"),
        ]));
        Self::with_providers(parent, child)
    }

    fn with_providers(parent: Arc<ScriptedProvider>, child: Arc<ScriptedProvider>) -> Self {
        let entered = Arc::new(Semaphore::new(0));
        let cancelled = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let gate = probe("gate", {
            let (entered, cancelled, release) =
                (entered.clone(), cancelled.clone(), release.clone());
            move |_, ctx| {
                let (entered, cancelled, release) =
                    (entered.clone(), cancelled.clone(), release.clone());
                async move {
                    entered.add_permits(1);
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => {
                            cancelled.add_permits(1);
                            release.acquire().await.unwrap().forget();
                            Err(ToolError::Cancelled)
                        }
                        permit = release.acquire() => {
                            permit.unwrap().forget();
                            Ok(ToolOutput::default())
                        }
                    }
                }
            }
        });
        let tool = routed(child.clone(), model("other", "model"));
        let runtime = rt(parent.clone())
            .tools(vec![Arc::new(tool), gate])
            .build()
            .unwrap();
        Self {
            runtime,
            parent,
            child,
            entered,
            release,
            cancelled,
        }
    }

    async fn start(&self, s: &Session) -> ion_agent::Run {
        let run = self.park(s, 1).await;
        assert_eq!(self.parent.requests().len(), 3);
        let rows = results(s).await;
        let id = s.delegations()[0].id().to_string();
        assert_eq!(rows[0].0, ToolStatus::Yielded);
        assert!(rows[0].1.contains(&id) && rows[1].1.contains(&id));
        run
    }

    async fn park(&self, s: &Session, count: u32) -> ion_agent::Run {
        let mut observer = s.observe();
        let run = s
            .submit(ion_agent::Message {
                role: Role::User,
                parts: vec![ContentPart::Text("delegate".into())],
            })
            .await
            .unwrap();
        timeout(WAIT, async {
            self.entered.acquire_many(count).await.unwrap().forget();
            loop {
                if let Notice::Committed(rec) = observer.recv().await.unwrap()
                    && matches!(
                        rec.entry,
                        Entry::AssistantCommitted {
                            stop: StopReason::EndTurn,
                            ..
                        }
                    )
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        run
    }
}

#[tokio::test]
async fn parent_overlaps_child_and_gets_one_report_after_observer_and_waiter_leave() {
    let t = Trial::new();
    let dir = tempdir().unwrap();
    let path = dir.path().join("parent.db");
    let s = t.runtime.open_or_create(&path).await.unwrap();
    let run = t.start(&s).await;
    let turn = run.turn();
    drop(run);
    let child = s.delegations().pop().unwrap();
    child.steer("check the replacement".into()).await.unwrap();
    t.release.add_permits(1);
    let end = timeout(WAIT, s.wait_task(turn)).await.unwrap().unwrap();
    assert_eq!(end.final_text(), Some("integrated"));
    assert_eq!(
        child.wait().await.unwrap().summary().unwrap().final_text(),
        Some("findings")
    );
    assert!(s.delegations().is_empty());
    assert!(child.steer("too late".into()).await.is_err());
    assert!(text_parts(&t.child.requests()[1], Role::User).contains(&"check the replacement"));
    let inputs = t.parent.requests();
    assert_eq!(inputs.len(), 4);
    let context = text_parts(&inputs[3], Role::User).join("\n");
    assert_eq!(context.matches("findings").count(), 1);
    assert!(context.contains(&child.id().to_string()));
    drop(child);
    s.close().await.unwrap();
    let reopened = t.runtime.open_or_create(path).await.unwrap();
    let entries = reopened.page(Seq(0), 128).await.unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|r| matches!(
                &r.entry,
                Entry::AgentReport {
                    status: ToolStatus::Ok,
                    report: Some(info),
                    ..
                } if info.tool == "subagent" && info.preview.as_deref() == Some("findings\ncompleted")
            ))
            .count(),
        1
    );
    assert!(reopened.delegations().is_empty());
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn background_failure_preserves_the_saved_child_diagnostic() {
    let dir = tempdir().unwrap();
    let parent = Arc::new(ScriptedProvider::new([
        delegate(
            json!({"prompt":"count", "background":true, "model":"other/model",
            "schema":{"type":"object"}, "tools":["gate"]}),
        ),
        say("waiting"),
        say("integrated"),
    ]));
    let child = Arc::new(ScriptedProvider::new([
        calls(vec![call("effect", "gate", json!({}))]),
        say("forgot to reply"),
    ]));
    let t = Trial::with_providers(parent, child);
    let s = t
        .runtime
        .open_new(dir.path().join("parent.db"))
        .await
        .unwrap();
    let run = t.park(&s, 1).await;
    let job = s.delegations().pop().unwrap();
    t.release.add_permits(1);
    timeout(WAIT, run.wait()).await.unwrap().unwrap();
    let requests = t.parent.requests();
    let diagnostic = text_parts(requests.last().unwrap(), Role::User)
        .into_iter()
        .find_map(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap();
    assert_eq!(diagnostic["outcome"], "incomplete");
    assert_eq!(diagnostic["resume"], job.session().0);
    assert!(diagnostic["error"].as_str().unwrap().contains("reply"));
    assert!(s.page(Seq(0), 128).await.unwrap().iter().any(|r| matches!(
        r.entry,
        Entry::AgentReport {
            status: ToolStatus::Error,
            ..
        }
    )));
    s.close().await.unwrap();
}

#[tokio::test]
async fn saturated_parent_joins_every_admitted_worker_and_reopens_without_relaunch() {
    const LIMIT: u32 = 16;
    let launches = (0..=LIMIT).map(|i| {
        let args = json!({
            "prompt": format!("review {i}"),
            "model": "other/model",
            "tools": ["gate"],
            "background": true
        });
        call(&format!("worker-{i}"), "subagent", args)
    });
    let parent = Arc::new(ScriptedProvider::new([
        calls(launches.collect()),
        say("parked"),
        say("new answer"),
    ]));
    let child = Arc::new(ScriptedProvider::new(
        (0..LIMIT).map(|_| calls(vec![call("held", "gate", json!({}))])),
    ));
    let t = Trial::with_providers(parent, child);
    let dir = tempdir().unwrap();
    let path = dir.path().join("parent.db");
    let s = t.runtime.open_or_create(&path).await.unwrap();
    let run = t.park(&s, LIMIT).await;
    let rows = results(&s).await;
    let mut active = s.delegations();
    assert_eq!(active.len(), LIMIT as usize);
    assert_eq!(rows.len(), active.len() + 1);
    assert_eq!(
        rows.iter()
            .filter(|(status, _)| *status == ToolStatus::Yielded)
            .count(),
        active.len()
    );
    assert!(
        rows.iter()
            .any(|(status, text)| *status == ToolStatus::Error
                && text.contains("active child session limit"))
    );

    // Individual stop and parent stop overlap while cleanup is still blocked.
    active[0].request_stop();
    timeout(WAIT, t.cancelled.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(run.request_stop().await.unwrap());
    timeout(WAIT, t.cancelled.acquire_many(LIMIT - 1))
        .await
        .unwrap()
        .unwrap()
        .forget();
    let mut observer = s.observe();
    t.release.add_permits((LIMIT - 1) as usize);
    timeout(WAIT, async {
        let mut seen = 0;
        while seen < LIMIT - 1 {
            if let Notice::Committed(rec) = observer.recv().await.unwrap()
                && matches!(rec.entry, Entry::AgentReport { .. })
            {
                seen += 1;
            }
        }
    })
    .await
    .unwrap();
    let mut wait = Box::pin(run.wait());
    assert!(futures_util::poll!(&mut wait).is_pending());
    t.release.add_permits(1);
    assert_eq!(
        timeout(WAIT, wait).await.unwrap().unwrap().outcome,
        TurnOutcome::Stopped
    );
    assert!(s.delegations().is_empty());
    s.close().await.unwrap();

    let reopened = t.runtime.open_or_create(path).await.unwrap();
    reopened.prompt("new work").await.unwrap();
    let requests = t.parent.requests();
    assert_eq!(requests.len(), 3);
    let context = text_parts(&requests[2], Role::User).join("\n");
    assert!(context.contains("new work"));
    for record in reopened.page(Seq(0), 256).await.unwrap() {
        if let Entry::AgentReport {
            run,
            session,
            status,
            ..
        } = record.entry
        {
            let i = active
                .iter()
                .position(|worker| worker.id().to_string() == run)
                .expect("duplicate or unadmitted report");
            assert_eq!(active.swap_remove(i).session(), &session);
            assert_eq!(
                context
                    .matches(&format!("Agent report (run {run},"))
                    .count(),
                1
            );
            assert_eq!(status, ToolStatus::Interrupted);
        }
    }
    assert!(active.is_empty());
    assert_eq!(t.child.requests().len(), LIMIT as usize);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn individual_stop_and_parent_interrupt_wait_for_actual_exit() {
    for parent in [false, true] {
        let t = Trial::new();
        let s = t.runtime.open_memory().await.unwrap();
        let run = t.start(&s).await;
        if parent {
            assert!(run.request_stop().await.unwrap());
        } else {
            s.delegations()[0].request_stop();
        }
        timeout(WAIT, t.cancelled.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        let mut join = Box::pin(run.wait());
        assert!(futures_util::poll!(&mut join).is_pending());
        t.release.add_permits(1);
        let end = timeout(WAIT, join).await.unwrap().unwrap();
        assert_eq!(
            end.outcome,
            if parent {
                TurnOutcome::Stopped
            } else {
                TurnOutcome::Completed
            }
        );
        assert_eq!(t.parent.requests().len(), if parent { 3 } else { 4 });
        assert!(s.page(Seq(0), 128).await.unwrap().iter().any(|r| matches!(
            r.entry,
            Entry::AgentReport {
                status: ToolStatus::Interrupted,
                ..
            }
        )));
        s.close().await.unwrap();
    }
}
