use super::*;
use driver::{Host, Settings, Summary, SummaryResult};
use ion_ai::{ContentPart, Message, ModelContext, ModelId, ProviderId, Response, Role, ToolSpec};
use ion_session::{
    AppliedStep, Authority, Committed, ContextConfig, Effect, Event, Journal, MemJournal,
    ReplayPolicy, Seq, SessionId, ToolFingerprint, ToolStatus, TurnMachine, WallMs,
};
use ion_session::{AttemptId, CommitPlan, TurnId};
use serde_json::json;
use std::{
    cell::Cell,
    future::poll_fn,
    pin::pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

fn apply(journal: &mut MemJournal, event: Event) -> AppliedStep {
    let step = TurnMachine::step(&journal.head().unwrap(), None, event).unwrap();
    let Committed::Applied(applied) = step.commit_with(|p| journal.commit(p)).unwrap() else {
        panic!("expected fresh commit");
    };
    applied
}

fn local() -> Local {
    let mut journal = MemJournal::new(SessionId("local".into()));
    let model = ModelRef {
        provider: ProviderId("offline".into()),
        model: ModelId("script".into()),
    };
    let read = ToolSpec {
        name: "read".into(),
        description: "Read a file".into(),
        schema: json!({"type":"object"}),
    };
    let authority = Authority::new(
        model.clone(),
        vec![ToolFingerprint {
            name: read.name.clone(),
            schema_hash: read.schema_hash().unwrap(),
            replay: ReplayPolicy::Unsafe,
        }],
        [0; 32],
    );
    let input = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("Inspect".into())],
    };
    let start = apply(
        &mut journal,
        Event::Submit {
            key: None,
            input: input.clone(),
            authority,
            wall_ms: WallMs(1),
        },
    );
    let [Effect::CallModel { turn, attempt }] = start.effects[..] else {
        panic!("expected inference")
    };
    let head = journal.head().unwrap();
    let desired = ModelContext {
        source: ReplaySource {
            model,
            scope: None,
            api: None,
        },
        system: vec!["Inspect only".into()],
        tools: vec![read],
        disabled: vec![],
        nested: vec![],
        inline_tools: false,
        validated_tools: false,
        inline_settings: false,
        effort: None,
        max_output: 256,
    };
    let env = Timeline::default()
        .project(&head, &start.records, desired)
        .unwrap();
    let policy = ContextPolicy {
        context: &ContextConfig {
            max_input_bytes: 8192,
            reply_reserve_bytes: 512,
            keep_recent_turns: 1,
        },
        enabled: false,
        hints: false,
        context_window: None,
        input_tokens: None,
    };
    let (projection, prune) = env
        .project(
            &start.records,
            head.active.as_ref().unwrap(),
            &policy,
            Seq(0),
            None,
            &Hint::default(),
        )
        .unwrap();
    assert!(prune.is_none());
    assert_eq!(projection.req.messages, [input]);
    Local {
        journal,
        turn,
        attempt,
        projection: Some(projection),
        requests: Requests::default(),
        context: policy.context.clone(),
        lose_ack: false,
        result: None,
    }
}

#[test]
fn uncertain_context_commit_stops_before_delivery() {
    let mut host = local();
    host.lose_ack = true;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        pin!(driver::run(&mut host, None)).poll(&mut cx),
        Poll::Ready(Err(()))
    ));
    let records = host.journal.reopen().all_records().unwrap();
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::ModelContext { .. }
    ));
    assert!(host.result.is_none());
}

#[test]
fn local_preflight_binds_the_sent_tools_and_commits_only_authorized_calls() {
    let mut host = local();
    {
        let mut future = pin!(driver::run(&mut host, None));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }
    let (applied, room) = host.result.unwrap();
    let mut journal = host.journal;
    assert!(applied.records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { tool, status: ToolStatus::Error, .. } if tool == "edit")));
    let [Effect::RunTools { calls, .. }] = applied.effects.as_slice() else {
        panic!("expected one batch")
    };
    let mut batch = Batch::new(calls.clone(), Admission::Approved, room);
    let Dispatch::Run(group) = batch.next_group(false, |_| None).unwrap() else {
        panic!("expected read")
    };
    assert!(!batch.has_calls());
    let Ok([(call, args)]) = <[_; 1]>::try_from(group.calls) else {
        panic!("expected one call")
    };
    assert_eq!(call.tool, "read");
    assert_eq!(args, json!({"path":"a"}));
    let event = batch.room.observe(
        call,
        Observation {
            status: ToolStatus::Ok,
            model_view: "contents".into(),
            images: vec![],
            compact: None,
            artifact: None,
        },
        WallMs(3),
    );
    let next = apply(&mut journal, event);
    assert!(matches!(
        next.effects.as_slice(),
        [Effect::CallModel { .. }]
    ));
    assert!(journal.reopen().all_records().unwrap().iter().any(|r| matches!(&r.entry, Entry::ToolResult {tool, model_view, ..} if tool == "read" && model_view == "contents")));
}

struct Local {
    journal: MemJournal,
    turn: TurnId,
    attempt: AttemptId,
    projection: Option<Projection>,
    requests: Requests,
    context: ContextConfig,
    lose_ack: bool,
    result: Option<(AppliedStep, Room)>,
}

impl Host for Local {
    type Error = ();
    fn identity(&self) -> (TurnId, AttemptId) {
        (self.turn, self.attempt)
    }
    fn settings(&self) -> Settings<'_> {
        Settings {
            context: &self.context,
            cache: CacheRetention::default(),
            store: false,
            compact: false,
            hooks: false,
            max_steps: 2,
        }
    }
    fn requests(&mut self) -> &mut Requests {
        &mut self.requests
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn now(&self) -> WallMs {
        WallMs(2)
    }
    async fn activate(&mut self) -> Result<(), ()> {
        Ok(())
    }
    async fn project(&mut self) -> Result<Projection, ()> {
        Ok(self.projection.take().unwrap())
    }
    async fn prune(&mut self) -> Result<Option<Projection>, ()> {
        unreachable!()
    }
    async fn summarize(&mut self, _: Summary) -> Result<SummaryResult, ()> {
        unreachable!()
    }
    async fn steer(&mut self) -> Result<bool, ()> {
        unreachable!()
    }
    async fn check(&mut self, _: Request) -> Result<Result<Request, WireError>, ()> {
        unreachable!()
    }
    async fn clear_live(&mut self) -> Result<(), ()> {
        unreachable!()
    }
    async fn commit_context(&mut self, change: ion_ai::ContextChange) -> Result<(), ()> {
        self.journal
            .commit(CommitPlan {
                expected_rev: self.journal.head().unwrap().rev,
                entries: vec![Entry::ModelContext {
                    turn: self.turn,
                    attempt: self.attempt,
                    change: Some(Box::new(change)),
                }],
            })
            .unwrap();
        if self.lose_ack {
            return Err(());
        }
        Ok(())
    }
    async fn send(&mut self, req: Request) -> Result<Result<Model, WireError>, ()> {
        assert!(!self.lose_ack, "delivery after uncertain commit");
        let turn = self.turn;
        let sent = SentRequest::new(&req, None);
        let head = self.journal.head().unwrap();
        assert!(
            self.journal
                .all_records()
                .unwrap()
                .iter()
                .any(|r| matches!(r.entry, Entry::ModelContext { .. }))
        );
        let call = |name: &str| ContentPart::ToolCall {
            id: name.into(),
            name: name.into(),
            args: json!({"path":"./a"}),
            replay: None,
        };
        let response = Response {
            parts: vec![call("edit"), call("read")],
            stop: StopReason::ToolUse,
            usage: None,
            response_id: Some("raw".into()),
        };
        let approvals = Rc::new(Cell::new(0));
        let model = sent
            .prepare(
                response,
                turn,
                false,
                |_| false,
                |call| {
                    let approvals = approvals.clone();
                    async move {
                        assert_eq!(call.tool, "read");
                        poll_fn(|cx| {
                            if approvals.replace(1) == 0 {
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            } else {
                                Poll::Ready(())
                            }
                        })
                        .await;
                        Ok(json!({"path":"a"}))
                    }
                },
            )
            .await;
        assert_eq!(self.journal.head().unwrap(), head);
        assert!(model.as_ref().unwrap().response.response_id.is_none());
        Ok(model)
    }
    async fn advance(&mut self, event: Event, approved: Option<Room>) -> Result<(), ()> {
        self.result = Some((apply(&mut self.journal, event), approved.unwrap()));
        Ok(())
    }
}
