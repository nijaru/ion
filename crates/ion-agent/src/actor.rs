mod human;
pub use human::{Decision, DecisionInbox, Human, HumanRequest, RequestKind};
mod feed;
pub use feed::{Feed, Replay};
mod batch;
mod compact;
mod control;
mod delegation;
mod mail;
pub use mail::{AgentGroup, MessageReceipt, Peer, ReplyWait};
mod drive;
pub use delegation::Delegation;
pub(crate) use delegation::Roster;
mod progress;
mod reconfigure;
mod recovery;
mod scope;
mod settlement;
mod step;
mod store;
pub(crate) use store::{Port, Source};
pub(crate) mod command;
mod commands;
pub(crate) use commands::CommandView;
pub use commands::{CommandIo, CommandState, ManagedCommand};
mod execution;
mod model;
mod peer;
use crate::{Admission, CloseMode, CloseReport, InterruptReport, ReceiptStatus, TurnSummary};
use command::{AdmissionGuard, Command, Reply, ResultSlot, Settlement, StopReply};

use std::{path::PathBuf, sync::Arc};

use crate::turn::owner::{self, Disposition, Signal};
use ion_session::{Event, KeyReceipt, SessionId, TurnId};
use tokio::{
    sync::{Semaphore, broadcast, mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    CatalogHandle, Notice, RuntimeError, RuntimeProfile, Session, SessionClient, ToolCatalog,
};
pub(crate) use progress::Progress;
pub(crate) use scope::{EFFECT, Scope};
pub(crate) use scope::{EffectGuard, EffectTracker};
use store::Store;

impl From<owner::Refusal> for RuntimeError {
    fn from(error: owner::Refusal) -> Self {
        use owner::Refusal::*;
        match error {
            Machine(err) => Self::Machine(err),
            Cancelled => Self::AdmissionCancelled,
            Passive(turn) => Self::PassiveTurn(turn),
            NoModel => ion_ai::WireError::Auth("No model available".into()).into(),
            PausedModelUnavailable => {
                ion_ai::WireError::Auth("Paused model unavailable".into()).into()
            }
            Compacting => Self::Compacting,
            Restoring => Self::RecoveryInProgress,
            RecoveryCancelled => Self::RecoveryCancelled,
        }
    }
}

const COMMANDS: usize = 64;

struct Activation {
    staged: Option<Arc<ToolCatalog>>,
    tools: ToolCatalog,
}

pub(crate) struct SessionActor {
    store: Store,
    commands: commands::Commands,
    delegations: delegation::Delegations,
    membership: mail::Membership,
    profile: Arc<RuntimeProfile>,
    peer: Option<Box<dyn crate::AgentSession>>,
    catalog: CatalogHandle,
    children_dir: Option<PathBuf>,
    id: SessionId,
    children: Arc<Semaphore>,
    depth: u8,
    terminal: watch::Sender<Option<RuntimeError>>,
    notices: broadcast::Sender<Notice>,
    settled: watch::Sender<ResultSlot>,
    owner: owner::Owner,
    task: Option<settlement::Task>,
    steering: Arc<crate::session::Steering>,
    follow_ups: Arc<crate::session::FollowUps>,
    cancel: Option<CancellationToken>,
    work: drive::Work,
    interrupt: Option<StopReply>,
    cleanup_start: usize,
    stop_hook: Option<JoinHandle<Result<(), crate::HookError>>>,
    report: CloseReport,
    hint: crate::turn::Hint,
}

impl SessionActor {
    pub(crate) async fn open(
        profile: Arc<RuntimeProfile>,
        source: Source,
        session: Option<SessionId>,
        group: AgentGroup,
    ) -> Result<Session, RuntimeError> {
        let children = Arc::new(Semaphore::new(scope::MAX_ACTIVE_CHILDREN));
        Self::open_scoped(
            profile, source, session, None, children, 0, None, group, None,
        )
        .await
        .map(|(session, _)| session)
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_scoped(
        mut profile: Arc<RuntimeProfile>,
        source: Source,
        session: Option<SessionId>,
        children_dir: Option<PathBuf>,
        children: Arc<Semaphore>,
        depth: u8,
        inheritance: Option<scope::Inheritance>,
        group: AgentGroup,
        child: Option<mail::Origin>,
    ) -> Result<(Session, Option<scope::PendingAssignment>), RuntimeError> {
        profile.validate()?;
        let (notices, _) = broadcast::channel(256);
        let workspace = profile.cwd.to_str().map(str::to_owned);
        let (
            store,
            store::Opened {
                id,
                history,
                output,
            },
        ) = Store::open(source, session, notices.clone(), workspace).await?;

        // Read under the writer lease, before fixing the child's catalog ceiling.
        let mut assignment = None;
        if let Some(inheritance) = inheritance {
            let restored = store
                .call(move |s| {
                    // The snapshot transaction ends before route or workspace I/O.
                    let saved = s.reopen_state()?;
                    inheritance.restore(Arc::unwrap_or_clone(profile), saved)
                })
                .await;
            profile = match restored {
                Ok((restored, next)) => {
                    assignment = next;
                    Arc::new(restored)
                }
                Err(err) => {
                    return Err(match store.close().await {
                        Ok(()) => err,
                        Err(cleanup) => RuntimeError::with_cleanup(Some(err), cleanup),
                    });
                }
            };
        }

        let (tx, rx) = mpsc::channel(COMMANDS);
        let (settled, _) = watch::channel(None);
        let port = store.port();
        let weak = notices.downgrade();
        // Only the owner holds shutdown. Clients can outlive it without
        // keeping the actor running or contending for the interrupt slot.
        let (control, urgent) = mpsc::channel(1);
        let (shutdown, close) = watch::channel(None);
        let (terminal, error) = watch::channel(None);
        let catalog = if depth == 0 {
            CatalogHandle::new(profile.tools.clone())
        } else {
            CatalogHandle::restricted(profile.tools.clone())
        };
        let children_dir = children_dir.or_else(|| {
            history
                .as_ref()
                .and_then(|h| h.path().parent())
                .map(|dir| dir.join(crate::ChildSession::CHILDREN_DIR))
        });
        let steering = Arc::default();
        let follow_ups = Arc::default();
        let actor = Self {
            delegations: delegation::Delegations::new(),
            membership: mail::Membership::new(group, child, tx.downgrade(), profile.cwd.clone()),
            commands: Default::default(),
            steering: Arc::clone(&steering),
            follow_ups: Arc::clone(&follow_ups),
            catalog: catalog.clone(),
            children_dir,
            id: id.clone(),
            children,
            depth,
            terminal,
            store,
            profile,
            peer: None,
            notices,
            settled,
            owner: owner::Owner::recovered(output),
            task: None,
            cancel: None,
            work: drive::Work::Idle,
            interrupt: None,
            cleanup_start: 0,
            stop_hook: None,
            report: CloseReport::default(),
            hint: crate::turn::Hint::default(),
        };
        let roster = actor.delegations.roster();
        let commands = actor.commands.view();
        let task = tokio::spawn(actor.run(control::Inbox::new(rx, urgent, close)));
        let session = Session {
            client: Arc::new(SessionClient {
                steering,
                follow_ups,
                roster,
                commands,
                port,
                tx,
                control,
                interrupt: Default::default(),
                error,
                id,
                notices: weak,
                history,
            }),
            shutdown,
            catalog,
            task,
        };
        Ok((session, assignment))
    }

    async fn run(mut self, mut inbox: control::Inbox) -> Result<CloseReport, RuntimeError> {
        let result = if let Err(err) = self.drive(&mut inbox).await {
            let err = self.terminal.borrow().clone().unwrap_or(err);
            self.terminal.send_replace(Some(err.clone()));
            drop(inbox);
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            self.delegations
                .shutdown(&err, &mut self.report.cleanup_errors)
                .await;
            std::mem::replace(&mut self.work, drive::Work::Idle)
                .shutdown(&mut self.report.cleanup_errors)
                .await;
            if let Some(job) = self.stop_hook.take() {
                job.abort();
                let _ = job.await;
            }
            if self.settled.borrow().is_none() {
                self.settled.send_replace(Some(Err(err.clone())));
            }
            if let Some(mut task) = self.task.take() {
                task.finish(Err(err.clone()));
            }
            if let Some(tx) = self.interrupt.take() {
                tx.send_replace(Some(Err(err.clone())));
            }
            Err(err)
        } else {
            Ok(())
        };
        // Join commands before releasing writer custody, even on failure.
        // Preserve simultaneous cleanup failures without discarding the primary error.
        if result.is_ok() {
            self.delegations
                .shutdown(&RuntimeError::Closed, &mut self.report.cleanup_errors)
                .await;
        }
        self.close_peer().await;
        self.commands.close(&mut self.report).await;
        let closed = self.store.close().await;
        match result {
            Ok(()) => {
                closed.inspect_err(|err| {
                    self.terminal.send_replace(Some(err.clone()));
                })?;
                Ok(self.report)
            }
            Err(primary) => {
                if let Err(err) = closed {
                    self.report.cleanup_errors.push(err.to_string());
                }
                if self.report.cleanup_errors.is_empty() {
                    Err(primary)
                } else {
                    Err(RuntimeError::with_cleanup(
                        Some(primary),
                        crate::ToolError::Cleanup(self.report.cleanup_errors.join("; ")).into(),
                    ))
                }
            }
        }
    }

    async fn claim_steering(&mut self, inbox: &control::Inbox) -> Result<bool, RuntimeError> {
        let Some(turn) = self.owner.lifecycle.current() else {
            return Ok(false);
        };
        let cutoff = self.steering.cutoff();
        let mut admitted = false;
        // Closing cuts off new admissions, not an already claimed receipt.
        while !inbox.closing() && self.cancel.as_ref().is_some_and(|c| !c.is_cancelled()) {
            let Some(offer) = self.steering.claim(turn, cutoff) else {
                break;
            };
            let event = Event::Steer {
                turn,
                key: None,
                input: offer.input,
                wall_ms: self.profile.clock.now_wall(),
            };
            let result = self.admit(event, None, None).await.map(|_| ());
            admitted |= result.is_ok();
            reply(offer.reply, result)?;
        }
        Ok(admitted)
    }

    async fn admission_state(
        &self,
        key: Option<ion_session::RequestKey>,
    ) -> Result<(ion_session::JournalHead, Option<KeyReceipt>), RuntimeError> {
        self.store
            .call(move |s| {
                let db = s.journal();
                let rec = key
                    .as_ref()
                    .map(|key| db.lookup_key(key))
                    .transpose()?
                    .flatten();
                Ok((db.head()?, rec))
            })
            .await
    }

    async fn admit(
        &mut self,
        ev: Event,
        next: Option<Activation>,
        guard: Option<AdmissionGuard>,
    ) -> Result<Admission, RuntimeError> {
        let steering = matches!(ev, Event::Steer { .. });
        let key = match &ev {
            Event::Submit { key, .. } | Event::Steer { key, .. } => key.clone(),
            _ => None,
        };
        let (head, rec) = self.admission_state(key).await?;
        let facts = match (&ev, &next) {
            (Event::Operator { call, .. }, Some(next)) => {
                Some(next.tools.facts(&call.tool, &call.args))
            }
            _ => None,
        };
        let (cancelled, stop_on_commit) = match &guard {
            None => (false, None),
            Some(AdmissionGuard::BeforeCommit(token)) => (token.is_cancelled(), None),
            Some(AdmissionGuard::StopRacingCommit(token)) => (token.is_cancelled(), Some(token)),
        };
        let (turn, mut step) = self.owner.admit(
            &head,
            rec.as_ref(),
            ev,
            cancelled,
            self.work.compacting(),
            || self.profile.backend.available(),
        )?;
        if let Some(facts) = facts {
            step = step.with_tool_facts(vec![facts])?;
        }
        // A known receipt requires neither a writer round trip nor capacity.
        let disposition = if let ion_session::Step::Existing(rec) = step {
            Disposition::Existing(rec)
        } else {
            let next = next.filter(|n| n.staged.is_some());
            self.apply(step, stop_on_commit, next).await?
        };
        match disposition {
            Disposition::Applied(()) if steering => Ok(Admission::Steered(turn)),
            Disposition::Applied(()) => self.run_receipt(turn).map(Admission::Started),
            Disposition::Existing(rec) => Ok(self.existing(&head, rec)),
            Disposition::Noop => {
                Err(ion_session::MachineError::InvalidEvent("missing admission".into()).into())
            }
        }
    }

    fn existing(&self, head: &ion_session::JournalHead, receipt: KeyReceipt) -> Admission {
        Admission::Existing {
            status: self.receipt_status(head, &receipt),
            receipt,
        }
    }

    fn receipt_status(&self, head: &ion_session::JournalHead, rec: &KeyReceipt) -> ReceiptStatus {
        if let Some(outcome) = &rec.ended {
            return ReceiptStatus::Settled(outcome.clone());
        }
        if head.active.as_ref().is_some_and(|a| a.turn == rec.turn) && self.owner.running() {
            ReceiptStatus::Active
        } else {
            ReceiptStatus::PassiveNeedsRecovery
        }
    }

    async fn stop(&mut self) -> Result<bool, RuntimeError> {
        let auxiliary = match &self.work {
            drive::Work::Restore { cancel, .. } => Some(cancel),
            // Standalone compaction owns a worker but no active journal turn.
            drive::Work::Compact(_) if !self.owner.running() => self.cancel.as_ref(),
            _ => None,
        };
        let head = self.head().await?;
        match self
            .owner
            .stop(&head, auxiliary, self.stop_hook.is_some(), || {
                self.profile.clock.now_wall()
            })? {
            owner::Stop::Auxiliary(cancel) => cancel.cancel(),
            owner::Stop::Record(step) => {
                self.apply(step, None, None).await?;
            }
            owner::Stop::Joining => {}
            owner::Stop::Idle => return Ok(false),
        }
        // Session controls and run receipts target the same work. Once either
        // succeeds, close admission for further stops but keep the join alive.
        if let Some(task) = &mut self.task {
            task.close_stops();
        }
        Ok(true)
    }

    fn require_worker(&self, turn: TurnId) -> Result<(), RuntimeError> {
        if self.owner.running() {
            Ok(())
        } else {
            Err(RuntimeError::PassiveTurn(turn))
        }
    }

    async fn head(&self) -> Result<ion_session::JournalHead, RuntimeError> {
        self.store.call(|s| Ok(s.journal().head()?)).await
    }

    async fn advance(&mut self, update: owner::Update) -> Result<Disposition, RuntimeError> {
        let out = self
            .store
            .commit(move |s| {
                update
                    .step(&s.journal().head()?)?
                    .commit(|plan| s.commit(plan))
            })
            .await?;
        self.applied(out, None, None).await
    }

    async fn apply(
        &mut self,
        step: ion_session::Step,
        guard: Option<&CancellationToken>,
        next: Option<Activation>,
    ) -> Result<Disposition, RuntimeError> {
        let out = self
            .store
            .commit(move |s| owner::Prepared::from(step).commit(|plan| s.commit(plan)))
            .await?;
        self.applied(out, guard, next).await
    }

    async fn applied(
        &mut self,
        out: owner::Prepared<ion_session::Committed>,
        guard: Option<&CancellationToken>,
        next: Option<Activation>,
    ) -> Result<Disposition, RuntimeError> {
        let installed = match self
            .owner
            .install(out, guard.is_some_and(CancellationToken::is_cancelled))
        {
            owner::Installation::Applied(installed) => installed,
            owner::Installation::Existing(receipt) => return Ok(Disposition::Existing(receipt)),
            owner::Installation::Noop => return Ok(Disposition::Noop),
        };
        if let Some(next) = next {
            self.install(next);
        }
        for change in installed.changes {
            self.track(change);
        }
        if installed.stop {
            // Cancellation raced the commit; stop before the next driver dispatch.
            self.token()?.cancel();
            let task = self.task.as_mut().ok_or_else(|| {
                ion_session::MachineError::InvalidEvent("missing admitted run".into())
            })?;
            task.stop_pending = true;
        }
        match installed.signal {
            Some(Signal::Cancel(turn)) => self.signal_stop(turn),
            Some(Signal::Compact(instructions)) => {
                self.start_compaction(
                    compact::Mode::Manual {
                        cancel: CancellationToken::new(),
                        tx: None,
                    },
                    instructions,
                )
                .await?;
            }
            None => {}
        }
        Ok(Disposition::Applied(()))
    }

    fn prepare_tools(&self) -> Activation {
        let staged = self.catalog.staged();
        let tools = match &staged {
            Some(tools) => tools.as_ref().clone().for_policy(&self.profile.policy),
            None => self.profile.tools.clone(),
        };
        Activation { staged, tools }
    }

    fn install(&mut self, next: Activation) {
        self.membership
            .listen(&self.id, next.tools.receives_messages());
        Arc::make_mut(&mut self.profile).tools = next.tools;
        self.publish_tools(next.staged.as_ref());
    }

    // Only the installed profile defines active tools. A newer staged catalog
    // must survive publication of an earlier admission.
    fn publish_tools(&self, staged: Option<&Arc<ToolCatalog>>) {
        self.catalog.publish(staged, self.profile.tools.clone());
    }

    fn publish(&self, notice: Notice) {
        let _ = self.notices.send(notice);
    }
}

fn reply<T>(tx: Reply<T>, out: Result<T, RuntimeError>) -> Result<(), RuntimeError> {
    let status = check_commit(&out);
    let _ = tx.send(out);
    status
}

fn check_commit<T>(out: &Result<T, RuntimeError>) -> Result<(), RuntimeError> {
    match out {
        Err(err) if err.writer_fatal() => Err(err.clone()),
        _ => Ok(()),
    }
}

pub(crate) fn join_error(err: tokio::task::JoinError) -> RuntimeError {
    RuntimeError::Io(Arc::new(std::io::Error::other(err)))
}
