use super::*;
use driver::{Attempt, AttemptConfig, Host};
use ion_ai::{
    ContentPart, Message, ModelContext, ModelId, ProviderId, Response, Role, ToolSpec, WireError,
};
use ion_session::{
    Authority, ContextConfig, Event, ExecutionId, Journal, JournalError, MemJournal, ReplayPolicy,
    Seq, SessionId, ToolFingerprint, ToolStatus, TurnId, TurnMachine, WallMs,
};
use owner::{Disposition, Update};
use serde_json::json;
use std::{
    cell::Cell,
    future::poll_fn,
    pin::pin,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll, Waker},
};

struct Local {
    journal: MemJournal,
    release: Option<lifecycle::Release>,
    settled: Vec<lifecycle::TurnSummary>,
    summaries: Vec<String>,
    desired: ModelContext,
    authority: Authority,
    file: String,
    executed: Vec<String>,
    admissions: Vec<Admission>,
    approvals: Vec<Arc<ion_ai::Request>>,
    sends: Vec<Arc<Request>>,
    trace: Vec<(Arc<Request>, Response)>,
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
    local_with_tools(
        ["check", "edit", "read"]
            .into_iter()
            .filter(|name| writable || *name != "edit"),
    )
}

fn local_with_tools(names: impl IntoIterator<Item = &'static str>) -> Local {
    let model = ModelRef {
        provider: ProviderId("offline".into()),
        model: ModelId("script".into()),
    };
    let tools: Vec<_> = names
        .into_iter()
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
                implementation_hash: [0; 32],
                replay: ReplayPolicy::Unsafe,
            })
            .collect(),
        [0; 32],
    );
    Local {
        release: None,
        settled: vec![],
        summaries: vec![],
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
        admissions: vec![],
        approvals: vec![],
        sends: vec![],
        trace: vec![],
        pending: Rc::new(Cell::new(true)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cut {
    AfterAdmission,
    DuringApproval,
    Backoff,
    LostSteeringAck,
    AfterContext,
    BeforeIntent,
    LostIntentAck,
    LostResultAck,
    LostEndAck,
    AfterIntent,
    AfterEdit,
    AfterEstimate,
    BetweenGroups,
    AfterResult,
}

struct Activation<'a> {
    local: &'a mut Local,
    foreign: Option<Model>,
    owner: owner::Owner,
    cleanup_failed: bool,
    completed: Vec<Completion>,
    foreign_completion: Option<Completion>,
    cut: Option<Cut>,
    stop: Rc<Cell<bool>>,
    stopping: bool,
}

impl Local {
    fn activate(&mut self) -> Activation<'_> {
        let mut output = lifecycle::Output::default();
        for record in self.journal.all_records().unwrap() {
            output.push(&record);
        }
        Activation {
            local: self,
            foreign: None,
            owner: owner::Owner::recovered(output),
            cleanup_failed: false,
            completed: vec![],
            foreign_completion: None,
            cut: None,
            stop: Rc::default(),
            stopping: false,
        }
    }

    fn submit(&self, key: Option<ion_session::RequestKey>) -> Event {
        Event::Submit {
            key,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("fix".into())],
            },
            authority: self.authority.clone(),
            wall_ms: WallMs(1),
        }
    }

    fn retry(&mut self) {
        let key = ion_session::RequestKey("fix".into());
        let receipt = self.journal.lookup_key(&key).unwrap().unwrap();
        assert_eq!(receipt.turn, TurnId(1));
        assert_eq!(receipt.key, key);
        assert_eq!(receipt.ended, Some(ion_session::TurnOutcome::Completed));
        let head = self.journal.head().unwrap();
        let event = self.submit(Some(key));
        let activation = self.activate();
        let (turn, step) = activation
            .owner
            .admit(&head, Some(&receipt), event, false, false, || panic!())
            .unwrap();
        assert_eq!(turn, receipt.turn);
        assert!(matches!(step, ion_session::Step::Existing(r) if r == receipt));
    }

    fn start(&mut self) -> Activation<'_> {
        self.start_with(None)
    }

    fn start_with(&mut self, key: Option<ion_session::RequestKey>) -> Activation<'_> {
        let event = self.submit(key);
        let mut activation = self.activate();
        let head = activation.local.journal.head().unwrap();
        let (_, step) = activation
            .owner
            .admit(&head, None, event, false, false, || true)
            .unwrap();
        activation.commit(step).unwrap();
        activation
    }
}

#[test]
fn only_fresh_admission_installs_and_checks_for_stop_after_commit() {
    use ion_session::{RequestKey, Step};
    let mut local = local(true);
    let key = RequestKey("submit".into());
    let event = Event::Submit {
        key: Some(key.clone()),
        input: Message {
            role: Role::User,
            parts: vec![ContentPart::Text("fix".into())],
        },
        authority: local.authority.clone(),
        wall_ms: WallMs(1),
    };
    let mut host = local.activate();
    let head = host.local.journal.head().unwrap();
    assert!(matches!(
        host.owner
            .admit(&head, None, event.clone(), true, false, || panic!()),
        Err(owner::Refusal::Cancelled)
    ));
    assert!(matches!(
        host.owner
            .admit(&head, None, event.clone(), false, false, || false),
        Err(owner::Refusal::NoModel)
    ));
    let (_, step) = host
        .owner
        .admit(&head, None, event.clone(), false, false, || true)
        .unwrap();
    let out = step
        .commit_sync(|plan| host.local.journal.commit(plan))
        .unwrap();
    assert_eq!(host.install(out.into(), true), Disposition::Applied(()));
    assert!(host.stopping);
    assert!(host.owner.ready());

    let receipt = host.local.journal.lookup_key(&key).unwrap().unwrap();
    let head = host.local.journal.head().unwrap();
    let (_, retry) = host
        .owner
        .admit(&head, Some(&receipt), event, true, true, || {
            panic!("duplicate checked capacity")
        })
        .unwrap();
    for (step, expected) in [
        (retry, Disposition::Existing(receipt)),
        (Step::Noop, Disposition::Noop),
    ] {
        let out = step
            .commit_sync::<JournalError>(|_| panic!("unexpected write"))
            .unwrap();
        host.stopping = false;
        let existing = host.install(out.into(), true);
        assert!(!host.stopping);
        assert_eq!(existing, expected);
        assert!(host.owner.ready());
    }
    assert!(matches!(
        host.owner.take(),
        Some(owner::Pending::Request(..))
    ));
    assert!(!host.owner.ready());
}

#[test]
fn passive_custody_blocks_fresh_controls_but_not_keyed_steering_retries() {
    use ion_session::{RequestKey, Step};
    let mut local = local(true);
    let mut host = local.start();
    let head = host.local.journal.head().unwrap();
    let target = ExecutionId::current(&head).unwrap();
    let key = RequestKey("correction".into());
    let steer = Event::Steer {
        turn: target.turn,
        key: Some(key.clone()),
        input: Message {
            role: Role::User,
            parts: vec![ContentPart::Text("instead".into())],
        },
        wall_ms: WallMs(2),
    };
    let (_, step) = host
        .owner
        .admit(&head, None, steer.clone(), false, false, || panic!())
        .unwrap();
    host.commit(step).unwrap();
    let head = host.local.journal.head().unwrap();
    let receipt = host.local.journal.lookup_key(&key).unwrap().unwrap();
    let passive = owner::Owner::default();
    assert!(passive.passive(&head).is_some());
    assert!(host.owner.passive(&head).is_none());
    assert!(matches!(
        passive.admit(&head, None, steer.clone(), false, false, || panic!()),
        Err(owner::Refusal::Passive(_))
    ));
    assert!(
        matches!(passive.admit(&head, Some(&receipt), steer, true, false, || panic!()), Ok((_, Step::Existing(existing))) if existing == receipt)
    );
    assert!(matches!(
        passive.stop(&head, None::<()>, false, || panic!()),
        Err(owner::Refusal::Passive(_))
    ));
    assert!(matches!(
        passive.stop(&head, Some(()), false, || panic!()),
        Ok(owner::Stop::Auxiliary(()))
    ));
    assert!(matches!(
        passive.recovery(&head, target.clone(), true, true, || panic!()),
        Err(owner::Refusal::RecoveryCancelled)
    ));
    assert!(matches!(
        passive.recovery(&head, target.clone(), false, true, || panic!()),
        Err(owner::Refusal::Restoring)
    ));
    assert!(matches!(
        passive.recovery(&head, target, false, false, || false),
        Err(owner::Refusal::PausedModelUnavailable)
    ));
}

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        parts: vec![ContentPart::Text(text.into())],
    }
}

#[test]
fn steering_during_approval_requires_ack_and_fresh_review_before_delivery() {
    for cut in [Cut::DuringApproval, Cut::LostSteeringAck] {
        let mut local = local_with_tools([]);
        {
            let mut host = local.start();
            host.cut = Some(cut);
            let mut run = pin!(driver::run(host));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(run.as_mut().poll(&mut cx).is_pending());
            let result = run.as_mut().poll(&mut cx);
            if cut == Cut::LostSteeringAck {
                assert!(matches!(
                    result,
                    Poll::Ready(Err(JournalError::CommitUncertain(_)))
                ));
            } else {
                assert!(matches!(result, Poll::Ready(Ok(()))));
            }
        }
        if cut == Cut::LostSteeringAck {
            assert_eq!(local.journal.all_records(), Err(JournalError::Fenced));
            local.journal = local.journal.reopen();
        }
        let records = local.journal.all_records().unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r.entry, Entry::SteeringApplied { .. }))
                .count(),
            1
        );
        let approvals: Vec<_> = local
            .approvals
            .iter()
            .map(|req| req.messages.clone())
            .collect();
        let first = vec![user("fix")];
        if cut == Cut::LostSteeringAck {
            assert_eq!(approvals, [first]);
            assert!(local.sends.is_empty());
            assert!(local.trace.is_empty());
        } else {
            let updated = vec![user("fix"), user("instead")];
            assert_eq!(approvals, [first, updated.clone()]);
            assert_eq!(local.trace.len(), 1);
            assert_eq!(local.trace[0].0.messages, updated);
        }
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
    fn resume(&mut self, target: ExecutionId) {
        let head = self.local.journal.head().unwrap();
        let plan = self
            .owner
            .recovery(&head, target, false, false, || true)
            .unwrap()
            .unwrap();
        let (_, step) = plan
            .step(
                || Ok::<_, ion_session::MachineError>(self.local.authority.clone()),
                WallMs(2),
            )
            .unwrap();
        self.commit(step).unwrap();
    }

    async fn checkpoint(&mut self, at: Cut) -> Result<(), JournalError> {
        if self.cut != Some(at) {
            return Ok(());
        }
        self.cut = None;
        yield_once().await;
        self.observe_stop()
    }

    fn observe_stop(&mut self) -> Result<(), JournalError> {
        if self.stop.take() {
            let head = self.local.journal.head()?;
            let owner::Stop::Record(step) = self
                .owner
                .stop(&head, None::<()>, false, || self.now())
                .unwrap()
            else {
                panic!("expected active execution")
            };
            self.commit(step)?;
            assert!(self.stopping);
        }
        Ok(())
    }

    fn commit(&mut self, step: ion_session::Step) -> Result<(), JournalError> {
        let out = step.commit_sync(|plan| self.local.journal.commit(plan))?;
        self.install(out.into(), false);
        Ok(())
    }

    fn install(
        &mut self,
        out: owner::Prepared<ion_session::Committed>,
        cancelled: bool,
    ) -> Disposition {
        let installed = match self.owner.install(out, cancelled) {
            owner::Installation::Applied(installed) => installed,
            owner::Installation::Existing(receipt) => return Disposition::Existing(receipt),
            owner::Installation::Noop => return Disposition::Noop,
        };
        for change in installed.changes {
            if let lifecycle::Change::End(summary)
            | lifecycle::Change::Continue { ended: summary, .. } = change
            {
                self.local.settled.push(summary);
            }
        }
        self.stopping |= installed.stop;
        match installed.signal {
            Some(owner::Signal::Cancel(_)) => self.stopping = true,
            Some(owner::Signal::Compact(_)) => panic!("unexpected compaction"),
            None => {}
        }
        Disposition::Applied(())
    }

    fn take_attempt(&mut self) -> Attempt {
        let Some(owner::Pending::Request(turn, id, _)) = self.owner.take() else {
            panic!("expected model request")
        };
        Attempt {
            turn,
            id,
            config: self.attempt_config(turn).unwrap(),
        }
    }
}

fn scripted_response(req: &Request) -> Response {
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
        [] if req.tools.is_empty() => (ContentPart::Text("done".into()), StopReason::EndTurn),
        [] if req.tools.iter().any(|tool| tool.name == "compact") => (
            call(
                "compact",
                json!(ion_session::CompactRequest {
                    instructions: Some("Keep evidence.".into()),
                    continue_after_compaction: true
                }),
            ),
            StopReason::ToolUse,
        ),
        [("compact", "scheduled", false)] => {
            (ContentPart::Text("resumed".into()), StopReason::EndTurn)
        }
        [] => (call("read", json!({"path":"./a"})), StopReason::ToolUse),
        [("read", "broken", false)] => (
            call("edit", json!({"path":"a","old":"broken","new":"fixed"})),
            StopReason::ToolUse,
        ),
        [_, ("edit", "edited", false)] => (call("check", json!({"path":"a"})), StopReason::ToolUse),
        [_, _, ("check", "passed", false)] => {
            (ContentPart::Text("verified".into()), StopReason::EndTurn)
        }
        [_, ("edit", _, true)] => (ContentPart::Text("cannot edit".into()), StopReason::EndTurn),
        other => panic!("unexpected history {other:?}"),
    };
    let mut parts = vec![part];
    if matches!(&parts[0], ContentPart::ToolCall { name, .. } if name == "compact")
        && req.tools.iter().any(|tool| tool.name == "edit")
    {
        parts.push(call(
            "edit",
            json!({"path":"a","old":"broken","new":"fixed"}),
        ));
    }
    Response {
        parts,
        stop,
        usage: Some(ion_ai::Usage {
            output: 1,
            ..Default::default()
        }),
        response_id: Some("raw".into()),
    }
}

#[test]
fn backoff_preserves_approval_and_checks_stop_after_a_successful_wait() {
    for cancel in [false, true] {
        let mut local = local_with_tools([]);
        {
            let mut host = local.start();
            host.cut = Some(Cut::Backoff);
            let stop = host.stop.clone();
            let mut run = pin!(driver::run(host));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(run.as_mut().poll(&mut cx).is_pending()); // approval
            assert!(run.as_mut().poll(&mut cx).is_pending()); // backoff
            stop.set(cancel);
            if cancel {
                assert!(run.as_mut().poll(&mut cx).is_pending()); // cleanup
            }
            assert!(matches!(run.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        }
        assert_eq!(local.approvals.len(), 2);
        assert!(Arc::ptr_eq(&local.sends[0], &local.approvals[1]));
        assert_eq!(local.sends.len(), if cancel { 1 } else { 2 });
        assert_eq!(local.trace.len(), usize::from(!cancel));
        if !cancel {
            assert!(Arc::ptr_eq(&local.sends[0], &local.sends[1]));
        }
    }
}

impl Host for Activation<'_> {
    type Error = JournalError;

    fn attempt_config(&self, _turn: TurnId) -> Result<AttemptConfig, JournalError> {
        Ok(AttemptConfig {
            retry: RetryPolicy {
                max_retries: 1,
                ..Default::default()
            },
            window: None,
            cache: CacheRetention::default(),
            store: false,
            compact: false,
            hooks: matches!(
                self.cut,
                Some(Cut::DuringApproval | Cut::LostSteeringAck | Cut::Backoff)
            ),
        })
    }
    async fn estimate(&mut self) -> Result<Room, JournalError> {
        Ok(Room::new(VIEW_LIMIT))
    }
    async fn wait(&mut self) -> Result<(), JournalError> {
        self.checkpoint(Cut::AfterAdmission).await?;
        if !self.owner.ready() {
            use lifecycle::Join;
            assert!(self.local.journal.head()?.active.is_none());
            let runs = &mut self.owner.lifecycle;
            assert_eq!(runs.idle(Join::Pending), None);
            if self.stopping {
                // The stop hook is still joining after the durable turn end.
                yield_once().await;
            }
            let join = if self.cleanup_failed {
                Join::CleanupFailed
            } else {
                Join::Clean
            };
            let release = runs.idle(join).unwrap();
            if self.stopping {
                assert!(!release.allow_follow_ups);
            }
            self.local.release = Some(release);
            assert_eq!(runs.idle(Join::Clean), None);
        }
        Ok(())
    }
    fn owner(&mut self) -> &mut owner::Owner {
        &mut self.owner
    }
    fn cancelled(&self) -> bool {
        self.stopping
    }
    fn now(&self) -> WallMs {
        WallMs(2)
    }
    async fn summarize(
        &mut self,
        mode: driver::Summary,
    ) -> Result<driver::SummaryResult, JournalError> {
        let driver::Summary::BeforeModel(Some(instructions)) = mode else {
            panic!("unexpected summary")
        };
        self.local.summaries.push(instructions);
        Ok(driver::SummaryResult::Skipped)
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
            reserve_tokens: 0,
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
    async fn check(
        &mut self,
        req: Arc<ion_ai::Request>,
    ) -> Result<Result<(), WireError>, JournalError> {
        self.local.approvals.push(req);
        if self.local.approvals.len() == 1 {
            yield_once().await;
            let head = self.local.journal.head()?;
            let steer = Event::Steer {
                turn: ExecutionId::current(&head).unwrap().turn,
                key: None,
                input: user("instead"),
                wall_ms: self.now(),
            };
            let (_, step) = self
                .owner
                .admit(&head, None, steer, false, false, || panic!())
                .unwrap();
            self.commit(step)?;
        }
        Ok(Ok(()))
    }
    async fn clear_live(&mut self, _: TurnId) -> Result<(), JournalError> {
        unreachable!()
    }
    async fn send(
        &mut self,
        delivery: driver::Delivery,
    ) -> Result<Result<Model, WireError>, JournalError> {
        let head = self.local.journal.head().unwrap();
        assert!(head.model_context.is_some());
        if let Some(reply) = self.foreign.take() {
            assert_eq!(
                (reply.origin.turn, reply.origin.attempt),
                (delivery.turn(), delivery.origin().attempt)
            );
            return Ok(Ok(reply));
        }
        let transient = self.cut == Some(Cut::Backoff);
        let stop = &self.stop;
        let local = &mut self.local;
        let pending = local.pending.clone();
        let model = delivery
            .execute(
                |req| {
                    assert_eq!(req.tools, local.desired.tools);
                    local.sends.push(req.clone());
                    std::future::ready(if transient && local.sends.len() == 1 {
                        Err(WireError::Transport("offline".into()))
                    } else {
                        let resp = scripted_response(&req);
                        local.trace.push((req, resp.clone()));
                        Ok(resp)
                    })
                },
                |progress| async move {
                    assert_eq!((progress.number, progress.limit), (1, 1));
                    yield_once().await;
                    Ok(())
                },
                || stop.get(),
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
        if transient {
            self.observe_stop()?;
        }
        Ok(model)
    }
    async fn advance(&mut self, update: Update) -> Result<Disposition, JournalError> {
        let context = matches!(update, Update::RecordModelContext { .. });
        let intent = matches!(&update, Update::Model { model, .. } if model.response.parts.iter()
            .any(|p| matches!(p, ContentPart::ToolCall { name, .. } if name == "edit")));
        let observed = matches!(&update, Update::Event(Event::ToolObserved { tool, .. }) if tool == "edit" || (tool == "preview" && self.completed.is_empty()));
        if intent {
            self.checkpoint(Cut::BeforeIntent).await?;
        }
        if (intent && self.cut == Some(Cut::LostIntentAck))
            || (observed && self.cut == Some(Cut::LostResultAck))
        {
            self.local.journal.fail_next_uncertain();
        }
        let out = update
            .step(&self.local.journal.head()?)
            .unwrap()
            .commit(|plan| {
                if plan.entries.iter().any(|e| {
                    matches!(
                        (self.cut, e),
                        (Some(Cut::LostEndAck), Entry::TurnEnded { .. })
                            | (Some(Cut::LostSteeringAck), Entry::SteeringApplied { .. })
                    )
                }) {
                    self.local.journal.fail_next_uncertain();
                }
                self.local.journal.commit(plan)
            })?;
        let disposition = self.install(out, false);
        if context {
            self.checkpoint(Cut::AfterContext).await?;
        } else if intent {
            self.checkpoint(Cut::AfterIntent).await?;
        } else if observed {
            self.checkpoint(Cut::AfterResult).await?;
        }
        Ok(disposition)
    }
    async fn service_controls(&mut self) -> Result<(), JournalError> {
        let cut = if self.local.executed.is_empty() {
            Cut::AfterEstimate
        } else {
            Cut::BetweenGroups
        };
        self.checkpoint(cut).await
    }
    fn parallel_group(&self, tool: &str) -> Option<&'static str> {
        (tool == "preview").then_some("preview")
    }
    async fn launch(&mut self, group: Group) -> Result<(), JournalError> {
        assert!(!self.cancelled());
        if group.calls.len() > 1 {
            assert_eq!(group.budget, VIEW_LIMIT / 2);
            for call in group.calls {
                // LIFO completion: the oversized image leaves most of its
                // share unused, but the first call must not borrow that space.
                let size = if call.info().call_id == "second" {
                    group.budget
                } else {
                    4
                };
                self.completed.push(call.complete(Observation {
                    evidence: Default::default(),
                    status: ToolStatus::Ok,
                    model_view: "é".repeat(VIEW_LIMIT),
                    truncated: false,
                    images: vec![ion_ai::ImageData {
                        media_type: "image/png".into(),
                        data_b64: "A".repeat(size),
                    }],
                    compact: None,
                    scratch: None,
                    artifact: None,
                }));
            }
            return Ok(());
        }
        let [job] = <[_; 1]>::try_from(group.calls).ok().unwrap();
        let call = job.info();
        let args = job.args();
        let compact = if call.tool == "compact" {
            Some(serde_json::from_value(args.clone()).unwrap())
        } else {
            assert_eq!(args["path"], "a");
            None
        };
        self.local.admissions.push(call.admission);
        self.local.executed.push(call.tool.clone());
        let model_view = match call.tool.as_str() {
            "compact" => "scheduled".into(),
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
        self.completed.push(job.complete(Observation {
            evidence: Default::default(),
            status: ToolStatus::Ok,
            model_view,
            truncated: false,
            images: vec![],
            compact,
            scratch: None,
            artifact: None,
        }));
        Ok(())
    }
    async fn complete(&mut self) -> Result<Completion, JournalError> {
        Ok(self
            .foreign_completion
            .take()
            .or_else(|| self.completed.pop())
            .unwrap())
    }
}

fn record_pair(activation: &mut Activation<'_>, tool: &str) {
    let attempt = activation.take_attempt();
    let parts = ["first", "second"].map(|id| ContentPart::ToolCall {
        id: id.into(),
        name: tool.into(),
        args: json!({"path":"a"}),
        replay: None,
    });
    let event = Event::ModelDone {
        turn: attempt.turn,
        attempt: attempt.id,
        rejected: vec![],
        wall_ms: WallMs(2),
        resp: Response {
            parts: parts.into(),
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        },
    };
    let step = TurnMachine::step(&activation.local.journal.head().unwrap(), None, event).unwrap();
    activation.commit(step).unwrap();
}

#[test]
fn tool_room_uses_the_same_window_as_preflight() {
    let cfg = context();
    let bytes = cfg.max_input_bytes + 1;
    let mut policy = ContextPolicy {
        context: &cfg,
        enabled: true,
        hints: false,
        context_window: None,
        reserve_tokens: 16_384,
    };
    assert!(policy.budget(bytes, None).over_limit);
    policy.context_window = Some(272_000);
    let budget = policy.budget(bytes, Some(74_817));
    assert!(!budget.over_limit);
    let room = budget.tool_room;
    let mut view = "command output".to_owned();
    let mut status = ToolStatus::Ok;
    let mut truncated = false;
    room.admit(&mut status, &mut view, &mut truncated, &mut vec![]);
    assert!(!truncated);
    assert_eq!(view, "command output");
}

#[test]
fn checkpoint_and_preflight_share_small_window_and_reserve_limits() {
    let cfg = context();
    let mut policy = ContextPolicy {
        context: &cfg,
        enabled: true,
        hints: false,
        context_window: Some(1024),
        reserve_tokens: 16_384,
    };
    for (reserve, tokens) in [(16_384, 768), (100, 924), (0, 1024)] {
        policy.reserve_tokens = reserve;
        let limit = policy.checkpoint_bytes(None);
        assert_eq!(limit, ion_session::context::bytes_for_tokens(tokens));
        assert!(!policy.budget(limit, None).over_limit);
        assert!(policy.budget(limit + 1, None).over_limit);
    }
    policy.context_window = None;
    assert_eq!(policy.checkpoint_bytes(None), cfg.input_bytes());
    assert_eq!(
        policy.checkpoint_bytes(Some(ion_session::context::RetryBudget {
            attempt: ion_session::AttemptId(1),
            original_bytes: 1000,
        })),
        999
    );
}

#[test]
fn batch_can_borrow_only_a_small_receipt_from_the_reply_reserve() {
    let cfg = context();
    let policy = ContextPolicy {
        context: &cfg,
        enabled: true,
        hints: false,
        context_window: Some(8192),
        reserve_tokens: 16_384,
    };
    for (tokens, limit) in [(6145, 512), (8092, 350), (8192, 0)] {
        let budget = policy.budget(0, Some(tokens));
        assert!(budget.over_limit);
        assert_eq!(budget.tool_room.bytes, limit);
    }
}

#[test]
fn partial_tool_output_discloses_clipping_within_the_utf8_budget() {
    let mut view = "λ".repeat(80);
    let mut status = ToolStatus::Ok;
    let mut clipped = false;
    Room::new(65).admit(&mut status, &mut view, &mut clipped, &mut vec![]);
    assert!(clipped);
    assert!(view.starts_with('λ'));
    assert!(view.ends_with("[Tool output truncated.]"));
    assert!(view.len() <= 65);
    assert_eq!(status, ToolStatus::Ok);
}

#[test]
fn exhausted_tool_room_distinguishes_omitted_output_from_silence() {
    for (bytes, text, clipped) in [
        (0, "result", false),
        (1, "λ", false),
        (0, "", false),
        (0, "", true),
        (512, "", true),
    ] {
        let mut view = text.to_owned();
        let mut status = ToolStatus::Ok;
        let mut truncated = clipped;
        Room::new(bytes).admit(&mut status, &mut view, &mut truncated, &mut vec![]);
        assert_eq!(truncated, clipped || !text.is_empty());
        assert_eq!(status, ToolStatus::Ok);
        if !truncated {
            assert!(view.is_empty());
        } else {
            assert!(view.contains("output omitted"));
        }
    }
}

#[test]
fn rejected_attachments_cannot_schedule_a_continuation() {
    let mut room = Room::new(8);
    let call = CallInfo {
        generation: 1,
        occ: ion_session::OccurrenceId {
            seq: Seq(2),
            idx: 0,
        },
        call_id: "summary".into(),
        tool: "compact".into(),
        admission: Admission::Approved,
    };
    let result = Observation {
        evidence: Default::default(),
        status: ToolStatus::Ok,
        model_view: "scheduled".into(),
        truncated: false,
        images: vec![ion_ai::ImageData {
            media_type: "image/png".into(),
            data_b64: "AAAA".into(),
        }],
        scratch: None,
        compact: Some(ion_session::CompactRequest {
            instructions: None,
            continue_after_compaction: true,
        }),
        artifact: None,
    };
    assert!(matches!(
        room.observe(&Room::new(8), call, result, WallMs(1)),
        Event::ToolObserved {
            status: ToolStatus::Error,
            compact: None,
            ..
        }
    ));
}

#[test]
fn identical_intent_from_another_activation_cannot_complete_this_group() {
    let mut other = local_with_tools(["preview"]);
    let mut source = other.start();
    record_pair(&mut source, "preview");
    let Some(owner::Pending::Recorded(calls)) = source.owner.take() else {
        panic!()
    };
    let mut batch = Batch::recorded(calls, Room::new(VIEW_LIMIT));
    batch.group_by(|tool| source.parallel_group(tool));
    let Some(batch::Dispatch::Run(group, _)) = batch.next_group(false) else {
        panic!()
    };
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        pin!(source.launch(group)).poll(&mut cx),
        Poll::Ready(Ok(()))
    ));

    let mut local = local_with_tools(["preview"]);
    let mut host = local.start();
    record_pair(&mut host, "preview");
    let rev = host.local.journal.head().unwrap().rev;
    host.foreign_completion = Some(source.completed.pop().unwrap());
    assert!(matches!(
        pin!(driver::run(host)).poll(&mut cx),
        Poll::Ready(Err(JournalError::InvalidTransition(reason))) if reason.contains("another group")
    ));
    assert_eq!(local.journal.reopen().head().unwrap().rev, rev);
}

#[test]
fn parallel_views_are_bounded_before_commit_even_when_last_call_finishes_first() {
    let mut local = local_with_tools(["preview"]);
    {
        let mut host = local.start();
        record_pair(&mut host, "preview");
        host.cut = Some(Cut::AfterResult);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(pin!(driver::run(host)).poll(&mut cx).is_pending());
    }
    let results: Vec<_> = local
        .journal
        .reopen()
        .all_records()
        .unwrap()
        .into_iter()
        .filter_map(|r| match r.entry {
            Entry::ToolResult {
                call_id,
                status,
                model_view,
                images,
                ..
            } => Some((call_id, status, model_view, images)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    for (id, status, text, images) in results {
        if id == "second" {
            assert_eq!(status, ToolStatus::Error);
            assert!(images.is_empty());
            assert!(text.contains("image budget exceeded"));
        } else {
            assert_eq!(id, "first");
            assert_eq!(status, ToolStatus::Ok);
            assert_eq!(images.len(), 1);
            let remaining = VIEW_LIMIT / 2 - "image/png".len() - 4;
            let notice = "\n[Tool output truncated.]";
            assert_eq!(
                text,
                format!("{}{notice}", "é".repeat((remaining - notice.len()) / 2))
            );
            assert!(text.len() <= remaining);
        }
    }
}

#[test]
fn stop_before_dispatch_preserves_completed_results_and_retry_uncertainty() {
    for (retry, cut) in [
        (false, Cut::BetweenGroups),
        (true, Cut::BetweenGroups),
        (true, Cut::AfterEstimate),
    ] {
        let mut local = local(true);
        let mut tools = local.authority.tools().to_vec();
        tools.iter_mut().find(|t| t.name == "read").unwrap().replay = ReplayPolicy::Idempotent;
        local.authority = Authority::new(local.authority.model().clone(), tools, [0; 32]);
        {
            let mut activation = local.start();
            record_pair(&mut activation, "read");
            if retry {
                let target =
                    ExecutionId::current(&activation.local.journal.head().unwrap()).unwrap();
                drop(activation);
                local.journal = local.journal.reopen();
                activation = local.activate();
                activation.resume(target);
            }
            activation.stop.set(true);
            activation.cut = Some(cut);
            let mut driver = pin!(driver::run(activation));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            assert!(matches!(driver.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        }
        let started = cut == Cut::BetweenGroups;
        // The synthetic model event bypassed preflight. Neither that commit
        // nor a reopened retry may borrow a fresh response's approval.
        let admission = if retry {
            Admission::Retry
        } else {
            Admission::Recorded
        };
        if started {
            assert_eq!(local.executed, ["read"]);
            assert!(local.admissions == [admission]);
        } else {
            assert!(local.executed.is_empty());
            assert!(local.admissions.is_empty());
        }
        let statuses: Vec<_> = local
            .journal
            .all_records()
            .unwrap()
            .into_iter()
            .filter_map(|r| match r.entry {
                Entry::ToolResult {
                    call_id, status, ..
                } => Some((call_id, status)),
                _ => None,
            })
            .collect();
        let stopped = if retry {
            ToolStatus::Unknown
        } else {
            ToolStatus::Skipped
        };
        assert_eq!(
            statuses,
            [
                (
                    "first".into(),
                    if started { ToolStatus::Ok } else { stopped }
                ),
                ("second".into(), stopped)
            ]
        );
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
    assert!(host.sends.is_empty());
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
            let stop = activation.stop.clone();
            activation.cut = Some(cut);
            let mut driver = pin!(driver::run(activation));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            stop.set(true);
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            assert!(!stop.take());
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
        Cut::LostResultAck,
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
            if matches!(cut, Cut::LostIntentAck | Cut::LostResultAck) {
                assert!(matches!(
                    result,
                    Poll::Ready(Err(JournalError::CommitUncertain(_)))
                ));
            } else {
                assert!(result.is_pending());
            }
        }
        local.journal = local.journal.reopen();
        let edited = matches!(cut, Cut::AfterEdit | Cut::LostResultAck | Cut::AfterResult);
        if cut == Cut::LostResultAck {
            // The old activation cannot start the check or publish settlement.
            assert_eq!(local.executed, ["read", "edit"]);
            assert_eq!(local.sends.len(), 2);
            assert!(local.settled.is_empty());
            assert!(local.release.is_none());
            let records = local.journal.all_records().unwrap();
            assert!(matches!(&records.last().unwrap().entry,
                Entry::ToolResult { tool, status: ToolStatus::Ok, model_view, .. }
                if tool == "edit" && model_view == "edited"));
        }
        assert_eq!(local.file, if edited { "fixed" } else { "broken" });
        let target = ExecutionId::current(&local.journal.head().unwrap()).unwrap();
        let mut next = local.activate();
        next.resume(target.clone());
        let head = next.local.journal.head().unwrap();
        assert_eq!(target.check(&head), Err(MachineError::StaleGeneration));
        assert!(matches!(
            pin!(driver::run(next)).poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        if cut == Cut::LostResultAck {
            assert_eq!(local.executed, ["read", "edit", "check"]);
            assert_eq!(local.sends.len(), 4);
        }
        let unknown = matches!(cut, Cut::LostIntentAck | Cut::AfterIntent | Cut::AfterEdit);
        let [summary] = local.settled.as_slice() else {
            panic!("expected one settlement at {cut:?}")
        };
        assert_eq!(
            summary.outcome,
            ion_session::TurnOutcome::Completed,
            "{cut:?}"
        );
        assert_eq!(summary.usage.output, if unknown { 3 } else { 4 }, "{cut:?}");
        assert_eq!(
            summary.text,
            if unknown { "cannot edit" } else { "verified" }
        );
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

fn lose_end_ack(host: &mut Local) -> ExecutionId {
    host.pending.set(false);
    let target = {
        let mut activation = host.start_with(Some(ion_session::RequestKey("fix".into())));
        let target = ExecutionId::current(&activation.local.journal.head().unwrap()).unwrap();
        activation.cut = Some(Cut::LostEndAck);
        assert!(matches!(
            pin!(driver::run(activation)).poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(JournalError::CommitUncertain(_)))
        ));
        target
    };
    assert!(host.settled.is_empty() && host.release.is_none());
    host.journal = host.journal.reopen();
    host.retry();
    target
}

#[test]
fn lost_settlement_ack_replays_the_saved_answer() {
    let mut host = local(true);
    let target = lose_end_ack(&mut host);
    let head = host.journal.head().unwrap();
    assert!(ExecutionId::current(&head).is_none());
    let records = host.journal.all_records().unwrap();
    let entries: Vec<_> = records.iter().map(|r| &r.entry).collect();
    assert!(matches!(
        &entries[..],
        [
            ..,
            Entry::AssistantCommitted {
                turn: TurnId(1),
                ..
            },
            Entry::TurnEnded {
                turn: TurnId(1),
                ..
            }
        ]
    ));
    let mut output = lifecycle::Output::default();
    let mut answers = Vec::new();
    host.journal
        .visit_turn_output(target.turn, |r| answers.extend(output.push(r)))
        .unwrap();
    assert_eq!(
        answers,
        [lifecycle::TurnSummary {
            operator_status: None,
            agent_error: None,
            turn: TurnId(1),
            rev: head.rev,
            text: "verified".into(),
            answer_start: Some(0),
            reply: None,
            usage: ion_ai::Usage {
                output: 4,
                ..Default::default()
            },
            outcome: ion_session::TurnOutcome::Completed,
        }]
    );
    assert_eq!(host.executed, ["read", "edit", "check"]);
    assert_eq!(host.file, "fixed");
    assert_eq!(host.sends.len(), 4);
}

#[test]
fn lost_continuation_ack_resumes_only_the_successor() {
    let mut host = local_with_tools(["compact"]);
    let target = lose_end_ack(&mut host);
    assert_eq!(host.sends.len(), 1);
    assert!(host.summaries.is_empty());
    let records = host.journal.all_records().unwrap();
    let entries: Vec<_> = records.iter().map(|r| &r.entry).collect();
    assert!(matches!(
        &entries[..],
        [
            ..,
            Entry::TurnEnded {
                turn: TurnId(1),
                ..
            },
            Entry::TurnStarted {
                turn: TurnId(2),
                origin: ion_session::PromptOrigin::Continuation,
                ..
            },
            Entry::TurnResumed {
                turn: TurnId(2),
                generation: 1,
                ..
            }
        ]
    ));
    let head = host.journal.head().unwrap();
    let successor = ExecutionId::current(&head).unwrap();
    let mut output = lifecycle::Output::default();
    let first = records.iter().find_map(|r| output.push(r)).unwrap();
    assert_eq!(first.turn, target.turn);
    let next = records.iter().find(|r| r.seq > first.rev).unwrap();
    assert_eq!(
        lifecycle::continuation(&first, &next.entry),
        Some(successor.turn)
    );
    assert!(matches!(
        TurnMachine::step(
            &head,
            None,
            Event::StopRequested {
                target,
                wall_ms: WallMs(2)
            }
        ),
        Err(ion_session::MachineError::StaleTurn {
            expected: TurnId(1),
            active: Some(TurnId(2))
        })
    ));
    let mut recovered = host.activate();
    recovered.resume(successor);
    assert!(matches!(
        pin!(driver::run(recovered)).poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(host.executed, ["compact"]);
    assert_eq!(host.sends.len(), 2);
    assert!(host.summaries.is_empty());
    assert!(
        matches!(&host.settled[..], [end] if end.turn == TurnId(2) && end.text == "resumed" && end.outcome == ion_session::TurnOutcome::Completed)
    );
    assert!(host.journal.head().unwrap().active.is_none());
}

#[test]
fn lost_edit_after_compact_recovers_one_continuation() {
    let mut host = local_with_tools(["compact", "edit"]);
    host.pending.set(false);
    let mut cx = Context::from_waker(Waker::noop());
    {
        let mut activation = host.start();
        activation.cut = Some(Cut::AfterEdit);
        assert!(pin!(driver::run(activation)).poll(&mut cx).is_pending());
    }
    assert_eq!(host.file, "fixed");
    assert!(host.release.is_none());
    host.journal = host.journal.reopen();
    let before = host.journal.all_records().unwrap();
    assert!(matches!(&before.last().unwrap().entry,
        Entry::ToolResult { tool, status: ToolStatus::Ok, compact: Some(req), .. }
        if tool == "compact" && req.continue_after_compaction));
    let head = host.journal.head().unwrap();
    let pending = &head.active.as_ref().unwrap().pending_intents;
    assert_eq!(pending.len(), 1);
    assert!(before.iter().any(|r| matches!(&r.entry,
        Entry::ToolIntent { tool, occ, replay: ReplayPolicy::Unsafe, .. }
        if tool == "edit" && pending.contains_key(occ))));
    let mut recovered = host.activate();
    recovered.resume(ExecutionId::current(&head).unwrap());
    // One recovery commit, before either summary or model I/O.
    let records = recovered.local.journal.all_records().unwrap();
    let entries: Vec<_> = records[before.len()..].iter().map(|r| &r.entry).collect();
    assert!(matches!(entries.as_slice(), [
        Entry::TurnResumed { turn: TurnId(1), .. },
        Entry::ToolResult { occ, status: ToolStatus::Unknown, .. },
        Entry::TurnEnded { turn: TurnId(1), outcome: ion_session::TurnOutcome::Completed, .. },
        Entry::TurnStarted { turn: TurnId(2), origin: ion_session::PromptOrigin::Continuation, .. },
        Entry::TurnResumed { turn: TurnId(2), .. },
    ] if pending.contains_key(occ)));
    assert!(recovered.local.release.is_none());
    assert!(matches!(
        pin!(driver::run(recovered)).poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(host.executed, ["compact", "edit"]);
    assert_eq!(host.sends.len(), 2);
    let prompt = host.sends[1].messages.last().unwrap();
    assert_eq!(prompt.role, Role::User);
    assert!(prompt.parts.iter().any(|p| matches!(p, ContentPart::Text(t)
        if t.contains("Tool outcome unknown") && t.contains("Verify"))));
    assert_eq!(host.settled.len(), 2);
    assert_eq!(host.summaries.len(), 1);
    assert_eq!(
        host.release,
        Some(lifecycle::Release {
            first: TurnId(1),
            last: TurnId(2),
            allow_follow_ups: true
        })
    );
}

#[test]
fn compact_and_continue_releases_once_after_the_final_turn() {
    let mut host = local_with_tools(["compact"]);
    host.pending.set(false);
    assert!(matches!(
        pin!(driver::run(host.start())).poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(host.executed, ["compact"]);
    assert_eq!(host.trace.len(), 2);
    let [first, last] = host.settled.as_slice() else {
        panic!("expected two physical settlements")
    };
    assert_eq!((first.usage.output, last.usage.output), (1, 1));
    assert_eq!(last.text, "resumed");
    let [instructions] = host.summaries.as_slice() else {
        panic!("expected one summary")
    };
    assert!(instructions.starts_with("Keep evidence.\n\nPreserve the active user request"));
    assert!(
        host.journal
            .all_records()
            .unwrap()
            .iter()
            .any(|rec| matches!(
                rec.entry,
                Entry::AssistantCommitted {
                    turn: TurnId(2),
                    attempt: ion_session::AttemptId(1),
                    ..
                }
            ))
    );
    assert_eq!(
        host.release,
        Some(lifecycle::Release {
            first: TurnId(1),
            last: TurnId(2),
            allow_follow_ups: true
        })
    );
}

#[test]
fn cleanup_failure_blocks_follow_ups_after_success() {
    let host = run_with_cleanup(true, true);
    assert_eq!(host.file, "fixed");
    assert!(!host.release.unwrap().allow_follow_ups);
}

fn run_local(writable: bool) -> Local {
    let host = run_with_cleanup(writable, false);
    assert!(host.release.as_ref().unwrap().allow_follow_ups);
    host
}

fn run_with_cleanup(writable: bool, cleanup_failed: bool) -> Local {
    let mut host = local(writable);
    {
        let mut activation = host.start();
        activation.cleanup_failed = cleanup_failed;
        let mut future = pin!(driver::run(activation));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }
    host
}

fn preflight(attempt: &Attempt) -> Model {
    let (req, response) = run_local(true).trace.remove(0);
    let model = async {
        driver::Delivery::new(attempt, req, Room::new(512))
            .execute(
                |_| std::future::ready(Ok(response.clone())),
                |_| std::future::ready(Ok(())),
                || false,
                |call| async move { Ok(call.args) },
            )
            .await
    };
    let Poll::Ready(Ok(model)) = pin!(model).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("expected authorized response")
    };
    model
}

#[test]
fn matching_turn_and_attempt_numbers_do_not_authorize_a_foreign_reply() {
    let mut first = local(true);
    let mut second = local(false);
    second.journal = MemJournal::new(SessionId("second".into()));
    let a = first.start().take_attempt();
    {
        let mut host = second.start();
        host.foreign = Some(preflight(&a));
        let mut run = pin!(driver::run(host));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(run.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }
    assert!(second.executed.is_empty());
    assert!(!second.release.unwrap().allow_follow_ups);
    assert!(second.journal.all_records().unwrap().iter().any(|r| matches!(
        &r.entry, Entry::TurnEnded { outcome: ion_session::TurnOutcome::Failed(message), .. }
        if message.contains("different delivery")
    )));
}

#[test]
fn delayed_preflight_cannot_be_relabelled_as_the_next_attempt() {
    let mut host = local(true);
    let mut attempt = host.start().take_attempt();
    let delayed = preflight(&attempt);
    attempt.id.0 += 1;
    let mut head = host.journal.head().unwrap();
    std::sync::Arc::make_mut(head.active.as_mut().unwrap()).in_flight_attempt = Some(attempt.id);
    let update = owner::Update::model(&attempt, WallMs(2), Ok(delayed));
    assert!(matches!(
        update.step(&head),
        Err(ion_session::MachineError::StaleAttempt)
    ));
}

#[test]
fn portable_commit_keeps_preflight_across_a_pending_ack() {
    let mut host = local(true);
    let attempt = host.start().take_attempt();
    let mut cx = Context::from_waker(Waker::noop());
    let update = owner::Update::model(&attempt, WallMs(2), Ok(preflight(&attempt)))
        .step(&host.journal.head().unwrap())
        .unwrap();
    let mut commit = pin!(update.commit_with(host.journal, async |journal, plan| {
        let outcome = journal.commit(plan)?;
        yield_once().await;
        Ok::<_, JournalError>(outcome)
    }));
    assert!(commit.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(Ok((_, committed))) = commit.as_mut().poll(&mut cx) else {
        panic!("expected acknowledged update")
    };
    let mut owner = owner::Owner::default();
    let owner::Installation::Applied(_) = owner.install(committed, false) else {
        panic!("expected fresh commit")
    };
    assert!(matches!(owner.take(), Some(owner::Pending::Batch(_))));
    assert!(owner.take().is_none());
}

#[test]
fn local_driver_checks_the_changed_file_and_respects_missing_authority() {
    for writable in [true, false] {
        let host = run_local(writable);
        assert!(host.admissions.iter().all(|a| *a == Admission::Approved));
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

#[test]
fn operator_waits_for_cleanup_after_turn_end() {
    use ion_session::{MachineError, OperatorCall};
    use lifecycle::Join;

    let local = run_local(true);
    let head = local.journal.head().unwrap();
    assert!(head.active.is_none());
    let mut owner = owner::Owner::default();
    for record in local.journal.all_records().unwrap() {
        owner.lifecycle.committed(&[record]);
    }
    let previous = local.release.unwrap();
    let operator = || Event::Operator {
        call: OperatorCall {
            tool: "read".into(),
            args: json!({}),
            include_in_context: false,
        },
        authority: local.authority.clone(),
        wall_ms: WallMs(3),
    };
    assert_eq!(owner.lifecycle.idle(Join::Pending), None);
    assert!(matches!(
        owner.admit(&head, None, operator(), false, false, || panic!()),
        Err(owner::Refusal::Machine(MachineError::TurnActive(turn))) if turn == previous.first
    ));
    assert_eq!(owner.lifecycle.idle(Join::Clean), Some(previous));
    owner
        .admit(&head, None, operator(), false, false, || panic!())
        .unwrap();
}
