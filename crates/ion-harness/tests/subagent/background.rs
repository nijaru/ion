use super::*;
use ion_agent::{Notice, ResolvedModel};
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
        let tool = SubagentTool::with_resolver(Arc::new({
            let child = child.clone();
            move |_| Ok(ResolvedModel::new(child.clone(), model("other", "model")))
        }));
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
        let mut observer = s.observe();
        let run = s
            .submit(ion_agent::Message {
                role: Role::User,
                parts: vec![ContentPart::Text("delegate".into())],
            })
            .await
            .unwrap();
        timeout(WAIT, async {
            self.entered.acquire().await.unwrap().forget();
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
        assert_eq!(self.parent.requests().len(), 3);
        let rows = results(s).await;
        let id = s.delegations()[0].id().to_string();
        assert_eq!(rows[0].0, ToolStatus::Yielded);
        assert!(rows[0].1.contains(&id) && rows[1].1.contains(&id));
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
                r.entry,
                Entry::AgentReport {
                    status: ToolStatus::Ok,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(reopened.delegations().is_empty());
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
