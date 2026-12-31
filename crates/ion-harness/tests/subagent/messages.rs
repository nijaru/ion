use super::*;
use ion_agent::{AgentGroup, MailKind, ReplyWait};
use ion_harness::MessageTool;
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);

struct Gate {
    ctx: ToolContext,
    done: oneshot::Sender<()>,
}

fn gate() -> (Arc<dyn Tool>, mpsc::UnboundedReceiver<Gate>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let hold = probe("hold", move |_, ctx| {
        let tx = tx.clone();
        async move {
            let (done, wait) = oneshot::channel();
            let cancel = ctx.cancel.clone();
            assert!(tx.send(Gate { ctx, done }).is_ok());
            tokio::select! {
                _ = cancel.cancelled() => Err(ToolError::Cancelled),
                _ = wait => Ok(ToolOutput::default()),
            }
        }
    });
    (hold, rx)
}

fn pause() -> Response {
    calls(vec![call("hold", "hold", json!({}))])
}

fn start() -> ion_agent::Message {
    ion_agent::Message {
        role: Role::User,
        parts: vec![ContentPart::Text("review".into())],
    }
}

#[tokio::test]
async fn parent_sends_to_fresh_work_but_can_answer_during_child_recovery() {
    for stop in [false, true] {
        timeout(WAIT, message_during_recovery(stop)).await.unwrap();
    }
}

async fn message_during_recovery(stop: bool) {
    use ion_agent::ChildSession;
    use ion_session::{
        DelegationOrigin, Event, Journal, OccurrenceId, SessionId, SqliteJournal, TurnMachine,
        WallMs,
    };

    let dir = tempdir().unwrap();
    let (hold, mut rx) = gate();
    let script = Arc::new(ScriptedProvider::new([
        pause(),
        pause(),
        say("recovered"),
        say("parent done"),
    ]));
    let runtime = rt(script.clone())
        .cwd(dir.path())
        .tools(vec![hold, Arc::new(MessageTool)])
        .build()
        .unwrap();
    let session = runtime
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();
    let id = uuid::Uuid::now_v7().to_string();
    let children = dir.path().join(ChildSession::CHILDREN_DIR);
    std::fs::create_dir_all(&children).unwrap();
    let mut child = SqliteJournal::open_new_delegated(
        children.join(format!("{id}.db")),
        SessionId(id.clone()),
        None,
        DelegationOrigin {
            parent: session.id().clone(),
            occurrence: OccurrenceId {
                seq: Seq(1),
                idx: 0,
            },
        },
    )
    .unwrap();
    let step = TurnMachine::step(
        &child.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: start(),
            authority: runtime.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    child.commit(step.into_plan().unwrap()).unwrap();
    drop(child);

    let run = session.submit(start()).await.unwrap();
    let parent = rx.recv().await.unwrap();
    let next = Arc::new(ScriptedProvider::new([
        pause(),
        calls(vec![call("final", "reply", json!({"done":true}))]),
    ]));
    let job = parent
        .ctx
        .delegate(
            ChildSession {
                resume: Some(id),
                label: Some("fresh job".into()),
                system_prefix: Some("new assignment only".into()),
                schema: Some(json!({"type":"object"})),
                model: Some(ion_agent::ResolvedModel::new(
                    next.clone(),
                    model("other", "next"),
                )),
                effort: Some(ion_ai::Effort::Low),
                tools: Some(vec!["hold".into(), "message".into()]),
                ..ChildSession::new("fresh work")
            },
            |_, _| ToolOutput::default(),
        )
        .await
        .unwrap();
    let recovering = rx.recv().await.unwrap();
    let peers = parent.ctx.peers().await.unwrap();
    assert_eq!(peers.len(), 1);
    let recovery = peers[0].run;
    assert_ne!(
        recovery,
        job.id(),
        "the previous task must not claim the new address"
    );
    let caller = parent.ctx.cancel.child_token();
    let mut withdrawn = std::pin::pin!(job.steer_guarded("withdrawn".into(), &caller));
    assert!(futures_util::poll!(&mut withdrawn).is_pending());
    caller.cancel();
    assert!(matches!(
        withdrawn.await,
        Err(ion_agent::RuntimeError::Tool(ToolError::Cancelled))
    ));
    let mut correction = std::pin::pin!(job.steer("updated plan".into()));
    assert!(futures_util::poll!(&mut correction).is_pending());
    let question = recovering
        .ctx
        .send_message(
            recovering.ctx.parent_run().unwrap(),
            MailKind::Question,
            "finish recovery?".into(),
        )
        .await
        .unwrap();
    let mut note = std::pin::pin!(parent.ctx.send_message(
        job.id(),
        MailKind::Note { quiet: true },
        "new evidence".into()
    ));
    assert!(futures_util::poll!(&mut note).is_pending());
    if stop {
        job.request_stop();
        assert!(note.await.is_err());
        assert!(correction.await.is_err());
        assert!(next.requests().is_empty());
        assert!(
            !session
                .page(Seq(0), 64)
                .await
                .unwrap()
                .iter()
                .any(|r| matches!(r.entry, Entry::MessageIntent { .. }))
        );
        session
            .close_with(ion_agent::CloseMode::StopAndJoin)
            .await
            .unwrap();
        return;
    }
    parent
        .ctx
        .send_message(
            recovery,
            MailKind::Reply {
                question: question.id.clone(),
            },
            "yes".into(),
        )
        .await
        .unwrap();
    assert_eq!(question.wait().await, ReplyWait::Answered);
    recovering.done.send(()).unwrap();
    let (sent, steered) = tokio::join!(note, correction);
    sent.unwrap();
    steered.unwrap();
    let fresh = rx.recv().await.unwrap();
    assert_eq!(parent.ctx.peers().await.unwrap()[0].run, job.id());
    let update = ion_harness::SubagentTool::new()
        .execute(
            json!({"action":"update", "run":job.id().to_string(), "thinking":"high"}),
            parent.ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&update.model_view).unwrap()["updated"],
        true
    );
    assert!(
        parent
            .ctx
            .send_message(recovery, MailKind::Note { quiet: false }, "stale".into())
            .await
            .is_err()
    );
    fresh.done.send(()).unwrap();
    let result = job.wait().await.unwrap();
    assert_eq!(result.summary().unwrap().reply, Some(json!({"done":true})));
    assert!(
        job.set_effort(ion_ai::Effort::Low, &parent.ctx.cancel)
            .await
            .is_err()
    );
    parent.done.send(()).unwrap();
    run.wait().await.unwrap();
    let requests = script.requests();
    for request in &requests[1..3] {
        assert_eq!(request.model, model("script", "test"));
        assert_eq!(request.effort, None);
        assert!(!request.tools.iter().any(|tool| tool.name == "reply"));
        assert!(
            !request
                .system
                .iter()
                .any(|s| s.contains("new assignment only"))
        );
        assert!(!text_parts(request, Role::User).contains(&"fresh work"));
    }
    assert_eq!(requests[3].effort, None);
    let fresh = next.requests();
    assert_eq!(fresh.len(), 2);
    assert!(
        fresh[0]
            .system
            .iter()
            .any(|s| s.contains("new assignment only"))
    );
    assert!(fresh[0].tools.iter().any(|tool| tool.name == "reply"));
    assert_eq!(fresh[0].model, model("other", "next"));
    assert_eq!(fresh[0].effort, Some(ion_ai::Effort::Low));
    assert_eq!(fresh[1].model, model("other", "next"));
    assert_eq!(fresh[1].effort, Some(ion_ai::Effort::High));
    assert!(text_parts(&requests[2], Role::User).contains(&"yes"));
    assert!(!text_parts(&requests[2], Role::User).contains(&"new evidence"));
    let inputs = text_parts(&fresh[1], Role::User);
    assert!(inputs.contains(&"fresh work"));
    assert!(!inputs.contains(&"stale"));
    assert!(!inputs.contains(&"withdrawn"));
    assert_eq!(inputs.iter().filter(|s| **s == "updated plan").count(), 1);
    assert_eq!(inputs.iter().filter(|s| **s == "new evidence").count(), 1);
    session.close().await.unwrap();
}

#[tokio::test]
async fn siblings_exchange_questions_without_supervision_or_cyclic_waits() {
    timeout(WAIT, async {
        let (hold, mut rx) = gate();
        let task = |id: &str| {
            let mut args = json!({
                "prompt":"private review instructions", "model":"other/worker",
                "tools":["hold","message"],"background":true
            });
            if id == "a" {
                args["label"] = json!("parser");
            }
            call(id, "subagent", args)
        };
        let parent = Arc::new(ScriptedProvider::new([
            calls(vec![task("a"), task("b")]),
            say("waiting"),
            say("first"),
            say("both"),
        ]));
        let worker = Arc::new(ScriptedProvider::new([
            pause(),
            pause(),
            say("A"),
            say("B"),
        ]));
        let child = worker.clone();
        let tool = routed(child, model("other", "worker"));
        let group = AgentGroup::default();
        let runtime = rt(parent)
            .tools(vec![Arc::new(tool), hold.clone(), Arc::new(MessageTool)])
            .build()
            .unwrap()
            .with_agent_group(group.clone());
        let session = runtime.open_memory().await.unwrap();
        let run = session.submit(start()).await.unwrap();
        let a = rx.recv().await.unwrap();
        let b = rx.recv().await.unwrap();
        let sibling = async |ctx: &ToolContext| {
            let peers = ctx.peers().await.unwrap();
            assert_eq!(peers.len(), 2);
            assert!(ctx.delegations().unwrap().is_empty());
            peers.into_iter().find(|p| p.parent.is_some()).unwrap()
        };
        let (peer_a, peer_b) = (sibling(&b.ctx).await, sibling(&a.ctx).await);
        let mut labels = [peer_a.label.as_deref(), peer_b.label.as_deref()];
        labels.sort();
        assert_eq!(labels, [None, Some("parser")]);
        let outsider = rt(Arc::new(ScriptedProvider::new([pause(), say("done")])))
            .tools(vec![hold, Arc::new(MessageTool)])
            .build()
            .unwrap()
            .with_agent_group(group)
            .open_memory()
            .await
            .unwrap();
        let other_run = outsider.submit(start()).await.unwrap();
        let other = rx.recv().await.unwrap();
        let peers = other.ctx.peers().await.unwrap();
        assert_eq!(peers.len(), 3);
        assert!(peers.iter().all(|p| p.label.is_none()));
        other.done.send(()).unwrap();
        other_run.wait().await.unwrap();
        outsider.close().await.unwrap();
        let (to_a, to_b) = (peer_a.run, peer_b.run);
        assert_ne!(to_a, to_b);
        let q = a
            .ctx
            .send_message(to_b, MailKind::Question, "which branch?".into())
            .await
            .unwrap();
        let id = q.id.clone();
        let other = b
            .ctx
            .send_message(to_a, MailKind::Question, "which test?".into())
            .await
            .unwrap();
        assert_eq!(q.wait().await, ReplyWait::Interrupted);
        assert_eq!(other.wait().await, ReplyWait::Interrupted);
        let reply = MailKind::Reply { question: id };
        b.ctx
            .send_message(to_a, reply.clone(), "main".into())
            .await
            .unwrap();
        assert!(
            b.ctx
                .send_message(to_a, reply, "duplicate".into())
                .await
                .is_err()
        );
        a.done.send(()).unwrap();
        b.done.send(()).unwrap();
        run.wait().await.unwrap();
        let requests = worker.requests();
        let messages: Vec<_> = requests
            .iter()
            .flat_map(|req| text_parts(req, Role::User))
            .collect();
        for expected in ["which branch?", "which test?", "main"] {
            assert_eq!(messages.iter().filter(|s| **s == expected).count(), 1);
        }
        assert!(!messages.contains(&"duplicate"));
        session.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn explicit_group_connects_independent_runs_but_old_addresses_expire() {
    timeout(WAIT, async {
        let (hold, mut rx) = gate();
        let script = Arc::new(ScriptedProvider::new([
            pause(),
            pause(),
            pause(),
            say("done"),
            pause(),
            say("done"),
            say("done"),
        ]));
        let runtime = rt(script)
            .tools(vec![hold, Arc::new(MessageTool)])
            .build()
            .unwrap();
        let private = runtime.open_memory().await.unwrap();
        let runtime = runtime.with_agent_group(AgentGroup::default());
        let a = runtime.open_memory().await.unwrap();
        let b = runtime.open_memory().await.unwrap();
        let one = a.submit(start()).await.unwrap();
        let first = rx.recv().await.unwrap();
        let two = b.submit(start()).await.unwrap();
        let second = rx.recv().await.unwrap();
        let isolated = private.submit(start()).await.unwrap();
        let outside = rx.recv().await.unwrap();
        assert!(outside.ctx.peers().await.unwrap().is_empty());
        let id = first.ctx.peers().await.unwrap()[0].run;
        let question = first
            .ctx
            .send_message(id, MailKind::Question, "status?".into())
            .await
            .unwrap();
        second.done.send(()).unwrap();
        assert_eq!(question.wait().await, ReplyWait::PeerLeft);
        two.wait().await.unwrap();
        let three = b.submit(start()).await.unwrap();
        let third = rx.recv().await.unwrap();
        let new_id = first.ctx.peers().await.unwrap()[0].run;
        assert_ne!(id, new_id);
        assert!(
            first
                .ctx
                .send_message(id, MailKind::Question, "stale".into())
                .await
                .is_err()
        );
        assert!(
            outside
                .ctx
                .send_message(new_id, MailKind::Question, "not a member".into())
                .await
                .is_err()
        );
        let question = first
            .ctx
            .send_message(new_id, MailKind::Question, "new task".into())
            .await
            .unwrap();
        assert!(one.request_stop().await.unwrap());
        assert_eq!(question.wait().await, ReplyWait::Cancelled);
        assert_eq!(one.wait().await.unwrap().outcome, TurnOutcome::Stopped);
        third.done.send(()).unwrap();
        outside.done.send(()).unwrap();
        three.wait().await.unwrap();
        isolated.wait().await.unwrap();
        for s in [private, a, b] {
            s.close().await.unwrap();
        }
    })
    .await
    .unwrap();
}

fn compaction() -> ion_agent::CompactionPolicy {
    ion_agent::CompactionPolicy {
        enabled: false,
        summarizer: Some(ion_agent::ResolvedModel::new(
            Arc::new(ScriptedProvider::new([say("keep the task")])),
            model("script", "test"),
        )),
        ..Default::default()
    }
}

#[tokio::test]
async fn steering_follows_the_worker_across_compaction_without_messaging() {
    timeout(WAIT, async {
        let (hold, mut rx) = gate();
        let script = Arc::new(ScriptedProvider::new([
            pause(),
            pause(),
            calls(vec![call(
                "cut",
                "compact",
                json!({"continue_after_compaction":true}),
            )]),
            pause(),
            say("worker done"),
            say("parent done"),
        ]));
        let runtime = rt(script.clone())
            .compaction(compaction())
            .tools(vec![hold, Arc::new(ion_agent::CompactTool)])
            .build()
            .unwrap();
        let session = runtime.open_memory().await.unwrap();
        let run = session.submit(start()).await.unwrap();
        let parent = rx.recv().await.unwrap();
        let job = parent
            .ctx
            .delegate(
                ion_agent::ChildSession {
                    tools: Some(vec!["hold".into(), "compact".into()]),
                    ..ion_agent::ChildSession::new("review")
                },
                |_, _| ToolOutput::default(),
            )
            .await
            .unwrap();
        rx.recv().await.unwrap().done.send(()).unwrap();
        let continued = rx.recv().await.unwrap();
        let (_, status) = job.observe_with_status().unwrap().await.unwrap();
        assert_eq!(status.running_turn(), Some(ion_session::TurnId(2)));
        job.steer("check the schema".into()).await.unwrap();
        continued.done.send(()).unwrap();
        job.wait().await.unwrap();
        assert!(job.steer("too late".into()).await.is_err());
        parent.done.send(()).unwrap();
        run.wait().await.unwrap();
        assert_eq!(
            text_parts(&script.requests()[4], Role::User)
                .iter()
                .filter(|s| **s == "check the schema")
                .count(),
            1
        );
        assert_eq!(
            session
                .page(Seq(0), 64)
                .await
                .unwrap()
                .iter()
                .filter(|r| matches!(r.entry, Entry::AgentReport { .. }))
                .count(),
            1
        );
        session.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_reply_survives_compact_and_continue_and_membership_tracks_active_tools() {
    timeout(WAIT, async {
        let (hold, mut rx) = gate();
        let script = Arc::new(ScriptedProvider::new([
            pause(),
            pause(),
            calls(vec![call(
                "cut",
                "compact",
                json!({"continue_after_compaction":true}),
            )]),
            pause(),
            pause(),
            pause(),
            say("finished"),
            say("finished"),
        ]));
        let runtime = rt(script.clone())
            .compaction(compaction())
            .tools(vec![
                hold.clone(),
                Arc::new(MessageTool),
                Arc::new(ion_agent::CompactTool),
            ])
            .build()
            .unwrap()
            .with_agent_group(AgentGroup::default());
        let dir = tempdir().unwrap();
        let path = dir.path().join("asker.db");
        let a = runtime.open_new(&path).await.unwrap();
        let b = runtime.open_memory().await.unwrap();
        let one = a.submit(start()).await.unwrap();
        let first = rx.recv().await.unwrap();
        let two = b.submit(start()).await.unwrap();
        let peer = rx.recv().await.unwrap();
        let id = peer.ctx.peers().await.unwrap()[0].run;
        let question = first
            .ctx
            .send_message(
                first.ctx.peers().await.unwrap()[0].run,
                MailKind::Question,
                "which file?".into(),
            )
            .await
            .unwrap()
            .id;
        first.done.send(()).unwrap();
        let next = rx.recv().await.unwrap();
        assert_eq!(
            a.status_detail().await.unwrap().running_turn(),
            Some(ion_session::TurnId(2))
        );
        peer.ctx
            .send_message(id, MailKind::Reply { question }, "use lib.rs".into())
            .await
            .unwrap();
        a.stage_tools(ToolCatalog::new([hold.clone()]).unwrap());
        next.done.send(()).unwrap();
        let revoked = rx.recv().await.unwrap();
        assert!(peer.ctx.peers().await.unwrap().is_empty());
        assert!(
            peer.ctx
                .send_message(id, MailKind::Question, "no access".into())
                .await
                .is_err()
        );
        a.stage_tools(ToolCatalog::new([hold, Arc::new(MessageTool)]).unwrap());
        revoked.done.send(()).unwrap();
        let restored = rx.recv().await.unwrap();
        assert_eq!(peer.ctx.peers().await.unwrap()[0].run, id);
        restored.done.send(()).unwrap();
        one.wait().await.unwrap();
        peer.done.send(()).unwrap();
        two.wait().await.unwrap();
        assert!(text_parts(&script.requests()[4], Role::User).contains(&"use lib.rs"));
        a.close().await.unwrap();
        b.close().await.unwrap();
        let reopened = runtime.open_existing(path).await.unwrap();
        let entries = reopened.page(Seq(0), 100).await.unwrap();
        assert_eq!(
            entries
                .iter()
                .filter(|r| matches!(r.entry, Entry::AgentMessage { .. }))
                .count(),
            1
        );
        reopened.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelling_an_ask_preserves_confirmed_delivery() {
    timeout(WAIT, async {
        let (hold, mut rx) = gate();
        let worker = Arc::new(ScriptedProvider::new([
            calls(vec![call("q","message",json!({"action":"ask","to":"parent","message":"why?"}))]),
        ]));
        let tool = routed(worker, model("test", "child"));
        let script = Arc::new(ScriptedProvider::new([
            delegate(json!({"prompt":"ask","tools":["message"],"model":"test/child","background":true})),
            pause(),say("done")
        ]));
        let dir = tempdir().unwrap();
        let runtime = rt(script).tools(vec![hold, Arc::new(tool),Arc::new(MessageTool)]).build().unwrap();
        let session = runtime.open_new(dir.path().join("parent.db")).await.unwrap();
        let mut observer = session.observe();
        let run = session.submit(start()).await.unwrap();
        let gate = rx.recv().await.unwrap();
        loop {
            if let Some(ion_agent::Notice::Committed(rec)) = observer.recv().await
                && matches!(rec.entry,Entry::AgentMessage{..}) { break }
        }
        let child = session.delegations().pop().unwrap();
        child.request_stop();
        let outcome = child.wait().await.unwrap();
        gate.done.send(()).unwrap();
        run.wait().await.unwrap();
        session.close().await.unwrap();
        use ion_session::Journal;
        let records = ion_session::SqliteJournal::open_existing(outcome.journal.as_ref().unwrap()).unwrap().all_records().unwrap();
        assert!(records.iter().any(|r| matches!(&r.entry,Entry::ToolResult {
            status:ToolStatus::Ok,model_view,..} if model_view.contains("accepted") && model_view.contains("cancelled"))));
    }).await.unwrap();
}

#[tokio::test]
async fn full_mailbox_reserves_the_reply_and_does_not_fail_cleanup() {
    timeout(WAIT, async {
        let (hold, mut rx) = gate();
        let script = Arc::new(ScriptedProvider::new([
            pause(),
            pause(),
            say("done"),
            say("done"),
        ]));
        let rt = rt(script)
            .tools(vec![hold, Arc::new(MessageTool)])
            .build()
            .unwrap()
            .with_agent_group(AgentGroup::default());
        let a = rt.open_memory().await.unwrap();
        let b = rt.open_memory().await.unwrap();
        let one = a.submit(start()).await.unwrap();
        let first = rx.recv().await.unwrap();
        let two = b.submit(start()).await.unwrap();
        let second = rx.recv().await.unwrap();
        let peer = first.ctx.peers().await.unwrap()[0].run;
        let from = second.ctx.peers().await.unwrap()[0].run;
        let note = MailKind::Note { quiet: true };
        for _ in 0..126 {
            first
                .ctx
                .send_message(peer, note.clone(), "note".into())
                .await
                .unwrap();
        }
        let q = first
            .ctx
            .send_message(peer, MailKind::Question, "last?".into())
            .await
            .unwrap();
        assert!(matches!(
            first.ctx.send_message(peer, note, "full".into()).await,
            Err(ToolError::InvalidArgs(_))
        ));
        second
            .ctx
            .send_message(
                from,
                MailKind::Reply {
                    question: q.id.clone(),
                },
                "yes".into(),
            )
            .await
            .unwrap();
        assert_eq!(q.wait().await, ReplyWait::Answered);
        first.done.send(()).unwrap();
        second.done.send(()).unwrap();
        one.wait().await.unwrap();
        two.wait().await.unwrap();
        a.close().await.unwrap();
        b.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn foreground_child_cannot_wait_on_its_own_caller() {
    let script = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"review","tools":["message"]})),
        calls(vec![call(
            "q",
            "message",
            json!({"action":"ask","to":"parent","message":"decision?"}),
        )]),
        say("return instead"),
        say("finished"),
    ]));
    let runtime = rt(script.clone())
        .tools(vec![Arc::new(SubagentTool::new()), Arc::new(MessageTool)])
        .build()
        .unwrap();
    let session = runtime.open_memory().await.unwrap();
    timeout(WAIT, session.prompt("review"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        text_parts(&script.requests()[2], Role::Tool)
            .join("")
            .contains("foreground call")
    );
    assert!(
        !session
            .page(Seq(0), 64)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(r.entry, Entry::AgentMessage { .. }))
    );
    session.close().await.unwrap();
}
