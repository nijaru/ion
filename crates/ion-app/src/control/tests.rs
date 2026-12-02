use super::*;
use crate::{Host, SavedSelection, Wire};
use ion_ai::{
    BoxFuture, Content, ModelRequest, ModelResponse, ModelService, ModelStream, ModelStreamEvent,
    ProviderError, ResponseTermination, Role, Usage,
};
use ion_core::{Agent, AgentLimits, Session, ToolSet};
use std::{cell::Cell, fs, path::PathBuf, sync::atomic::AtomicUsize, time::Duration};
use tokio::sync::{Notify, Semaphore};

#[tokio::test]
async fn compaction_focus_is_charged_before_admission_and_returns_exact_metadata() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    let before = fixture.control.session().view().unwrap().entries;
    fixture.control.budget = InputBudget::new(256);
    let (source, error) = fixture
        .control
        .compact(Some("focus".repeat(256)), meta("  /compact literal 雪\n"))
        .unwrap_err();
    assert_eq!(source.literal, "  /compact literal 雪\n");
    assert!(matches!(
        error.downcast_ref::<ion_core::AgentError>(),
        Some(ion_core::AgentError::InputQueueFull { .. })
    ));
    assert!(!fixture.control.is_busy());
    assert_eq!(fixture.control.session().view().unwrap().entries, before);
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    assert!(fixture.control.compact(Some(" \n".into()), source).is_ok());
    assert!(matches!(
        fixture.control.next().await,
        ControlUpdate::Settled(_)
    ));
    assert!(!fixture.control.is_busy());
}

#[tokio::test]
async fn batch_admission_charges_each_owned_input_once() {
    let mut fixture = Fixture::new(Model::new(1), false);
    let text = "budgeted text ".repeat(512);
    let message = Message::user_input(text.clone(), []);
    let inputs = vec![
        (UserInput::Message(message.clone()), meta("literal")),
        (prompt(&text), meta("prompt")),
    ];
    let originals: usize = inputs
        .iter()
        .map(|original| serde_json::to_vec(original).unwrap().len())
        .sum();
    let prepared = serde_json::to_vec(&(&message, InputId(u64::MAX)))
        .unwrap()
        .len();
    fixture.control.budget = InputBudget::new(originals + 2 * prepared);

    let ids = fixture.control.submit_batch(inputs).unwrap();
    assert_eq!(ids.len(), 2);
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn failed_operation_returns_follow_ups_without_fabricating_stop() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture.fault("json_extract(NEW.body, '$.kind') = 'assistant'");
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    let queued = fixture
        .control
        .submit(
            Delivery::FollowUp,
            prompt("  untouched 雪\n"),
            meta("exact metadata"),
        )
        .unwrap();
    model.release();
    let (mut returned, settlement) = settle(&mut fixture.control).await;
    assert!(matches!(settlement.outcome, OperationOutcome::Turn(Err(_))));
    assert!(!settlement.stop_requested);
    loop {
        match fixture.control.next().await {
            ControlUpdate::Returned(input) => returned.push(input),
            ControlUpdate::Idle => break,
            _ => {}
        }
    }
    assert_eq!(returned.len(), 1);
    let input = &returned[0];
    assert_eq!(input.id, queued);
    assert_eq!(input.metadata.literal, "exact metadata");
    assert!(matches!(&input.input, UserInput::Prompt { text, .. } if text == "  untouched 雪\n"));
    assert!(matches!(input.reason, ReturnReason::PredecessorFailed));
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.control.session().view().unwrap().turns().len(), 1);
    fixture.control.shutdown().await;
}

#[path = "admission_tests.rs"]
mod admissions;
#[path = "completion_tests.rs"]
mod completions;
#[path = "mcp_tests.rs"]
mod mcp;
#[path = "preparation_tests.rs"]
mod preparation;
#[path = "receipt_tests.rs"]
mod receipts;
#[path = "shell_tests.rs"]
mod shell;
#[path = "snapshot_tests.rs"]
mod snapshots;
#[path = "steering_tests.rs"]
mod steering;

// Deliberately neither Clone, Deserialize, nor Sync: UI/protocol metadata is
// moved, never cloned into executors or model content.
#[derive(Serialize)]
struct Metadata {
    literal: String,
    marker: Cell<u8>,
}
fn meta(text: &str) -> Metadata {
    Metadata {
        literal: text.into(),
        marker: Cell::new(7),
    }
}
struct InterleavingMetadata(Option<Box<dyn Fn() + Send>>);
impl Serialize for InterleavingMetadata {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(interleave) = &self.0 {
            interleave();
        }
        serializer.serialize_str("metadata")
    }
}
fn prompt(text: &str) -> UserInput {
    UserInput::Prompt {
        text: text.into(),
        attachments: Vec::new(),
    }
}

struct Model {
    requests: Mutex<Vec<ModelRequest>>,
    opened: Notify,
    permits: Semaphore,
    calls: AtomicUsize,
    burst: usize,
    panic: bool,
}
impl Model {
    fn new(burst: usize) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            opened: Notify::new(),
            permits: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            burst,
            panic: false,
        })
    }
    async fn wait_calls(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let opened = self.opened.notified();
                if self.calls.load(Ordering::SeqCst) >= count {
                    break;
                }
                opened.await;
            }
        })
        .await
        .unwrap();
    }
    fn release(&self) {
        self.permits.add_permits(1);
    }
}
impl ModelService for Model {
    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.opened.notify_waiters();
            self.permits.acquire().await.unwrap().forget();
            assert!(!self.panic, "injected operation task panic");
            let text = "x".repeat(self.burst.max(1));
            let mut events = vec![
                ModelStreamEvent::TextDelta {
                    block: 0,
                    text: "x".into()
                };
                self.burst.max(1)
            ];
            events.push(ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text(text)],
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Completed,
                returned_model: None,
            }));
            Ok(Box::pin(futures_util::stream::iter(events.into_iter().map(Ok))) as ModelStream)
        })
    }
}

struct Fixture<M = Metadata> {
    root: PathBuf,
    host: Arc<Host>,
    selected: crate::Selection,
    control: SessionControl<M>,
}
impl Fixture {
    fn new(model: Arc<Model>, images: bool) -> Self {
        Self::with_metadata(model, images)
    }
}
impl<M: Serialize + Send + 'static> Fixture<M> {
    fn with_metadata(model: Arc<Model>, images: bool) -> Self {
        Self::with_scope(model, images, false)
    }

    fn with_scope(model: Arc<Model>, images: bool, owns_application: bool) -> Self {
        let root = std::env::temp_dir().join(format!("ion-control-test-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&root).unwrap();
        let host = Arc::new(Host::new(root.join("config"), root.join("state")));
        let selected = host
            .models()
            .save_default(&SavedSelection {
                provider: "fixture".into(),
                model: "fixture".into(),
                endpoint: Some("http://127.0.0.1:1".into()),
                wire: Some(Wire::ChatCompletions),
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: images,
            })
            .unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let mut setup = crate::CodingApplication::new(host.clone(), None)
            .setup(
                session,
                selected.clone(),
                None,
                None,
                host.resources(&root).unwrap(),
            )
            .unwrap();
        setup.runtime.agent = Arc::new(
            Agent::with_tool_set(
                model.clone(),
                Arc::new(ToolSet::new([])),
                setup.runtime.agent.model().clone(),
            )
            .with_limits(AgentLimits {
                image_input: images,
                ..AgentLimits::default()
            }),
        );
        Self {
            root,
            host,
            selected,
            control: if owns_application {
                setup.into_application_control()
            } else {
                setup.into_control()
            },
        }
    }
    fn fault(&self, predicate: &str) {
        rusqlite::Connection::open(self.control.session().file_path().unwrap()).unwrap().execute_batch(&format!(
            "CREATE TRIGGER injected_fault BEFORE INSERT ON entries WHEN {predicate} BEGIN SELECT RAISE(ABORT, 'injected storage fault'); END;"
        )).unwrap();
    }
}
impl<M> Drop for Fixture<M> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
#[tokio::test]
async fn application_shutdown_is_explicit_and_completion_can_be_rejoined() {
    let mut shared = Fixture::new(Model::new(0), false);
    let background = shared.control.background().unwrap();
    assert!(shared.control.shutdown().await.cleanup_errors.is_empty());
    assert!(!background.snapshot().closed);

    let mut owned = Fixture::<Metadata>::with_scope(Model::new(0), false, true);
    let background = owned.control.background().unwrap();
    owned.control.request_shutdown();
    assert!(background.snapshot().closed);
    assert!(!owned.control.state().shutdown_complete);
    assert!(owned.control.shutdown().await.cleanup_errors.is_empty());
    assert!(owned.control.state().shutdown_complete);
    assert!(owned.control.shutdown().await.cleanup_errors.is_empty());
}

async fn settle(
    control: &mut SessionControl<Metadata>,
) -> (Vec<ReturnedInput<Metadata>>, Settlement<Metadata>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut returned = Vec::new();
        loop {
            match control.next().await {
                ControlUpdate::Returned(input) => returned.push(input),
                ControlUpdate::Settled(settlement) => return (returned, settlement),
                ControlUpdate::Idle => panic!("expected settlement"),
                _ => {}
            }
        }
    })
    .await
    .unwrap()
}
async fn wait_committed_end(control: &SessionControl<Metadata>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let finished = control
                .active
                .as_ref()
                .is_some_and(|active| match &active.work {
                    Work::Turn(operation) => operation.fence().is_finished(),
                    _ => false,
                });
            if finished
                && control
                    .session()
                    .view()
                    .unwrap()
                    .entries
                    .iter()
                    .any(|entry| matches!(entry, ion_core::SessionEntry::TurnEnded { .. }))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn non_sync_metadata_does_not_prevent_sending_the_owner_or_its_waits() {
    fn require_send(_: impl Send) {}
    let mut fixture = Fixture::new(Model::new(1), false);
    require_send(fixture.control.next());
    require_send(fixture.control.wait_turn(InputId(0)));
    require_send(fixture.control.shutdown());
    require_send(fixture.control.observe().next());
    let key = ion_core::RequestKey::new("fixture".into(), "send".into()).unwrap();
    require_send(fixture.control.submit_request(
        &key,
        Message::user_input("work".into(), []),
        meta("M"),
    ));
    require_send(fixture.control.resume_turn(
        ion_core::RecoveryPoint {
            session: fixture.control.session().id(),
            turn: 1,
            checkpoint: 1,
        },
        meta("M"),
    ));
    require_send(
        fixture
            .control
            .completion_target(ion_core::CompletionDelivery::Wake),
    );
    fn require_owned(_: impl Send + 'static) {}
    require_owned(
        fixture
            .control
            .prepare_request(key, Message::user_input("read".into(), [])),
    );
    require_owned(
        fixture
            .control
            .prepare_completion_target(ion_core::CompletionDelivery::Wake),
    );
}

#[tokio::test]
async fn batch_admission_preserves_all_originals_and_rolls_back_before_start() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture.control.request_stop();
    let before = fixture.control.session().view().unwrap().entries.len();
    let rejected = fixture
        .control
        .submit_batch(vec![
            (prompt("valid first"), meta("first 🦀")),
            (prompt(""), meta("second")),
        ])
        .unwrap_err();
    assert_eq!(
        rejected
            .inputs
            .iter()
            .map(|(_, m)| m.literal.as_str())
            .collect::<Vec<_>>(),
        ["first 🦀", "second"]
    );
    assert!(rejected.inputs.iter().all(|(_, m)| m.marker.get() == 7));
    assert!(!fixture.control.is_busy());
    assert!(
        fixture
            .control
            .submit(
                Delivery::FollowUp,
                prompt("no implicit restart"),
                meta("kept")
            )
            .is_err()
    );
    let over_capacity = fixture
        .control
        .submit_batch(
            (0..=MAX_ADMISSIONS)
                .map(|_| (prompt("queued"), meta("retained")))
                .collect(),
        )
        .unwrap_err();
    assert_eq!(over_capacity.inputs.len(), MAX_ADMISSIONS + 1);

    // Force failure while staging ready messages, after all original/metadata
    // reservations fit. The identity's maximum encoded width leaves room for
    // one ready message, but not two, independently of concurrent identity use.
    let original = "original ".repeat(12);
    let inputs = vec![
        (prompt(&original), meta("one")),
        (prompt(&original), meta("two")),
    ];
    let message = Message::user_input(original, []);
    let originals: usize = inputs
        .iter()
        .map(|original| serde_json::to_vec(original).unwrap().len())
        .sum();
    let limit = originals + serde_json::to_vec(&(&message, u64::MAX)).unwrap().len();
    fixture.control.budget = ion_core::InputBudget::new(limit);
    let rejected = fixture.control.submit_batch(inputs).unwrap_err();
    assert!(
        rejected
            .reason
            .downcast_ref::<ion_core::AgentError>()
            .is_some_and(|error| matches!(error, ion_core::AgentError::InputQueueFull { .. }))
    );
    assert_eq!(rejected.inputs.len(), 2);
    assert_eq!(
        fixture.control.session().view().unwrap().entries.len(),
        before
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    let overhead = serde_json::to_vec(&(Message::user_input(String::new(), []), ()))
        .unwrap()
        .len();
    let entire_budget = fixture
        .control
        .budget
        .reserve(
            &Message::user_input("p".repeat(limit - overhead), []),
            &(),
            AgentLimits::default(),
        )
        .expect("every staged reservation must roll back");
    drop(entire_budget);

    let ids = fixture
        .control
        .submit_batch(vec![
            (prompt("one"), meta("one")),
            (prompt("two"), meta("two")),
        ])
        .unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    model.release();
    model.release();
    for _ in 0..2 {
        let (returned, settled) = settle(&mut fixture.control).await;
        assert!(returned.is_empty());
        assert!(!settled.outcome.failed());
    }
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].messages.last(),
        Some(&Message::user_input("one".into(), []))
    );
    assert_eq!(
        requests[1].messages.last(),
        Some(&Message::user_input("two".into(), []))
    );
}

#[tokio::test]
async fn dispatched_prompt_is_not_prepared_again_before_acceptance() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    let id = fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("literal root"))
        .unwrap();
    assert!(
        matches!(fixture.control.next().await, ControlUpdate::Input { id: queued, .. } if queued == id)
    );
    model.wait_calls(1).await;
    let report = fixture.control.shutdown().await;
    assert!(report.cleanup_errors.is_empty());
    let settlements = report
        .updates
        .into_iter()
        .filter_map(|update| match update {
            ControlUpdate::Settled(settlement) => Some(settlement),
            ControlUpdate::Returned(_) => panic!("accepted root cannot be returned"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(settlements.len(), 1);
    assert!(matches!(
        settlements[0].outcome,
        OperationOutcome::Turn(Err(AgentError::Cancelled))
    ));
    assert_eq!(settlements[0].accepted[0].id, id);
    assert_eq!(settlements[0].accepted[0].metadata.literal, "literal root");
}

#[tokio::test]
async fn faults_before_and_after_acceptance_preserve_exact_custody() {
    for before in [true, false] {
        let model = Model::new(1);
        let mut fixture = Fixture::new(model.clone(), false);
        let predicate = if before {
            "json_extract(NEW.body, '$.kind') = 'turn_started'"
        } else {
            "json_extract(NEW.body, '$.kind') = 'assistant'"
        };
        fixture.fault(predicate);
        let message = Message::user_input("/literal is not a command\n".into(), []);
        let id = fixture
            .control
            .submit(
                Delivery::Start,
                UserInput::Message(message.clone()),
                meta("  /literal ORIGINAL\n"),
            )
            .unwrap();
        if !before {
            model.wait_calls(1).await;
            model.release();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(5), fixture.control.wait_turn(id))
            .await
            .unwrap()
            .unwrap();
        let settlement = match outcome {
            TurnResult::Returned {
                input,
                settlement: Some(settlement),
            } if before => {
                assert_eq!(input.id, id);
                assert_eq!(input.metadata.literal, "  /literal ORIGINAL\n");
                assert_eq!(input.metadata.marker.get(), 7);
                assert!(
                    matches!(&input.input, UserInput::Message(original) if original == &message)
                );
                assert!(matches!(input.reason, ReturnReason::NotAccepted));
                assert!(settlement.accepted.is_empty());
                assert_eq!(model.calls.load(Ordering::SeqCst), 0);
                settlement
            }
            TurnResult::Settled(settlement) if !before => {
                assert_eq!(settlement.accepted[0].id, id);
                assert_eq!(
                    settlement.accepted[0].metadata.literal,
                    "  /literal ORIGINAL\n"
                );
                settlement
            }
            _ => panic!("wrong disposition for joined storage fault"),
        };
        assert!(matches!(settlement.outcome, OperationOutcome::Turn(Err(_))));
        assert_eq!(lock(&fixture.control.custody).occupied, 0);
        assert!(fixture.control.take_update().is_none());
        let report = fixture.control.shutdown().await;
        assert!(report.cleanup_errors.is_empty());
    }
}

#[tokio::test]
async fn targeted_wait_leaves_other_updates_and_survives_drop() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    let control = &mut fixture.control;
    let root = control
        .submit(Delivery::Start, prompt("target"), meta("target"))
        .unwrap();
    let mut observer = control.observe();
    model.wait_calls(1).await;
    let operation = control.current_operation().unwrap();
    let steer = control
        .submit(Delivery::Steer(operation), prompt("steer"), meta("steer"))
        .unwrap();
    model.release();
    model.wait_calls(2).await;
    control.reconcile_admissions();
    let other = control
        .submit(Delivery::Steer(operation), prompt("other"), meta("other"))
        .unwrap();
    control.clear_queue();
    assert!(control.wait_turn(steer).await.is_err());
    assert!(control.wait_turn(other).await.is_err());
    assert!(control.wait_turn(InputId(0)).await.is_err());
    {
        let wait = control.wait_turn(root);
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
    }
    assert!(!control.state().stop_requested);
    assert_eq!(lock(&control.custody).occupied, 3);
    model.release();
    let TurnResult::Settled(result) =
        tokio::time::timeout(Duration::from_secs(5), control.wait_turn(root))
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected joined target");
    };
    assert_eq!(result.operation, operation);
    assert!(matches!(result.outcome, OperationOutcome::Turn(Ok(ref answer)) if answer == "x"));
    assert_eq!(
        result
            .accepted
            .iter()
            .map(|m| (m.id, m.metadata.literal.as_str()))
            .collect::<Vec<_>>(),
        [(root, "target"), (steer, "steer")]
    );
    assert_eq!(lock(&control.custody).occupied, 1);
    assert!(control.wait_turn(root).await.is_err());

    assert!(matches!(control.next().await, ControlUpdate::Input { id, .. } if id == steer));
    assert!(matches!(control.next().await, ControlUpdate::Accepted { id, .. } if id == steer));
    assert!(matches!(control.next().await, ControlUpdate::Input { id, .. } if id == other));
    assert!(
        matches!(control.next().await, ControlUpdate::Returned(input) if input.id == other && input.metadata.literal == "other" && matches!(input.reason, ReturnReason::Cleared))
    );
    assert!(matches!(control.next().await, ControlUpdate::Idle));
    assert_eq!(lock(&control.custody).occupied, 0);
    assert!(
        std::iter::from_fn(|| observer.try_next()).any(
            |event| matches!(event, Observation::Event { operation: id, .. } if id == operation)
        )
    );
    control.shutdown().await;
}

#[tokio::test]
async fn acceptance_custody_precedes_progress_and_steering_uses_fifo_ids() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    let root = fixture
        .control
        .submit(Delivery::Start, prompt("same"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    let op = fixture.control.current_operation().unwrap();
    let first = fixture
        .control
        .submit(Delivery::Steer(op), prompt("same"), meta("first"))
        .unwrap();
    let second = fixture
        .control
        .submit(Delivery::Steer(op), prompt("same"), meta("second"))
        .unwrap();
    model.release();
    // Committed steering causes another model request, even with a final reply.
    model.wait_calls(2).await;
    let snapshot = fixture
        .control
        .snapshot(|m| m.literal.clone())
        .await
        .unwrap();
    for id in [root, first] {
        let input = snapshot.inputs.iter().find(|input| input.id == id).unwrap();
        assert_eq!(
            input.phase,
            InputCustodyPhase::Acknowledged(InputAcceptance {
                operation: op,
                turn: 1
            })
        );
        assert!(input.original.is_none());
        assert!(input.withdrawal.is_none());
    }
    let ids = snapshot
        .updates
        .iter()
        .filter_map(|update| match update {
            UpdateSnapshot::Accepted { id, .. } => Some(*id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ids, [root, first]);
    let waiting = snapshot
        .inputs
        .iter()
        .find(|input| input.id == second)
        .unwrap();
    assert_eq!(waiting.phase, InputCustodyPhase::InFlight);
    // Stop returns the not-yet-admitted steer, not the committed one.
    fixture.control.request_stop();
    let (returned, settlement) = settle(&mut fixture.control).await;
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].id, second);
    assert_eq!(returned[0].metadata.literal, "second");
    assert!(matches!(returned[0].reason, ReturnReason::Stopped));
    assert_eq!(
        settlement
            .accepted
            .iter()
            .map(|input| input.metadata.literal.as_str())
            .collect::<Vec<_>>(),
        ["root", "first"]
    );
}

#[tokio::test]
async fn stopped_success_does_not_dispatch_a_deliberate_followup() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    let next = fixture
        .control
        .submit(Delivery::FollowUp, prompt("later"), meta("literal later"))
        .unwrap();
    model.release();
    wait_committed_end(&fixture.control).await;
    fixture.control.request_stop();
    let (mut returned, settlement) = settle(&mut fixture.control).await;
    if let ControlUpdate::Returned(input) = fixture.control.next().await {
        returned.push(input);
    }
    assert!(matches!(settlement.outcome, OperationOutcome::Turn(Ok(_))));
    assert!(settlement.stop_requested);
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].id, next);
    assert_eq!(returned[0].metadata.literal, "literal later");
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn joined_operations_deliver_ready_activity_before_settlement() {
    for burst in [1, OBSERVATION_CAPACITY * 4] {
        let model = Model::new(burst);
        let mut fixture = Fixture::new(model.clone(), false);
        if burst == 1 {
            fixture.fault("json_extract(NEW.body, '$.kind') = 'turn_ended'");
        }
        fixture
            .control
            .submit(Delivery::Start, prompt("root"), meta("root"))
            .unwrap();
        model.wait_calls(1).await;
        model.release();
        // Force completion's side of the select window: the owned task has joined,
        // but its already-published observations have not been polled by control.
        let outcome = fixture.control.active.as_mut().unwrap().work.join().await;
        assert_eq!(outcome.failed(), burst == 1);
        fixture
            .control
            .finish_operation(outcome, ActivityRetention::Retain);
        let mut visible = String::new();
        let mut gap = false;
        let mut recovering = false;
        loop {
            match fixture.control.next().await {
                ControlUpdate::Activity(Observation::Gap { skipped }) => {
                    assert!(skipped > 0);
                    gap = true;
                    recovering = true;
                    visible.clear();
                }
                ControlUpdate::Activity(Observation::Event { event, .. }) => match event.as_ref() {
                    AgentEvent::TextDelta { text, .. } => {
                        assert!(!recovering, "orphaned suffix survived a real gap");
                        visible.push_str(text);
                    }
                    AgentEvent::AssistantCommitted { content, .. } => {
                        recovering = false;
                        visible = content
                            .iter()
                            .filter_map(|part| match part {
                                Content::Text(text) => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                    }
                    _ => {}
                },
                ControlUpdate::Settled(settlement) => {
                    assert_eq!(settlement.outcome.failed(), burst == 1);
                    assert_eq!(gap, burst > OBSERVATION_CAPACITY);
                    assert_eq!(
                        visible,
                        "x".repeat(burst),
                        "published response was lost at settlement"
                    );
                    break;
                }
                ControlUpdate::Idle => panic!("joined operation has no retained settlement"),
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn discarding_a_joined_activity_tail_retains_only_reliable_updates() {
    let model = Model::new(OBSERVATION_CAPACITY * 4);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    model.release();
    let outcome = fixture.control.active.as_mut().unwrap().work.join().await;
    assert!(!fixture.control.observer.receiver.is_empty());
    fixture
        .control
        .finish_operation(outcome, ActivityRetention::Discard);
    let mut settled = false;
    while let Some(update) = fixture.control.take_update() {
        match update {
            ControlUpdate::Activity(_) => panic!("discarded activity leaked into reliable updates"),
            ControlUpdate::Settled(settlement) => {
                assert!(!settlement.outcome.failed());
                settled = true;
            }
            _ => {}
        }
    }
    assert!(settled);
    assert!(fixture.control.observer.receiver.is_empty());
}

#[tokio::test]
async fn lag_and_dropped_passive_observers_do_not_cancel_work() {
    let model = Model::new(OBSERVATION_CAPACITY * 4);
    let mut fixture = Fixture::new(model.clone(), false);
    let mut observer = fixture.control.observe();
    assert!(matches!(
        observer.next().await,
        Some(Observation::Gap { skipped: 0 })
    ));
    drop(fixture.control.observe());
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    model.release();
    wait_committed_end(&fixture.control).await;
    assert!(matches!(
        observer.next().await,
        Some(Observation::Gap { .. })
    ));
    // Never expose a surviving suffix as a complete provisional response.
    assert!(matches!(
        observer.next().await,
        Some(Observation::Event {
            event,
            ..
        }) if matches!(event.as_ref(), AgentEvent::AssistantCommitted { .. })
    ));
    let (returned, settlement) = settle(&mut fixture.control).await;
    assert!(returned.is_empty());
    assert!(matches!(settlement.outcome, OperationOutcome::Turn(Ok(_))));
    assert_eq!(settlement.accepted.len(), 1);
    assert!(matches!(fixture.control.next().await, ControlUpdate::Idle));
}

#[tokio::test]
async fn cancelled_shutdown_wait_retains_errors_recovery_and_closure() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    fixture
        .control
        .submit(Delivery::FollowUp, prompt("later"), meta("later"))
        .unwrap();
    fixture.fault("json_extract(NEW.body, '$.kind') = 'turn_ended'");
    // Poll exactly once; cancel the borrowed wait, not the retained owner.
    assert!(futures_util::poll!(Box::pin(fixture.control.shutdown())).is_pending());
    assert!(
        fixture
            .control
            .submit(Delivery::FollowUp, prompt("rejected"), meta("rejected"))
            .is_err()
    );
    let report = fixture.control.shutdown().await;
    let mut settled = 0;
    let mut returned = 0;
    for update in report.updates {
        match update {
            ControlUpdate::Settled(settlement) => {
                assert!(matches!(settlement.outcome, OperationOutcome::Turn(Err(_))));
                settled += 1;
            }
            ControlUpdate::Returned(input) => {
                assert_eq!(input.metadata.literal, "later");
                returned += 1;
            }
            _ => {}
        }
    }
    assert_eq!((settled, returned), (1, 1));
    assert!(report.cleanup_errors.is_empty());
}

#[tokio::test]
async fn queued_expansion_is_frozen_and_prepared_messages_are_literal() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    let prompts = fixture.host.config_root().join("prompts");
    fs::create_dir_all(&prompts).unwrap();
    let template = prompts.join("next.md");
    fs::write(&template, "OLD $1").unwrap();
    fixture.control.reload_resources().await.unwrap();
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    fixture
        .control
        .submit(
            Delivery::FollowUp,
            prompt("/next ARG"),
            meta("never model content"),
        )
        .unwrap();
    fixture
        .control
        .submit(
            Delivery::FollowUp,
            UserInput::Message(Message::user_input("/next literal".into(), [])),
            meta("also private"),
        )
        .unwrap();
    fs::write(&template, "NEW $1").unwrap();
    fixture.control.reload_resources().await.unwrap();
    model.release();
    settle(&mut fixture.control).await;
    model.wait_calls(2).await;
    assert_eq!(
        model.requests.lock().unwrap()[1].messages.last().unwrap(),
        &Message::user_input("OLD ARG".into(), [])
    );
    model.release();
    settle(&mut fixture.control).await;
    model.wait_calls(3).await;
    assert_eq!(
        model.requests.lock().unwrap()[2].messages.last().unwrap(),
        &Message::user_input("/next literal".into(), [])
    );
    model.release();
    settle(&mut fixture.control).await;
}

#[tokio::test]
async fn unread_return_capacity_is_reserved_before_more_effects() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    for _ in 1..MAX_ADMISSIONS {
        fixture
            .control
            .submit(Delivery::FollowUp, prompt("queued"), meta("queued"))
            .unwrap();
    }
    fixture.control.clear_queue();
    let rejected = fixture
        .control
        .submit(Delivery::FollowUp, prompt("kept"), meta("kept"))
        .unwrap_err();
    assert_eq!(rejected.metadata.literal, "kept");
    assert!(matches!(rejected.input, UserInput::Prompt { text, .. } if text == "kept"));
    assert!(rejected.reason.to_string().contains("capacity"));
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    let mut returned = 0;
    while returned < MAX_ADMISSIONS - 1 {
        if let ControlUpdate::Returned(_) = fixture.control.next().await {
            returned += 1;
        }
    }
    assert!(
        fixture
            .control
            .submit(Delivery::FollowUp, prompt("newly admitted"), meta("new"))
            .is_ok()
    );
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn queue_distinguishes_transferred_steering_still_in_inbox_from_claimed_custody() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    let operation = fixture.control.current_operation().unwrap();
    let id = fixture
        .control
        .submit(
            Delivery::Steer(operation),
            prompt("steer"),
            meta("original"),
        )
        .unwrap();
    assert!(fixture.control.queued_inputs(10)[0].withdrawable);
    // Hold the transferred ticket outside the inbox, as the Core commit owner
    // does after freeze, before the Pending receipt necessarily changes.
    let inbox = fixture.control.active.as_ref().unwrap().inbox.clone();
    let mut claimed = inbox.take_uncommitted();
    assert_eq!(claimed.len(), 1);
    let queue = fixture.control.queued_inputs(10);
    assert_eq!(queue[0].id, id);
    assert!(!queue[0].withdrawable);
    inbox.push_prepared(claimed.pop().unwrap());
    assert!(fixture.control.queued_inputs(10)[0].withdrawable);
    fixture.control.clear_queue();
    assert!(fixture.control.queued_inputs(10).is_empty());
    model.release();
    let (returned, _) = settle(&mut fixture.control).await;
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].id, id);
    assert!(matches!(returned[0].reason, ReturnReason::Cleared));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn queued_projection_and_clear_share_custody_without_stopping_the_running_root() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    let operation = fixture.control.current_operation().unwrap();
    let steering = fixture
        .control
        .submit(
            Delivery::Steer(operation),
            UserInput::Prompt {
                text: "α steering 🦀\nremaining".into(),
                attachments: vec![crate::attachments::AttachmentSource::Text(
                    crate::attachments::TextFile {
                        name: "owned.txt".into(),
                        text: "immutable literal source".into(),
                    },
                )],
            },
            meta("original steering caret/source"),
        )
        .unwrap();
    let mut message = Message::user_input("follow ".into(), []);
    message.content.push(Content::Text("up 🦀".into()));
    let follow_up = fixture
        .control
        .submit(
            Delivery::FollowUp,
            UserInput::Message(message.clone()),
            meta("original follow-up"),
        )
        .unwrap();
    let queue = fixture.control.queued_inputs(3);
    assert_eq!(
        queue.iter().map(|item| item.id).collect::<Vec<_>>(),
        [steering, follow_up]
    );
    assert_eq!(
        (&*queue[0].preview, queue[0].truncated, queue[0].attachments),
        ("α s", true, 1)
    );
    assert_eq!(
        (&*queue[1].preview, queue[1].truncated, queue[1].attachments),
        ("fol", true, 0)
    );
    assert_eq!(fixture.control.queued_inputs(0)[0].preview, "");
    assert!(fixture.control.queued_inputs(0)[0].truncated);
    assert_eq!(
        fixture.control.queued_inputs(100)[1].preview,
        "follow up 🦀"
    );
    let state = fixture.control.state();
    assert_eq!((state.pending_steering, state.pending_follow_ups), (1, 1));
    fixture.control.clear_queue();
    assert!(fixture.control.queued_inputs(100).is_empty());
    let mut returned = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while returned.len() < 2 {
            match fixture.control.next().await {
                ControlUpdate::Returned(input) => returned.push(input),
                ControlUpdate::Settled(_) => panic!("clearing the queue must not stop the root"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    returned.sort_by_key(|input| input.id);
    assert_eq!(returned[0].id, steering);
    assert_eq!(
        returned[0].metadata.literal,
        "original steering caret/source"
    );
    assert!(matches!(&returned[0].input,
        UserInput::Prompt { text, attachments }
        if text == "α steering 🦀\nremaining"
            && matches!(&attachments[..], [crate::attachments::AttachmentSource::Text(file)]
                if file.name == "owned.txt" && file.text == "immutable literal source")));
    assert_eq!(returned[1].id, follow_up);
    assert_eq!(returned[1].metadata.literal, "original follow-up");
    assert!(matches!(&returned[1].input, UserInput::Message(original) if original == &message));
    assert!(
        returned
            .iter()
            .all(|input| matches!(input.reason, ReturnReason::Cleared))
    );
    assert_eq!(fixture.control.current_operation(), Some(operation));
    assert!(!fixture.control.state().stop_requested);
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    model.release();
    let (returned, settlement) = settle(&mut fixture.control).await;
    assert!(returned.is_empty());
    assert_eq!(settlement.accepted.len(), 1);
    assert_eq!(settlement.accepted[0].metadata.literal, "root");
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.control.session().view().unwrap().turns().len(), 1);
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn ordinary_nonzero_shell_does_not_withdraw_explicit_followups() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .shell("exit 7".into(), true, meta("shell"))
        .map_err(|(_, error)| error)
        .unwrap();
    fixture
        .control
        .submit(
            Delivery::FollowUp,
            prompt("deliberate next"),
            meta("followup"),
        )
        .unwrap();
    let (_, shell) = settle(&mut fixture.control).await;
    assert!(matches!(shell.outcome, OperationOutcome::Shell(Ok(output)) if output.is_error));
    assert_eq!(shell.metadata.unwrap().literal, "shell");
    model.wait_calls(1).await;
    model.release();
    let (returned, next) = settle(&mut fixture.control).await;
    assert!(returned.is_empty());
    assert_eq!(next.accepted[0].metadata.literal, "followup");
}

#[tokio::test]
async fn user_command_reuses_shell_admission_share_and_cancellation_custody() {
    let model = Model::new(1);
    let mut fixture = Fixture::new(model, false);
    // Exercise literal argv without making the settlement watchdog depend on
    // the host inspecting and launching a newly created executable script.
    let print_argv = "printf '<%s>\\n' \"$@\"";
    fs::create_dir_all(fixture.host.config_root()).unwrap();
    let commands = serde_json::json!({
        "commands": {
            "check": {
                "description": "literal argv",
                "program": "/bin/sh",
                "args": ["-c", print_argv, "argv-fixture", "fixed"],
                "share_with_model": true
            },
            "quiet": {
                "description": "excluded argv",
                "program": "/bin/sh",
                "args": ["-c", print_argv, "argv-fixture", "quiet"],
                "share_with_model": false
            },
            "wait": {
                "description": "bounded cancellation",
                "program": "sleep",
                "args": ["30"],
                "share_with_model": false
            }
        }
    });
    fs::write(
        fixture.host.config_root().join("commands.json"),
        commands.to_string(),
    )
    .unwrap();
    fixture.control.reload_resources().await.unwrap();
    fixture
        .control
        .command(
            "check",
            &["a b".into(), "$(touch nope)".into(), "x'y".into()],
            meta("check literal"),
        )
        .map_err(|(_, error)| error)
        .unwrap();
    let (_, settled) = settle(&mut fixture.control).await;
    let OperationOutcome::Shell(Ok(output)) = settled.outcome else {
        panic!("expected observed command result");
    };
    assert!(!output.is_error, "{output:?}");
    assert_eq!(
        output.value["stdout"],
        "<fixed>\n<a b>\n<$(touch nope)>\n<x'y>\n"
    );
    assert_eq!(settled.metadata.unwrap().literal, "check literal");
    assert!(!fixture.root.join("nope").exists());
    let original_manifest = commands.to_string();
    let mut edited = commands.clone();
    edited["commands"]["check"]["description"] = "changed after load".into();
    fs::write(
        fixture.host.config_root().join("commands.json"),
        edited.to_string(),
    )
    .unwrap();
    fixture
        .control
        .command("check", &[], meta("stale literal"))
        .map_err(|(_, error)| error)
        .unwrap();
    let (_, settled) = settle(&mut fixture.control).await;
    assert_eq!(settled.metadata.unwrap().literal, "stale literal");
    assert!(
        matches!(settled.outcome, OperationOutcome::NotDispatched(error)
        if error.to_string().contains("changed since it was loaded"))
    );
    assert!(!fixture.control.is_busy());
    fs::write(
        fixture.host.config_root().join("commands.json"),
        &original_manifest,
    )
    .unwrap();
    fixture.control.reload_resources().await.unwrap();
    fixture
        .control
        .command("missing", &[], meta("unknown literal"))
        .map_err(|(_, error)| error)
        .unwrap();
    let (_, settled) = settle(&mut fixture.control).await;
    assert_eq!(settled.metadata.unwrap().literal, "unknown literal");
    assert!(
        matches!(settled.outcome, OperationOutcome::NotDispatched(error)
        if error.to_string().contains("unknown user command"))
    );
    assert!(!fixture.control.is_busy());
    assert!(
        fixture
            .control
            .session()
            .view()
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(
                entry,
                ion_core::SessionEntry::UserShellAdmitted {
                    command,
                    exclude_from_context: false,
                    ..
                } if command.contains("'fixed'") && command.contains("'$(touch nope)'")
            ))
    );

    fixture
        .control
        .command("quiet", &[], meta("quiet literal"))
        .map_err(|(_, error)| error)
        .unwrap();
    settle(&mut fixture.control).await;
    assert!(
        fixture
            .control
            .session()
            .view()
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(
                entry,
                ion_core::SessionEntry::UserShellAdmitted {
                    exclude_from_context: true,
                    ..
                }
            ))
    );

    fixture
        .control
        .command("wait", &[], meta("wait literal"))
        .map_err(|(_, error)| error)
        .unwrap();
    let (metadata, error) = fixture
        .control
        .command("check", &[], meta("busy literal"))
        .unwrap_err();
    assert_eq!(metadata.literal, "busy literal");
    assert!(
        error.to_string().contains("active work or pending inputs"),
        "{error:#}"
    );
    fixture.control.request_stop();
    let (_, settled) = settle(&mut fixture.control).await;
    assert!(matches!(
        settled.outcome,
        OperationOutcome::NotDispatched(_)
    ));
    assert_eq!(settled.metadata.unwrap().literal, "wait literal");
    assert!(!fixture.control.is_busy());
}

#[tokio::test]
async fn owner_drop_requests_stop_and_core_retains_the_actual_task() {
    let model = Model::new(1);
    let fixture = Fixture::new(model.clone(), false);
    let session = fixture.control.session().clone();
    let mut setup = crate::CodingApplication::new(fixture.host.clone(), None)
        .setup(
            session.clone(),
            fixture.selected.clone(),
            None,
            None,
            fixture.host.resources(session.cwd().unwrap()).unwrap(),
        )
        .unwrap();
    setup.runtime.agent = fixture.control.agent().clone();
    let mut control = setup.into_control::<Metadata>();
    control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    let steering = control.steering().unwrap();
    drop(control);
    assert!(
        steering
            .submit(Message::user_input("too late".into(), []), meta("late"))
            .is_err()
    );
    session.shutdown().await.unwrap();
    assert!(session.view().unwrap().entries.iter().any(|entry| matches!(
        entry,
        ion_core::SessionEntry::TurnEnded {
            reason: ion_core::TurnEndReason::Cancelled,
            ..
        }
    )));
}

#[tokio::test]
async fn panic_blocks_reuse_and_preserves_primary_and_cleanup_failures() {
    let mut model = Model::new(1);
    Arc::get_mut(&mut model).unwrap().panic = true;
    let mut fixture = Fixture::new(model.clone(), false);
    fixture
        .control
        .submit(Delivery::Start, prompt("root"), meta("root"))
        .unwrap();
    model.wait_calls(1).await;
    model.release();
    let (_, settlement) = settle(&mut fixture.control).await;
    assert!(matches!(
        settlement.outcome,
        OperationOutcome::Turn(Err(AgentError::Session(SessionError::Operation(
            ion_core::OperationError::TaskFailed(_)
        ))))
    ));
    let rejected = fixture
        .control
        .submit(Delivery::Start, prompt("do not retry"), meta("kept"))
        .unwrap_err();
    assert_eq!(rejected.metadata.literal, "kept");
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    assert!(fixture.control.new_session().await.is_err());
    assert!(
        fixture
            .control
            .submit(
                Delivery::FollowUp,
                prompt("no panic retry"),
                meta("kept too")
            )
            .is_err()
    );
    let report = fixture.control.shutdown().await;
    assert!(matches!(
        report.cleanup_errors.as_slice(),
        [ShutdownError::Session(SessionError::Operation(
            ion_core::OperationError::TaskFailed(_)
        ))]
    ));
}
