//! The actor owns execution. A foreground call holds its tool lease until the
//! join; a background call transfers custody at the durable launch boundary.
use std::{collections::BTreeMap, sync::Arc};

use futures_util::future::BoxFuture;
use ion_session::{CommitPlan, Entry, Event, OccurrenceId, SessionId, ToolStatus, TurnId};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{EffectGuard, Reply, SessionActor, command::Settlement, join_error};
use crate::{ChildOutcome, RuntimeError, SessionClient, ToolError, ToolOutput};

/// A live capability for one execution, never for a future resume of its session.
#[derive(Clone)]
pub struct Delegation {
    pub(super) id: Uuid,
    pub(super) session: SessionId,
    pub(super) label: Option<Arc<str>>,
    pub(super) background: bool,
    pub(super) cancel: CancellationToken,
    pub(super) client: watch::Receiver<Option<Arc<SessionClient>>>,
    pub(super) joined: Settlement<ChildOutcome>,
}

impl Delegation {
    pub fn id(&self) -> Uuid {
        self.id
    }
    pub fn session(&self) -> &SessionId {
        &self.session
    }
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }
    pub fn background(&self) -> bool {
        self.background
    }
    /// Await this particular run, including child shutdown and, for background
    /// work, acknowledgement of the report. Waiting never takes ownership.
    pub async fn wait(&self) -> Result<Arc<ChildOutcome>, RuntimeError> {
        let mut joined = self.joined.clone();
        let result = joined
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.clone().ok_or(RuntimeError::Closed)?
    }

    pub fn stopping(&self) -> bool {
        self.cancel.is_cancelled()
    }
    /// This requests cancellation. Only the joined report establishes the outcome.
    pub fn request_stop(&self) {
        self.cancel.cancel();
    }
    pub fn observe(&self) -> Option<crate::Observer> {
        self.client.borrow().as_ref().map(|c| c.observe())
    }
    /// Attach to current work without missing a change between reading the
    /// snapshot and subscribing. None while the child is still opening.
    pub fn observe_with_status(
        &self,
    ) -> Option<
        impl Future<Output = Result<(crate::Observer, crate::SessionStatus), RuntimeError>> + use<>,
    > {
        let client = self.client.borrow().clone()?;
        Some(async move { client.observe_with_status().await })
    }

    /// Wait for fresh admission, not merely a durable launch receipt or an
    /// open journal. A failed startup drops the sender without a client.
    pub(super) async fn started(
        &self,
        caller: &CancellationToken,
    ) -> Result<Arc<SessionClient>, ToolError> {
        let mut client = self.client.clone();
        tokio::select! {
            biased;
            () = caller.cancelled() => Err(ToolError::Cancelled),
            () = self.cancel.cancelled() => Err(ToolError::Failed("agent stopping".into())),
            result = client.wait_for(Option::is_some) => result
                .ok().and_then(|ready| ready.clone())
                .ok_or_else(|| ToolError::Failed("agent did not start; check its report".into())),
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) =>
                Err(ToolError::Failed("agent still starting; input not sent".into())),
        }
    }

    /// Change only future requests of this assignment. Success does not
    /// imply that another request will be needed.
    pub async fn set_effort(
        &self,
        effort: ion_ai::Effort,
        caller: &CancellationToken,
    ) -> Result<(), RuntimeError> {
        self.started(caller)
            .await?
            .set_effort_for(Some(self.id), Some(effort))
            .await
    }

    /// Never start another turn when a correction loses the race with completion.
    pub async fn steer(&self, text: String) -> Result<(), RuntimeError> {
        self.steer_guarded(text, &self.cancel).await
    }

    /// Cancel while waiting for startup. After handoff await the receipt:
    /// cancelling the sender must not interrupt the worker.
    pub async fn steer_guarded(
        &self,
        text: String,
        caller: &CancellationToken,
    ) -> Result<(), RuntimeError> {
        self.started(caller)
            .await?
            .admit(
                super::command::InputTarget::Run(self.id),
                None,
                ion_ai::Message {
                    role: ion_ai::Role::User,
                    parts: vec![ion_ai::ContentPart::Text(text)],
                },
                None,
            )
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Roster(watch::Receiver<BTreeMap<Uuid, Delegation>>);

impl Roster {
    pub(crate) fn len(&self) -> usize {
        self.0.borrow().len()
    }

    pub(crate) fn get(&self, run: Uuid) -> Option<Delegation> {
        self.0.borrow().get(&run).cloned()
    }

    pub(crate) fn list(&self) -> Vec<Delegation> {
        self.0.borrow().values().cloned().collect()
    }
}

pub(super) type Render = fn(Result<&ChildOutcome, &crate::SavedChildError>, usize) -> ToolOutput;
type Joined = watch::Sender<super::ResultSlot<ChildOutcome>>;

pub(super) struct Launch {
    pub turn: TurnId,
    pub occ: OccurrenceId,
    pub handle: Delegation,
    pub guard: EffectGuard,
    pub admission: CancellationToken,
    pub work: BoxFuture<'static, Result<ChildOutcome, RuntimeError>>,
    pub render: Option<Render>,
    pub accepted: Reply<Delegation>,
    pub joined: Joined,
}

pub(super) struct Finished {
    id: Uuid,
    turn: TurnId,
    report: Option<(ToolStatus, String, Option<String>)>,
    result: Result<Arc<ChildOutcome>, RuntimeError>,
    joined: Joined,
    cleanup: Option<String>,
}

fn report(
    render: Render,
    result: &Result<Arc<ChildOutcome>, RuntimeError>,
) -> (ToolStatus, String, Option<String>) {
    const LIMIT: usize = 8192;
    let mut preview = None;
    let (status, mut text) = match result {
        Ok(out) => {
            let output = render(Ok(out), LIMIT);
            let status = match output.outcome.status() {
                ToolStatus::Yielded | ToolStatus::StopRequested => ToolStatus::Unknown,
                status => status,
            };
            preview = output.evidence.preview().map(str::to_owned);
            (status, output.model_view)
        }
        Err(RuntimeError::SavedChild(failure)) => {
            // The renderer chooses the diagnostic, never the certainty of settlement.
            let status = if failure.uncertain() {
                ToolStatus::Unknown
            } else {
                ToolStatus::Error
            };
            (status, render(Err(failure), LIMIT).model_view)
        }
        Err(err) if uncertain(err) => (ToolStatus::Unknown, err.to_string()),
        Err(RuntimeError::Tool(ToolError::Cancelled)) => {
            (ToolStatus::Interrupted, "child stopped".into())
        }
        Err(err) => (ToolStatus::Error, err.to_string()),
    };
    text.truncate(text.floor_char_boundary(LIMIT));
    (status, text, preview)
}

pub(super) struct Delegations {
    pub tx: mpsc::UnboundedSender<Launch>,
    pub rx: mpsc::UnboundedReceiver<Launch>,
    active: watch::Sender<BTreeMap<Uuid, Delegation>>,
    pub jobs: JoinSet<Finished>,
}

impl Delegations {
    pub fn new() -> Self {
        // Every sender must hold a tree-wide child permit before submitting.
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx,
            active: watch::channel(BTreeMap::new()).0,
            jobs: JoinSet::new(),
        }
    }
    pub fn roster(&self) -> Roster {
        Roster(self.active.subscribe())
    }

    pub async fn shutdown(&mut self, reason: &RuntimeError, errors: &mut Vec<String>) {
        self.rx.close();
        while let Ok(launch) = self.rx.try_recv() {
            let _ = launch.accepted.send(Err(reason.clone()));
        }
        for run in self.active.borrow().values() {
            run.request_stop();
        }
        while let Some(out) = self.jobs.join_next().await {
            match out {
                Ok(done) => {
                    errors.extend(done.cleanup);
                    done.joined.send_replace(Some(Err(reason.clone())));
                }
                Err(err) => errors.push(err.to_string()),
            }
        }
        self.active.send_modify(BTreeMap::clear);
    }
}

impl SessionActor {
    pub(super) async fn delegate(&mut self, launch: Launch) -> Result<(), RuntimeError> {
        let Launch {
            turn,
            occ,
            handle,
            guard,
            admission,
            work,
            accepted,
            joined,
            render,
        } = launch;
        let id = handle.id;
        if admission.is_cancelled() || handle.stopping() || accepted.is_closed() {
            let _ = accepted.send(Err(ToolError::Cancelled.into()));
            return Ok(());
        }
        if render.is_some() {
            let session = handle.session.clone();
            let committed = self
                .store
                .commit(move |s| {
                    // Cancellation before this decision refuses admission. After commit
                    // the session supervises the run even if the tool disappears.
                    if admission.is_cancelled() {
                        return Ok(false);
                    }
                    let head = s.journal().head()?;
                    let applied = s.commit(CommitPlan::new(
                        &head,
                        vec![Entry::Delegated {
                            turn,
                            occ,
                            run: id.to_string(),
                            session,
                        }],
                    ))?;
                    if !matches!(applied, ion_session::CommitOutcome::Applied(_)) {
                        return Err(ion_session::JournalError::Fenced.into());
                    }
                    Ok(true)
                })
                .await;
            match committed {
                Ok(true) => {}
                Ok(false) => {
                    let _ = accepted.send(Err(ToolError::Cancelled.into()));
                    return Ok(());
                }
                Err(err) => {
                    let _ = accepted.send(Err(err.clone()));
                    return Err(err);
                }
            }
        }
        self.delegations.active.send_modify(|active| {
            active.insert(id, handle.clone());
        });
        // A blocking tool still owes a joined outcome even if its waiter goes
        // away. For asynchronous work the journal now owns that obligation.
        let guard = render.is_none().then_some(guard);
        self.delegations.jobs.spawn(async move {
            let mut result = work.await.map(Arc::new);
            let report = render.map(|f| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| report(f, &result)))
                    .unwrap_or_else(|_| {
                        let message =
                            "child report renderer panicked; inspect effects before retrying";
                        result = Err(ToolError::Unknown(message.into()).into());
                        (ToolStatus::Unknown, message.into(), None)
                    })
            });
            let mut cleanup =
                result
                    .as_ref()
                    .err()
                    .filter(|err| uncertain(err))
                    .map(|err| match err {
                        RuntimeError::Tool(ToolError::Cleanup(msg)) => msg.clone(),
                        _ => err.to_string(),
                    });
            if let Some(guard) = guard
                && let Some(msg) = cleanup.take()
            {
                guard.record_cleanup(msg);
            }
            Finished {
                id,
                turn,
                report,
                result,
                joined,
                cleanup,
            }
        });
        let _ = accepted.send(Ok(handle));
        Ok(())
    }

    pub(super) async fn finish_delegation(
        &mut self,
        result: Result<Finished, tokio::task::JoinError>,
    ) -> Result<(), RuntimeError> {
        let done = result.map_err(join_error)?;
        self.report.cleanup_errors.extend(done.cleanup);
        if let Some((status, text, preview)) = done.report
            && let Err(err) = self
                .advance(
                    Event::AgentReport {
                        preview,
                        turn: done.turn,
                        run: done.id.to_string(),
                        status,
                        text,
                        wall_ms: self.profile.clock.now_wall(),
                    }
                    .into(),
                )
                .await
                .and_then(|out| Ok(out.require_applied()?))
        {
            done.joined.send_replace(Some(Err(err.clone())));
            return Err(err);
        }
        self.delegations.active.send_modify(|active| {
            active.remove(&done.id);
        });
        done.joined.send_replace(Some(done.result));
        Ok(())
    }
}

fn uncertain(err: &RuntimeError) -> bool {
    match err {
        RuntimeError::SavedChild(e) => e.uncertain(),
        RuntimeError::WithCleanup { .. }
        | RuntimeError::Tool(ToolError::Cleanup(_))
        | RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_) | ion_session::JournalError::Fenced,
        ) => true,
        _ => false,
    }
}
