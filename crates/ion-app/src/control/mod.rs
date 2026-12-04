//! Shared input custody and lifecycle control. Core owns every execution task.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use ion_ai::Message;
use ion_core::{
    AgentError, AgentEvent, InputBudget, InputReceipt, InputReservation, InputStatus, Operation,
    PreparedInput, SessionError, SteeringInbox, ToolOutput,
};
use serde::Serialize;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::{SessionSetup, attachments::AttachmentSource, question::TurnStopScope};

mod admission;
pub use admission::preflight_messages;
mod completion;
pub use completion::CompletionTargetPlan;
mod custody;
use custody::{
    AdmissionObservations, Custody, Input, InputContent, InputState, PendingInput, SnapshotValue,
    turn_observer,
};
mod input;
mod mcp;
mod question;
mod shell;
mod snapshot;
pub use snapshot::*;
mod steering;
pub use steering::*;
use steering::{SteeringMonitor, SteeringTarget};
#[cfg(test)]
mod tests;
mod types;
pub use types::*;
mod wake;
pub use wake::{WakeRecovery, WakeTarget};

const MAX_ADMISSIONS: usize = 64;
const OBSERVATION_CAPACITY: usize = 64;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
fn identity() -> u64 {
    NEXT_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("Host identity exhausted")
}

/// Host preparation custody, not another Core operation owner. Metadata and
/// originals never enter the worker output. Durable submissions return Core's
/// actual handle and admission fact; native root preflight returns a cold executor.
struct Admitting<M> {
    operation: OperationId,
    stop: CancellationToken,
    inbox: Arc<SteeringInbox<InputId>>,
    turn_stop: Option<crate::question::TurnStopBinding>,
    prior_stop_requested: bool,
    payload: AdmissionPayload<M>,
    observations: Arc<AdmissionObservations>,
    work: crate::preparation::Preparation<AdmissionOutput>,
}
enum AdmissionPayload<M> {
    Request {
        id: InputId,
        key: ion_core::RequestKey,
        original: UserInput,
        metadata: SnapshotValue<M>,
        reservation: InputReservation,
        inflight: InputReservation,
    },
    Recovery {
        point: ion_core::RecoveryPoint,
        metadata: SnapshotValue<M>,
        reservation: InputReservation,
    },
    Shell {
        metadata: SnapshotValue<M>,
        reservation: InputReservation,
    },
    Completion,
}
enum AdmissionOutput {
    Request(ion_core::RequestSubmission),
    Recovery {
        point: ion_core::RecoveryPoint,
        work: Operation<String, AgentError>,
    },
    Completion(Option<ion_core::CompletionSubmission>),
    Shell {
        command: String,
        exclude_from_context: bool,
        remapped: bool,
        prepared: crate::PreparedShell,
    },
}

struct Active<M> {
    id: OperationId,
    turn: Option<u64>,
    root: Option<InputId>,
    work: Work,
    inbox: Arc<SteeringInbox<InputId>>,
    automated: bool,
    metadata: Option<(M, InputReservation)>,
    /// Exact root stop bound to question custody while this Turn owns control.
    turn_stop: Option<TurnStopScope>,
}
enum ActivityRetention {
    Retain,
    Discard,
}

enum Work {
    Turn(Operation<String, AgentError>),
    Compact(Operation<bool, AgentError>),
    Shell(Operation<ToolOutput, SessionError>),
}
impl Work {
    fn stop(&self) {
        match self {
            Self::Turn(w) => w.request_stop(),
            Self::Compact(w) => w.request_stop(),
            Self::Shell(w) => w.request_stop(),
        }
    }
    async fn join(&mut self) -> OperationOutcome {
        match self {
            Self::Turn(w) => OperationOutcome::Turn(w.await),
            Self::Compact(w) => OperationOutcome::Compact(w.await),
            Self::Shell(w) => OperationOutcome::Shell(w.await),
        }
    }
}

/// One controlling owner, independent of passive clients. All asynchronous waits borrow retained handles; dropping
/// a next/shutdown future cannot discard a transition, error, or recoverable input.
pub struct SessionControl<M = ()> {
    pub(crate) setup: SessionSetup,
    pub(crate) completions: Arc<crate::completion::CompletionReceiver>,
    pub(crate) binding: Option<crate::binding::BindingWork>,
    custody: Arc<Mutex<Custody<M>>>,
    budget: InputBudget,
    input_changes: Arc<tokio::sync::Notify>,
    active: Option<Active<M>>,
    admitting: Option<Admitting<M>>,
    preparing: Option<(InputId, crate::preparation::Preparation<ion_ai::Message>)>,
    /// An initial prompt has operation identity even while its images prepare.
    starting: Option<(InputId, OperationId)>,
    mcp_reconnect: Option<mcp::Reconnect<M>>,
    observations: broadcast::Sender<Observation>,
    observer: ControlObserver,
    shell_output: bool,
    stop_requested: bool,
    closed: bool,
    cleanup_errors: Vec<ShutdownError>,
    shutdown_application: Option<Arc<crate::ApplicationOwner>>,
    join_retirements: bool,
    pub(crate) owner: uuid::Uuid,
    question_changes: Option<watch::Receiver<u64>>,
    question_seen: u64,
    snapshot_sequence: u64,
    shutdown_complete: bool,
}
fn lock<M>(custody: &Mutex<Custody<M>>) -> custody::Guard<'_, M> {
    custody::Guard::new(custody)
}

impl<M: Serialize + Send + 'static> SessionControl<M> {
    pub(crate) fn from_setup(setup: SessionSetup, owns_application: bool) -> Self {
        let shutdown_application = owns_application.then(|| setup.owner()).flatten();
        let join_retirements = owns_application || !setup.has_shared_retirements();
        let (observations, receiver) = broadcast::channel(OBSERVATION_CAPACITY);
        let owner = uuid::Uuid::now_v7();
        let completions = crate::completion::CompletionReceiver::new(setup.session.id());
        completions.set_policy(setup.initial_completion_delivery);
        if let Some(application) = setup.owner() {
            application.completions().register(owner, &completions);
        }
        let question_changes = setup.questions.as_ref().map(|questions| {
            questions
                .bind_control(owner, setup.session.id())
                .expect("question custody is owned by one SessionSetup");
            questions.subscribe()
        });
        let question_seen = question_changes
            .as_ref()
            .map_or(0, |changes| *changes.borrow());
        Self {
            setup,
            completions,
            binding: None,
            custody: Arc::new(Mutex::new(Custody::default())),
            budget: InputBudget::default(),
            input_changes: Arc::new(tokio::sync::Notify::new()),
            active: None,
            admitting: None,
            preparing: None,
            starting: None,
            mcp_reconnect: None,
            observations,
            shell_output: false,
            observer: ControlObserver {
                receiver,
                suppress: false,
                initial: false,
            },
            stop_requested: false,
            closed: false,
            cleanup_errors: Vec::new(),
            shutdown_application,
            join_retirements,
            owner,
            question_changes,
            question_seen,
            snapshot_sequence: 0,
            shutdown_complete: false,
        }
    }

    /// Include provisional direct-shell bytes in activity for a local UI.
    pub fn with_shell_output(mut self) -> Self {
        self.shell_output = true;
        self
    }

    pub fn observe(&self) -> ControlObserver {
        ControlObserver {
            receiver: self.observations.subscribe(),
            suppress: true,
            initial: true,
        }
    }
    pub fn current_operation(&self) -> Option<OperationId> {
        self.active
            .as_ref()
            .map(|active| active.id)
            .or_else(|| self.admitting.as_ref().map(|admission| admission.operation))
            .or(self.starting.map(|(_, id)| id))
    }
    /// The current operation eligible for local steering.
    /// A pending durable admission has a stop identity but no steering target.
    pub fn steering_operation(&self) -> Option<OperationId> {
        if self.closed || self.stop_requested {
            return None;
        }
        if let Some(active) = &self.active {
            return match &active.work {
                Work::Turn(operation) if !operation.fence().is_finished() => Some(active.id),
                _ => None,
            };
        }
        self.starting.map(|(_, operation)| operation)
    }

    pub fn is_busy(&self) -> bool {
        self.state().busy
    }
    /// Derive client status from this owner rather than parallel frontend flags.
    pub fn state(&self) -> ControlState {
        self.reconcile_admissions();
        let custody = lock(&self.custody);
        self.state_with(&custody)
    }
    /// Sample live stop targets, including preparation and unadmitted wakes.
    pub fn stop_target(&self) -> Option<StopTarget> {
        self.reconcile_admissions();
        let custody = lock(&self.custody);
        let state = self.state_with(&custody);
        let foreground = state.busy || state.binding.is_some();
        (foreground || state.pending_wake).then(|| StopTarget {
            owner: self.owner,
            session: self.session().id(),
            operation: state.operation.map(|operation| operation.id),
            binding: state.binding,
            reconnect: state.mcp_reconnect.map(|reconnect| reconnect.id),
            inputs: custody.inputs.keys().copied().collect(),
            wake_only: !foreground,
        })
    }

    fn state_with(&self, custody: &Custody<M>) -> ControlState {
        let active_root = self.active.as_ref().and_then(|active| active.root);
        let mut pending_steering = 0;
        let mut pending_follow_ups = 0;
        for (_, input, _) in custody.queued_inputs(active_root) {
            match input.delivery {
                Delivery::Steer(_) => pending_steering += 1,
                Delivery::FollowUp => pending_follow_ups += 1,
                Delivery::Start => {}
            }
        }
        ControlState {
            operation: self
                .active
                .as_ref()
                .map(|active| OperationState {
                    id: active.id,
                    turn: self.active_turn(active, custody),
                    kind: match active.work {
                        Work::Turn(_) => OperationKind::Turn,
                        Work::Compact(_) => OperationKind::Compact,
                        Work::Shell(_) => OperationKind::Shell,
                    },
                })
                .or_else(|| {
                    self.admitting.as_ref().map(|admission| OperationState {
                        id: admission.operation,
                        turn: None,
                        kind: if matches!(&admission.payload, AdmissionPayload::Shell { .. }) {
                            OperationKind::Shell
                        } else {
                            OperationKind::Turn
                        },
                    })
                })
                .or_else(|| {
                    self.starting.map(|(_, id)| OperationState {
                        id,
                        turn: None,
                        kind: OperationKind::Turn,
                    })
                }),
            binding: self
                .binding
                .as_ref()
                .map(crate::binding::BindingWork::operation),
            mcp_reconnect: self
                .mcp_reconnect
                .as_ref()
                .map(|reconnect| McpReconnectState {
                    id: reconnect.id,
                    stop_requested: reconnect.work.is_stopped(),
                }),
            busy: self.binding_running()
                || self.mcp_reconnect.is_some()
                || self.active.is_some()
                || self.admitting.is_some()
                || self.starting.is_some()
                || self.preparing.is_some()
                || !custody.inputs.is_empty()
                || self.wake_is_runnable(custody),
            completion_delivery: self.completion_delivery(),
            preparing_input: self.preparing.is_some() || self.admitting.is_some(),
            pending_wake: self.completion_changes().has_pending_wake(),
            pending_steering,
            pending_follow_ups,
            stop_requested: self.stop_requested,
            closed: self.closed,
            shutdown_complete: self.shutdown_complete && self.shutdown_application.is_none(),
        }
    }
    fn active_turn(&self, active: &Active<M>, custody: &Custody<M>) -> Option<u64> {
        active.turn.or_else(|| {
            active
                .root
                .and_then(|id| custody.inputs.get(&id))
                .and_then(|input| input.acceptance().map(|accepted| accepted.turn))
        })
    }
    fn reconcile_admissions(&self) {
        if let Some(active) = &self.active {
            self.reconcile_active(active);
        }
    }

    fn reconcile_active(&self, active: &Active<M>) {
        // Drain steering first, then sample the root: a committed steer must
        // never become visible in Host custody ahead of its committed root.
        let acknowledgements = active.inbox.take_committed();
        let mut custody = lock(&self.custody);
        if let Some(root) = active.root
            && let Some(InputContent::Transferred { receipt, operation }) = custody
                .inputs
                .get(&root)
                .and_then(Input::pending)
                .map(|pending| &pending.content)
            && let InputStatus::Committed(commit) = receipt.status()
        {
            assert_eq!(commit.session, self.session().id());
            let operation = *operation;
            custody.accept(root, operation, commit.turn);
        }
        for acknowledgement in &acknowledgements {
            let InputStatus::Committed(commit) = acknowledgement.receipt().status() else {
                unreachable!("Core queues only committed acknowledgements")
            };
            assert_eq!(commit.session, self.session().id());
            let id = custody
                .inputs
                .iter()
                .find_map(|(&id, input)| {
                    let InputContent::Transferred { receipt, .. } = &input.pending()?.content
                    else {
                        return None;
                    };
                    receipt.same_input(acknowledgement.receipt()).then_some(id)
                })
                .expect("Core acknowledgement retains its exact Host input identity");
            custody.accept(id, active.id, commit.turn);
        }
        drop(custody);
        drop(acknowledgements);
    }

    fn work_stop(&self) -> CancellationToken {
        self.background()
            .map_or_else(CancellationToken::new, |owner| owner.work_stop())
    }
    fn ensure_host_replaceable(&self) -> Result<()> {
        if let Some(owner) = self.background() {
            owner.ensure_open()?;
        }
        ensure!(!self.closed, "session control is closed");
        ensure!(
            self.binding.is_none()
                && self.active.is_none()
                && self.admitting.is_none()
                && self.starting.is_none()
                && self.preparing.is_none()
                && self.mcp_reconnect.is_none()
                && lock(&self.custody).inputs.is_empty(),
            "session control has active work or pending inputs"
        );
        ensure!(
            !lock(&self.custody)
                .updates
                .iter()
                .any(|update| update.with(|update| matches!(
                    update,
                    ControlUpdate::RequestAdmission(_)
                        | ControlUpdate::RecoveryAdmission(_)
                        | ControlUpdate::Returned(_)
                        | ControlUpdate::Unresolved(_)
                        | ControlUpdate::Settled(_)
                        | ControlUpdate::McpReconnectFinished(_)
                ))),
            "drain returned inputs and settlements before replacing the binding or starting new work"
        );
        Ok(())
    }

    pub(crate) fn ensure_replaceable(&self) -> Result<()> {
        self.ensure_host_replaceable()?;
        // Surface Core's closed/panic/unknown-effect state before acknowledging
        // replacement or new work, including work started by another embedder.
        let _idle = self.setup.session.reserve_idle()?;
        Ok(())
    }

    fn binding_running(&self) -> bool {
        self.binding
            .as_ref()
            .is_some_and(crate::binding::BindingWork::is_running)
    }

    /// Binding native preflight owns its Core leases on the blocking worker.
    /// Host checks here must not obtain a Session lease or touch its Store.
    pub(crate) fn ensure_binding_start(&self, reload: bool) -> Result<()> {
        if reload {
            if let Some(owner) = self.background() {
                owner.ensure_open()?;
            }
            ensure!(!self.closed, "session control is closed");
            ensure!(
                self.binding.is_none(),
                "join or take the previous binding result first"
            );
        } else {
            self.ensure_host_replaceable()?;
        }
        ensure!(
            lock(&self.custody).occupied < MAX_ADMISSIONS,
            "session result/admission capacity is full"
        );
        Ok(())
    }

    pub(crate) fn reserve_binding_result(&mut self) -> Result<()> {
        let mut custody = lock(&self.custody);
        ensure!(
            custody.occupied < MAX_ADMISSIONS,
            "session result/admission capacity is full"
        );
        custody.occupied += 1;
        Ok(())
    }

    pub(crate) fn release_binding_result(&mut self) {
        let mut custody = lock(&self.custody);
        custody.occupied = custody
            .occupied
            .checked_sub(1)
            .expect("binding result retains its reserved slot");
    }

    async fn drive(&mut self, activity: ActivityRetention) -> Option<Observation> {
        enum Progress {
            Binding(Result<crate::binding::BindingDelta>),
            Admitted(Result<AdmissionOutput>),
            Prepared(Result<Message>),
            Settled(OperationOutcome),
            McpReconnected(Result<crate::McpReconnectReport>),
            Activity(Observation),
            Question,
            Input,
        }
        if !self.binding_running()
            && self.admitting.is_none()
            && self.preparing.is_none()
            && self.active.is_none()
            && self.mcp_reconnect.is_none()
        {
            return None;
        }
        // Preparation and newly queued intent precede activity, so a busy stream
        // cannot starve admission. Drain ready observations before completion.
        let progress = tokio::select! {
            biased;
            result = async { self.binding.as_mut().expect("enabled binding preparation").join().await },
                if self.binding_running() => Progress::Binding(result),
            result = async { self.admitting.as_mut().expect("enabled admission").work.join().await },
                if self.admitting.is_some() => Progress::Admitted(result),
            result = async { self.preparing.as_mut().expect("enabled preparation").1.join().await },
                if self.preparing.is_some() => Progress::Prepared(result),
            result = async { self.mcp_reconnect.as_mut().expect("enabled MCP reconnect").work.join().await },
                if self.mcp_reconnect.is_some() => Progress::McpReconnected(result),
            () = self.input_changes.notified() => Progress::Input,
            Some(observation) = self.observer.next(), if self.admitting.is_none() => Progress::Activity(observation),
            result = async { self.active.as_mut().expect("enabled operation").work.join().await },
                if self.active.is_some() => Progress::Settled(result),
            Some(()) = async {
                self.question_changes.as_mut().expect("enabled question observer").changed().await.ok()
            }, if self.question_changes.is_some() && self.admitting.is_none() => Progress::Question,
        };
        // No await after consuming either completion until it is safely retained.
        self.reconcile_admissions();
        match progress {
            Progress::Binding(result) => self.finish_binding(result),
            Progress::Admitted(result) => self.finish_admission(result),
            Progress::Prepared(result) => self.finish_preparation(result),
            Progress::Settled(result) => self.finish_operation(result, activity),
            Progress::McpReconnected(result) => self.finish_mcp_reconnect(result),
            Progress::Activity(observation) => return Some(observation),
            Progress::Question | Progress::Input => {}
        }
        self.advance();
        None
    }

    fn finish_operation(&mut self, outcome: OperationOutcome, activity: ActivityRetention) {
        lock(&self.custody).steering_target = None;
        let active = self.active.take().expect("retained Core operation");
        self.reconcile_active(&active);
        let failed = outcome.failed();
        if failed {
            self.completions
                .revoke(ion_core::CompletionRevocation::OperationFailed);
        }
        self.clear_turn_stop(active.turn_stop);
        // Publication can race the select's earlier observer poll. The joined
        // operation has finished publishing: retain its bounded ready tail before
        // settlement, using the same lag/suffix filtering as ordinary intake.
        // Snapshot maintenance and shutdown may discard activity instead.
        if matches!(activity, ActivityRetention::Retain) {
            let mut custody = lock(&self.custody);
            while let Some(observation) = self.observer.try_next() {
                custody.push_update(ControlUpdate::Activity(observation));
            }
        }
        // Start the next Turn with a fresh receiver. Intentional discard is
        // not a gap in a delivered stream and must not enqueue any activity.
        self.observer = ControlObserver {
            receiver: self.observations.subscribe(),
            suppress: false,
            initial: false,
        };
        let returned: Vec<_> = active
            .inbox
            .take_uncommitted()
            .into_iter()
            .map(|input| {
                let (_, id, reservation) = input.into_parts();
                drop(reservation);
                id
            })
            .collect();
        self.reconcile_active(&active);
        let mut custody = lock(&self.custody);
        for id in returned {
            custody.return_input(
                id,
                if self.stop_requested {
                    ReturnReason::Stopped
                } else {
                    ReturnReason::TurnEnded
                },
            );
        }
        // Even a failed publisher can leave positive receipts. Recover only
        // those facts, in their durable order; queue absence proves nothing.
        let dispositions: Vec<_> = custody
            .inputs
            .iter()
            .filter_map(|(&id, input)| {
                let InputContent::Transferred { receipt, operation } = &input.pending()?.content
                else {
                    return None;
                };
                assert_eq!(*operation, active.id);
                Some((id, receipt.status()))
            })
            .collect();
        let mut positive: Vec<_> = dispositions
            .iter()
            .filter_map(|(id, status)| {
                let InputStatus::Committed(commit) = status else {
                    return None;
                };
                Some((*commit, *id, active.id))
            })
            .collect();
        positive.sort_by_key(|(commit, _, _)| commit.entry);
        for (commit, id, operation) in positive {
            assert_eq!(commit.session, self.session().id());
            custody.accept(id, operation, commit.turn);
        }
        let turn = self.active_turn(&active, &custody);
        let start = active
            .root
            .filter(|id| custody.inputs[id].delivery == Delivery::Start);
        for (id, status) in dispositions {
            if matches!(status, InputStatus::Committed(_)) {
                continue;
            }
            if status == InputStatus::NotAccepted {
                custody.return_input(
                    id,
                    if self.stop_requested {
                        ReturnReason::Stopped
                    } else {
                        ReturnReason::NotAccepted
                    },
                );
            } else {
                custody.unresolved(id, self.session().id());
            }
        }
        let accepted = custody.take_accepted();
        assert!(
            active
                .root
                .is_none_or(|root| !custody.inputs.contains_key(&root)),
            "joined root custody is resolved by its receipt"
        );
        if failed {
            for pending in custody.inputs.values_mut().filter_map(Input::pending_mut) {
                pending.withdraw(ReturnReason::PredecessorFailed);
            }
        }
        let (metadata, reservation) = match active.metadata {
            Some((metadata, reservation)) => (Some(metadata), Some(reservation)),
            None => (None, None),
        };
        custody.push_update(ControlUpdate::Settled(Settlement {
            start,
            operation: active.id,
            turn,
            automated: active.automated,
            outcome,
            stop_requested: self.stop_requested,
            accepted,
            metadata,
            reservation,
        }));
        drop(custody);
        if failed && let Some((_, preparation)) = &self.preparing {
            preparation.request_stop();
        }
    }

    /// Return custody updates before polling live activity, retaining an operation's
    /// ready activity tail ahead of its settlement. There is no background Host
    /// execution loop; Core and preparation continue independently.
    pub async fn next(&mut self) -> ControlUpdate<M> {
        loop {
            self.advance();
            if let Some(update) = self.take_update() {
                return update;
            }
            if self.admitting.is_none() && self.take_question_change() {
                return ControlUpdate::QuestionChanged;
            }
            if !self.is_busy() {
                return ControlUpdate::Idle;
            }
            // drive retains every completion before it can yield. Selecting away
            // from it only abandons a borrowed wait, never a task or local outcome.
            if let Some(observation) = self.drive(ActivityRetention::Retain).await {
                // Newly discovered commit receipts precede this progress item.
                lock(&self.custody).push_update(ControlUpdate::Activity(observation));
            }
        }
    }

    /// Drive and claim the joined result of one explicit Start on this control.
    /// For a keyed request, first obtain its `RequestAdmission::Started`;
    /// this wait does not claim the admission decision itself.
    ///
    /// This skips live display activity. On transfer it also retires the
    /// Start's queued input, dispatch, and acceptance notices. Other queued
    /// updates stay in order, and independent observers are unaffected.
    /// Dropping the wait does not request Stop or claim any result. Use
    /// `request_stop` and wait again to stop and join.
    ///
    /// Returns an error if the ID is not an eligible Start or its terminal
    /// result has already been taken (including via `next` or `take_update`).
    pub async fn wait_turn(&mut self, id: InputId) -> Result<TurnResult<M>> {
        let pending_root = |control: &Self| {
            control.starting.is_some_and(|(root, _)| root == id)
                || control
                    .active
                    .as_ref()
                    .is_some_and(|active| active.root == Some(id))
        };
        loop {
            {
                let mut custody = lock(&self.custody);
                if let Some(result) = custody.take_turn(id) {
                    return Ok(result);
                }
                ensure!(
                    pending_root(self)
                        && custody
                            .inputs
                            .get(&id)
                            .is_some_and(|input| input.delivery == Delivery::Start),
                    "no pending or unclaimed Start result for {id:?}"
                );
            }
            self.advance();
            // Advance can return a withdrawn Start without any task to join.
            if pending_root(self) {
                drop(self.drive(ActivityRetention::Discard).await);
            }
        }
    }

    /// Drive and claim the joined result of a recovery already admitted on
    /// this control. This never admits work or accepts another input.
    ///
    /// Skips provisional activity while waiting; queued updates other than
    /// the matching settlement retain their order. Independent observers are
    /// unaffected. Dropping the wait does not request Stop or claim a result.
    /// To stop active recovery, call `request_stop` and wait for settlement.
    /// A foreign admission or already-claimed settlement is an error.
    pub async fn wait_recovery(&mut self, admission: &RecoveryAdmission) -> Result<Settlement<M>> {
        let operation = admission.operation();
        let turn = Some(admission.point().turn);
        loop {
            let update = lock(&self.custody).take_matching(|update| {
                matches!(update, ControlUpdate::Settled(result)
                    if result.operation == operation && result.turn == turn)
            });
            if let Some(ControlUpdate::Settled(result)) = update {
                return Ok(result);
            }
            ensure!(
                self.active
                    .as_ref()
                    .is_some_and(|active| active.id == operation && active.turn == turn),
                "no pending or unclaimed recovery result for {operation:?}"
            );
            self.advance();
            drop(self.drive(ActivityRetention::Discard).await);
        }
    }

    /// Close admission and request stop without waiting or consuming results.
    pub fn request_shutdown(&mut self) {
        self.closed = true;
        if let Some(application) = &self.shutdown_application {
            application.request_shutdown();
        }
        if let Some(questions) = &self.setup.questions {
            questions.close(self.owner, "shutdown");
        }
        self.request_stop();
    }

    /// Join shutdown without consuming recovery results or cleanup failures.
    /// Cancelling this wait retains closure, handles and all lifecycle custody.
    pub async fn join_shutdown(&mut self) {
        self.request_shutdown();
        while self.is_busy() {
            self.advance();
            if self.is_busy() {
                drop(self.drive(ActivityRetention::Discard).await);
            }
        }
        if !self.shutdown_complete {
            if let Err(error) = self.setup.session.shutdown().await {
                self.cleanup_errors.push(ShutdownError::Session(error));
            }
            self.shutdown_complete = true;
        }
        if let Some(application) = &self.shutdown_application {
            if let Err(error) = application.join_shutdown().await {
                self.cleanup_errors.push(ShutdownError::Application(error));
            }
            self.shutdown_application = None;
        }
    }

    /// Consume control and start joining it. An exclusive owner also joins
    /// native database retirement after dropping the live binding. For a
    /// shared retirement scope its outer owner still joins native resources,
    /// including writers retained by transferred work. Release external live
    /// Session, reader or IO handles before joining an exclusive close. If
    /// queued metadata itself holds live handles, take the borrowed shutdown
    /// report first and release those handles before beginning close.
    pub fn begin_close(mut self) -> SessionClose<M> {
        self.request_shutdown();
        SessionClose {
            work: crate::preparation::Preparation::start(
                CancellationToken::new(),
                move |_| async move {
                    let mut report = self.shutdown().await;
                    let retirements = self.join_retirements.then(|| self.retirements());
                    drop(self);
                    if let Some(retirements) = retirements
                        && let Err(error) = retirements.join().await
                    {
                        report.cleanup_errors.push(ShutdownError::Retirement(error));
                    }
                    Ok(report)
                },
            ),
        }
    }

    /// Join, then explicitly transfer all remaining recovery results to the caller.
    pub async fn shutdown(&mut self) -> ShutdownReport<M> {
        self.join_shutdown().await;
        let mut updates = Vec::new();
        while let Some(update) = self.take_update() {
            updates.push(update);
        }
        ShutdownReport {
            updates,
            cleanup_errors: std::mem::take(&mut self.cleanup_errors),
        }
    }
}

/// Retained close operation. Abandoning a borrowed wait does not interrupt
/// cleanup or discard the shutdown report.
#[must_use = "retain close custody until the shutdown report is joined"]
pub struct SessionClose<M> {
    work: crate::preparation::Preparation<ShutdownReport<M>>,
}

impl<M: Send + 'static> SessionClose<M> {
    pub async fn join(&mut self) -> Result<ShutdownReport<M>> {
        self.work.join().await
    }
}

impl<M> Drop for SessionControl<M> {
    fn drop(&mut self) {
        if let Some(application) = &self.shutdown_application {
            application.request_shutdown();
        }
        if let Some(binding) = &self.binding {
            binding.request_stop();
        }
        if let Some(admitting) = &self.admitting {
            admitting.stop.cancel();
        }
        if let Some(reconnect) = &self.mcp_reconnect {
            reconnect.work.request_stop();
        }
        if let Some(active) = &self.active {
            active.work.stop();
        }
        self.completions.close();
        lock(&self.custody).lost_control();
        if let Some(questions) = &self.setup.questions {
            questions.close(self.owner, "control_dropped");
        }
        let turn_stop = self
            .active
            .as_ref()
            .and_then(|active| active.turn_stop)
            .or_else(|| {
                self.admitting.as_ref().and_then(|admission| {
                    admission.turn_stop.as_ref().map(|binding| binding.scope())
                })
            });
        if let (Some(questions), Some(scope)) = (&self.setup.questions, turn_stop) {
            questions.clear_turn_stop(self.owner, self.setup.session.id(), scope);
        }
        if let Some((_, preparation)) = &self.preparing {
            preparation.request_stop();
        }
    }
}
