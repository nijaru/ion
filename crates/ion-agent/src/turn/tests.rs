use super::*;
use driver::{Attempt, Host, Ready, Review};
use ion_ai::{
    ContentPart, Message, ModelContext, ModelId, ProviderId, Response, Role, ToolSpec, WireError,
};
use ion_session::{
    AppliedStep, Authority, Committed, ContextConfig, Effect, Event, ExecutionId, Journal,
    JournalError, MemJournal, ReplayPolicy, Seq, SessionId, ToolFingerprint, ToolStatus,
    TurnMachine, WallMs,
};
use ion_session::{CommitPlan, TurnId};
use serde_json::json;
use std::{
    cell::Cell,
    future::poll_fn,
    pin::pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

fn apply(journal: &mut MemJournal, event: Event) -> Result<AppliedStep, JournalError> {
    let step = TurnMachine::step(&journal.head().unwrap(), None, event).unwrap();
    let Committed::Applied(applied) = step.commit_with(|p| journal.commit(p))? else {
        panic!("expected fresh commit");
    };
    Ok(applied)
}

struct Local {
    journal: MemJournal,
    desired: ModelContext,
    authority: Authority,
    file: String,
    executed: Vec<String>,
    trace: Vec<(Request, Response)>,
    pending: Rc<Cell<bool>>,
}

fn context() -> ContextConfig {
    ContextConfig {
        max_input_bytes: 8192,
        reply_reserve_bytes: 512,
        keep_recent_turns: 1,
    }
}

fn local(writable: bool) -> Local {
    let model = ModelRef {
        provider: ProviderId("offline".into()),
        model: ModelId("script".into()),
    };
    let tools: Vec<_> = ["check", "edit", "read"]
        .into_iter()
        .filter(|name| writable || *name != "edit")
        .map(|name| ToolSpec {
            name: name.into(),
            description: name.into(),
            schema: json!({"type":"object"}),
        })
        .collect();
    let authority = Authority::new(
        model.clone(),
        tools
            .iter()
            .map(|t| ToolFingerprint {
                name: t.name.clone(),
                schema_hash: t.schema_hash().unwrap(),
                replay: ReplayPolicy::Unsafe,
            })
            .collect(),
        [0; 32],
    );
    Local {
        journal: MemJournal::new(SessionId("local".into())),
        desired: ModelContext {
            source: ReplaySource {
                model,
                scope: None,
                api: None,
            },
            system: vec!["Fix the file".into()],
            tools,
            disabled: vec![],
            nested: vec![],
            inline_tools: false,
            validated_tools: false,
            inline_settings: false,
            effort: None,
            max_output: 256,
        },
        authority,
        file: "broken".into(),
        executed: vec![],
        trace: vec![],
        pending: Rc::new(Cell::new(true)),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Cut {
    AfterAdmission,
    AfterContext,
    BeforeIntent,
    LostIntentAck,
    AfterIntent,
    AfterEdit,
    AfterResult,
}

struct Activation<'a> {
    local: &'a mut Local,
    requests: Requests,
    ready: Option<Ready>,
    batch: Option<Batch>,
    cut: Option<Cut>,
    stop: Rc<Cell<Option<ExecutionId>>>,
    stopping: bool,
}

impl Local {
    fn activate(&mut self) -> Activation<'_> {
        Activation {
            local: self,
            requests: Requests::default(),
            ready: None,
            batch: None,
            cut: None,
            stop: Rc::default(),
            stopping: false,
        }
    }

    fn start(&mut self) -> Activation<'_> {
        let mut activation = self.activate();
        activation
            .commit(
                Event::Submit {
                    key: None,
                    input: Message {
                        role: Role::User,
                        parts: vec![ContentPart::Text("fix".into())],
                    },
                    authority: activation.local.authority.clone(),
                    wall_ms: WallMs(1),
                },
                None,
            )
            .unwrap();
        activation
    }
}

async fn yield_once() {
    let mut first = true;
    poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

impl Activation<'_> {
    async fn checkpoint(&mut self, at: Cut) -> Result<(), JournalError> {
        if self.cut != Some(at) {
            return Ok(());
        }
        self.cut = None;
        yield_once().await;
        if let Some(target) = self.stop.take() {
            let event = Event::StopRequested {
                target,
                wall_ms: self.now(),
            };
            let applied = apply(&mut self.local.journal, event)?;
            assert!(matches!(
                applied.effects.as_slice(),
                [Effect::CancelActive { .. }]
            ));
            self.stopping = true;
        }
        Ok(())
    }

    fn commit(&mut self, event: Event, room: Option<Room>) -> Result<(), JournalError> {
        let applied = apply(&mut self.local.journal, event)?;
        for rec in applied.records {
            self.requests.committed(&rec.entry);
        }
        let mut effects = applied.effects.into_iter();
        self.ready = effects.next().map(|effect| match effect {
            Effect::CallModel { turn, attempt } => Ready::Request(
                Attempt {
                    turn,
                    id: attempt,
                    context: context(),
                    window: None,
                    cache: CacheRetention::default(),
                    store: false,
                    compact: false,
                    hooks: false,
                    max_steps: 4,
                },
                None,
            ),
            Effect::RunTools { calls, .. } => {
                self.batch = Some(Batch::new(calls, Admission::Approved, room.unwrap()));
                Ready::Dispatch
            }
            _ => panic!("unexpected effect"),
        });
        assert!(effects.next().is_none());
        Ok(())
    }
}

impl Host for Activation<'_> {
    type Error = JournalError;
    async fn next(&mut self) -> Result<Option<Ready>, JournalError> {
        self.checkpoint(Cut::AfterAdmission).await?;
        if self.ready.is_none() && self.stopping {
            // Simulate a stop hook still joining after the durable turn end.
            assert!(self.local.journal.head()?.active.is_none());
            yield_once().await;
        }
        Ok(self.ready.take())
    }
    fn requests(&mut self) -> &mut Requests {
        &mut self.requests
    }
    fn cancelled(&self) -> bool {
        self.stopping
    }
    fn now(&self) -> WallMs {
        WallMs(2)
    }
    async fn project(&mut self) -> Result<Projection, JournalError> {
        let head = self.local.journal.head().unwrap();
        let records = self.local.journal.all_records().unwrap();
        let env = Timeline::default()
            .project(&head, &records, self.local.desired.clone())
            .unwrap();
        let policy = ContextPolicy {
            context: &context(),
            enabled: false,
            hints: false,
            context_window: None,
            input_tokens: None,
        };
        let (projection, prune) = env
            .project(
                &records,
                head.active.as_ref().unwrap(),
                &policy,
                Seq(0),
                None,
                &Hint::default(),
            )
            .unwrap();
        assert!(prune.is_none());
        Ok(projection)
    }
    async fn check(&mut self, _: Review) -> Result<Result<Review, WireError>, JournalError> {
        unreachable!()
    }
    async fn clear_live(&mut self, _: TurnId) -> Result<(), JournalError> {
        unreachable!()
    }
    async fn commit_context(
        &mut self,
        attempt: &Attempt,
        change: ion_ai::ContextChange,
    ) -> Result<(), JournalError> {
        self.local.journal.commit(CommitPlan {
            expected_rev: self.local.journal.head().unwrap().rev,
            entries: vec![Entry::ModelContext {
                turn: attempt.turn,
                attempt: attempt.id,
                change: Some(Box::new(change)),
            }],
        })?;
        self.checkpoint(Cut::AfterContext).await
    }
    async fn send(
        &mut self,
        req: Request,
        sent: SentRequest,
    ) -> Result<Result<Model, WireError>, JournalError> {
        let head = self.local.journal.head().unwrap();
        assert!(head.model_context.is_some());
        assert_eq!(req.tools, self.local.desired.tools);
        let results: Vec<_> = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|part| match part {
                ContentPart::ToolResult {
                    name,
                    text,
                    is_error,
                    ..
                } => Some((name.as_str(), text.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        let call = |name: &str, args| ContentPart::ToolCall {
            id: name.into(),
            name: name.into(),
            args,
            replay: None,
        };
        let (part, stop) = match results.as_slice() {
            [] => (call("read", json!({"path":"./a"})), StopReason::ToolUse),
            [("read", "broken", false)] => (
                call("edit", json!({"path":"a","old":"broken","new":"fixed"})),
                StopReason::ToolUse,
            ),
            [_, ("edit", "edited", false)] => {
                (call("check", json!({"path":"a"})), StopReason::ToolUse)
            }
            [_, _, ("check", "passed", false)] => {
                (ContentPart::Text("verified".into()), StopReason::EndTurn)
            }
            [_, ("edit", _, true)] => {
                (ContentPart::Text("cannot edit".into()), StopReason::EndTurn)
            }
            other => panic!("unexpected history {other:?}"),
        };
        let resp = Response {
            parts: vec![part],
            stop,
            usage: None,
            response_id: Some("raw".into()),
        };
        let pending = &self.local.pending;
        self.local.trace.push((req, resp.clone()));
        let model = sent
            .prepare(
                resp,
                false,
                |_| false,
                |mut call| {
                    let pending = pending.clone();
                    async move {
                        if pending.replace(false) {
                            yield_once().await;
                        }
                        if call.args["path"] == "./a" {
                            call.args["path"] = json!("a");
                        }
                        Ok(call.args)
                    }
                },
            )
            .await;
        assert_eq!(self.local.journal.head().unwrap(), head);
        Ok(model)
    }
    async fn advance(&mut self, event: Event, room: Option<Room>) -> Result<(), JournalError> {
        let intent = matches!(&event, Event::ModelDone { resp, .. } if resp.parts.iter()
            .any(|p| matches!(p, ContentPart::ToolCall { name, .. } if name == "edit")));
        let observed = matches!(&event, Event::ToolObserved { tool, .. } if tool == "edit");
        if intent {
            self.checkpoint(Cut::BeforeIntent).await?;
        }
        if intent && self.cut == Some(Cut::LostIntentAck) {
            self.local.journal.fail_next_uncertain();
        }
        self.commit(event, room)?;
        if intent {
            self.checkpoint(Cut::AfterIntent).await?;
        } else if observed {
            self.checkpoint(Cut::AfterResult).await?;
        }
        Ok(())
    }
    async fn dispatch(&mut self) -> Result<Option<Event>, JournalError> {
        let mut batch = self.batch.take().unwrap();
        let group = match batch.next_group(self.cancelled(), |_| None).unwrap() {
            Dispatch::Run(group) => group,
            Dispatch::Skip(call) => {
                assert!(call.admission == Admission::Approved);
                return Ok(Some(batch.room.observe(
                    call,
                    Observation {
                        status: ToolStatus::Skipped,
                        model_view: "stopped".into(),
                        images: vec![],
                        compact: None,
                        artifact: None,
                    },
                    self.now(),
                )));
            }
        };
        assert!(!batch.has_calls());
        let [(call, args)] = <[_; 1]>::try_from(group.calls).ok().unwrap();
        assert_eq!(args["path"], "a");
        self.local.executed.push(call.tool.clone());
        let model_view = match call.tool.as_str() {
            "read" => self.local.file.clone(),
            "edit" => {
                assert_eq!(self.local.file, args["old"]);
                self.local.file = args["new"].as_str().unwrap().into();
                self.checkpoint(Cut::AfterEdit).await?;
                "edited".into()
            }
            "check" => {
                assert_eq!(self.local.file, "fixed");
                "passed".into()
            }
            _ => panic!(),
        };
        let event = batch.room.observe(
            call,
            Observation {
                status: ToolStatus::Ok,
                model_view,
                images: vec![],
                compact: None,
                artifact: None,
            },
            self.now(),
        );
        self.ready = Some(Ready::Observed(Box::new(event)));
        Ok(None)
    }
}

#[test]
fn uncertain_context_commit_stops_before_delivery() {
    let mut host = local(true);
    let activation = host.start();
    activation.local.journal.fail_next_uncertain();
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        pin!(driver::run(activation)).poll(&mut cx),
        Poll::Ready(Err(JournalError::CommitUncertain(_)))
    ));
    let records = host.journal.reopen().all_records().unwrap();
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::ModelContext { .. }
    ));
    assert!(host.trace.is_empty());
    assert!(host.executed.is_empty());
}

#[test]
fn stop_joins_before_return_and_preserves_completed_edits() {
    for (cut, expected) in [
        (Cut::AfterAdmission, None),
        (Cut::AfterContext, None),
        (Cut::BeforeIntent, None),
        (Cut::AfterIntent, Some(ToolStatus::Skipped)),
        (Cut::AfterEdit, Some(ToolStatus::Ok)),
        (Cut::AfterResult, Some(ToolStatus::Ok)),
    ] {
        let mut local = local(true);
        local.pending.set(false);
        {
            let mut activation = local.start();
            let target = ExecutionId::current(&activation.local.journal.head().unwrap()).unwrap();
            let stop = activation.stop.clone();
            activation.cut = Some(cut);
            let mut driver = pin!(driver::run(activation));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            stop.set(Some(target));
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            assert!(stop.take().is_none());
            assert!(matches!(driver.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        }
        let records = local.journal.all_records().unwrap();
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnded {
                outcome: ion_session::TurnOutcome::Stopped,
                ..
            }
        ));
        assert_eq!(
            local.trace.len(),
            if matches!(cut, Cut::AfterAdmission | Cut::AfterContext) {
                0
            } else {
                2
            }
        );
        assert_eq!(
            local.file,
            if expected == Some(ToolStatus::Ok) {
                "fixed"
            } else {
                "broken"
            }
        );
        assert_eq!(
            records.iter().find_map(|r| match &r.entry {
                Entry::ToolResult { tool, status, .. } if tool == "edit" => Some(status),
                _ => None,
            }),
            expected.as_ref()
        );
    }
}

#[test]
fn dropped_activation_recovers_only_committed_work() {
    use ion_session::MachineError;
    for cut in [
        Cut::AfterAdmission,
        Cut::AfterContext,
        Cut::BeforeIntent,
        Cut::LostIntentAck,
        Cut::AfterIntent,
        Cut::AfterEdit,
        Cut::AfterResult,
    ] {
        let mut local = local(true);
        local.pending.set(false);
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut activation = local.start();
            activation.cut = Some(cut);
            let mut driver = pin!(driver::run(activation));
            let result = driver.as_mut().poll(&mut cx);
            if cut == Cut::LostIntentAck {
                assert!(matches!(
                    result,
                    Poll::Ready(Err(JournalError::CommitUncertain(_)))
                ));
            } else {
                assert!(result.is_pending());
            }
        }
        local.journal = local.journal.reopen();
        let edited = matches!(cut, Cut::AfterEdit | Cut::AfterResult);
        assert_eq!(local.file, if edited { "fixed" } else { "broken" });
        let target = ExecutionId::current(&local.journal.head().unwrap()).unwrap();
        let resume = Event::Resume {
            target: target.clone(),
            authority: local.authority.clone(),
            wall_ms: WallMs(2),
        };
        let mut next = local.activate();
        next.commit(resume, None).unwrap();
        let head = next.local.journal.head().unwrap();
        assert_eq!(target.check(&head), Err(MachineError::StaleGeneration));
        assert!(matches!(
            pin!(driver::run(next)).poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        let unknown = matches!(cut, Cut::LostIntentAck | Cut::AfterIntent | Cut::AfterEdit);
        let records = local.journal.all_records().unwrap();
        let statuses: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::ToolResult { tool, status, .. } if tool == "edit" => Some(status),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            [if unknown {
                &ToolStatus::Unknown
            } else {
                &ToolStatus::Ok
            }]
        );
        assert_eq!(
            local.executed.iter().filter(|t| *t == "edit").count(),
            usize::from(!matches!(cut, Cut::AfterIntent | Cut::LostIntentAck))
        );
        assert!(local.journal.head().unwrap().active.is_none());
    }
}

fn run_local(writable: bool) -> Local {
    let mut host = local(writable);
    {
        let mut future = pin!(driver::run(host.start()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }
    host
}

#[test]
fn local_driver_checks_the_changed_file_and_respects_missing_authority() {
    for writable in [true, false] {
        let host = run_local(writable);
        let records = host.journal.reopen().all_records().unwrap();
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnded {
                outcome: ion_session::TurnOutcome::Completed,
                ..
            }
        ));
        let first = records
            .iter()
            .find(|r| matches!(r.entry, Entry::AssistantCommitted { .. }))
            .unwrap();
        assert!(matches!(
            first.entry,
            Entry::AssistantCommitted {
                response_id: None,
                ..
            }
        ));
        if writable {
            assert_eq!(host.executed, ["read", "edit", "check"]);
            assert_eq!(host.file, "fixed");
            assert!(records.iter().any(|r|matches!(&r.entry,Entry::ToolResult {tool,model_view,..} if tool=="check" && model_view=="passed")));
        } else {
            assert_eq!(host.executed, ["read"]);
            assert_eq!(host.file, "broken");
            assert!(records.iter().any(|r|matches!(&r.entry,Entry::ToolResult {tool,status:ToolStatus::Error,..} if tool=="edit")));
        }
    }
}

#[cfg(feature = "native")]
#[tokio::test]
async fn native_session_matches_local_requests_and_tool_evidence() {
    use std::sync::Arc;
    struct FileTool(ToolSpec, std::path::PathBuf);
    impl crate::Tool for FileTool {
        fn spec(&self) -> ToolSpec {
            self.0.clone()
        }
        fn prepare_args(&self, args: &mut serde_json::Value) {
            if args["path"] == "./a" {
                args["path"] = json!("a");
            }
        }
        fn execute(&self, args: serde_json::Value, _: crate::ToolContext) -> crate::ToolFuture<'_> {
            Box::pin(async move {
                assert_eq!(args["path"], "a");
                let content = std::fs::read_to_string(&self.1).unwrap();
                let model_view = match self.0.name.as_str() {
                    "read" => content,
                    "edit" => {
                        assert_eq!(content, args["old"]);
                        std::fs::write(&self.1, args["new"].as_str().unwrap()).unwrap();
                        "edited".into()
                    }
                    "check" => {
                        assert_eq!(content, "fixed");
                        "passed".into()
                    }
                    _ => panic!(),
                };
                Ok(crate::ToolOutput {
                    model_view,
                    ..Default::default()
                })
            })
        }
    }
    for writable in [true, false] {
        let local = run_local(writable);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "broken").unwrap();
        let script = Arc::new(crate::ScriptedProvider::new(
            local.trace.iter().map(|(_, resp)| resp.clone()),
        ));
        let tools = local
            .desired
            .tools
            .iter()
            .map(|spec| Arc::new(FileTool(spec.clone(), file.clone())) as Arc<dyn crate::Tool>)
            .collect();
        let session = crate::Runtime::builder(script.clone(), local.desired.source.model.clone())
            .system(local.desired.system)
            .max_output(256)
            .context(context())
            .tools(tools)
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        let end = session.prompt("fix").await.unwrap();
        assert_eq!(end.outcome, ion_session::TurnOutcome::Completed);
        let records = session.page(Seq(0), 128).await.unwrap();
        session.close().await.unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), local.file);
        let native = script.requests();
        assert_eq!(native.len(), local.trace.len());
        for (req, (expected, _)) in native.iter().zip(local.trace) {
            assert_eq!(req.messages, expected.messages);
            assert_eq!(req.tools, expected.tools);
            assert_eq!(req.system, expected.system);
        }
        let evidence = |records: Vec<ion_session::Record>| {
            records
                .into_iter()
                .filter_map(|r| match r.entry {
                    Entry::ToolResult {
                        tool,
                        status,
                        model_view,
                        ..
                    } => Some((tool, status, model_view)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            evidence(records),
            evidence(local.journal.reopen().all_records().unwrap())
        );
    }
}
