mod agent;
pub use agent::{Agent, Feed, Input, Outcome};
mod batch;
mod compact;
mod control;
mod drive;
mod envelope;
mod hints;
mod images;
mod progress;
mod recovery;
mod scope;
mod settlement;
mod step;
mod store;
pub(crate) use store::{Disk, Port};
pub(crate) mod command;
mod commands;
pub use commands::CommandIo;
mod execution;
mod model;
use crate::{Admission, CloseMode, CloseReport, InterruptReport, ReceiptStatus, TurnSummary};
use command::{Command, Control, Reply, ResultSlot, Settlement, StopReply};

use std::{path::PathBuf, sync::Arc};

use ion_ai::{ModelRef, StopReason};
use ion_session::{
    CommitOutcome, Entry, Event, JournalError, KeyReceipt, MachineError, SessionId, TurnId,
    TurnMachine,
};
use tokio::{
    sync::{Semaphore, broadcast, mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{CatalogHandle, Notice, RuntimeError, RuntimeProfile, Session, ToolCatalog};
pub(crate) use progress::Progress;
pub(crate) use scope::{EFFECT, Scope};
pub(crate) use scope::{EffectGuard, EffectTracker};
use store::Store;

const COMMANDS: usize = 64;

struct Activation {
    staged: Option<Arc<ToolCatalog>>,
    tools: ToolCatalog,
}

pub(crate) struct SessionActor {
    store: Store,
    commands: commands::Commands,
    profile: Arc<RuntimeProfile>,
    catalog: CatalogHandle,
    path: Option<PathBuf>,
    root: CancellationToken,
    id: SessionId,
    children: Arc<Semaphore>,
    depth: u8,
    terminal: watch::Sender<Option<RuntimeError>>,
    notices: broadcast::Sender<Notice>,
    settled: watch::Sender<ResultSlot>,
    output: settlement::Output,
    task: Option<settlement::Task>,
    follow_ups: Arc<crate::session::FollowUps>,
    active: watch::Sender<Option<TurnId>>,
    cancel: Option<CancellationToken>,
    work: drive::Work,
    batch: Option<batch::Batch>,
    interrupt: Option<StopReply>,
    stop_pending: bool,
    cleanup_start: usize,
    stop_hook: Option<JoinHandle<Result<(), crate::HookError>>>,
    report: CloseReport,
    images_unsupported: Option<ModelRef>,
    hint: hints::Hint,
    sent: Option<ion_ai::ResponsePrefix>,
    anchor: Option<ion_ai::Continuation>,
}

impl SessionActor {
    pub(crate) async fn open(
        profile: Arc<RuntimeProfile>,
        path: Option<Disk>,
    ) -> Result<Session, RuntimeError> {
        let children = Arc::new(Semaphore::new(scope::MAX_ACTIVE_CHILDREN));
        Self::open_scoped(profile, path, CancellationToken::new(), children, 0).await
    }

    async fn open_scoped(
        profile: Arc<RuntimeProfile>,
        path: Option<Disk>,
        root: CancellationToken,
        children: Arc<Semaphore>,
        depth: u8,
    ) -> Result<Session, RuntimeError> {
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
        ) = Store::open(path, notices.clone(), workspace).await?;

        let (tx, rx) = mpsc::channel(COMMANDS);
        let (settled, _) = watch::channel(None);
        let (active, target) = watch::channel(None);
        let port = store.port();
        let weak = notices.downgrade();
        // Interrupts coalesce before enqueue. Close consumes the session and
        // can escalate an outstanding drain to stop-and-join.
        let (control, urgent) = mpsc::channel(1);
        let (terminal, error) = watch::channel(None);
        let catalog = if depth == 0 {
            CatalogHandle::new(profile.tools.clone())
        } else {
            CatalogHandle::restricted(profile.tools.clone())
        };
        let follow_ups = Arc::default();
        let actor = Self {
            commands: Default::default(),
            follow_ups: Arc::clone(&follow_ups),
            catalog: catalog.clone(),
            path: history.as_ref().map(|h| h.path().to_owned()),
            root,
            id: id.clone(),
            children,
            depth,
            terminal,
            store,
            profile,
            notices,
            settled,
            output,
            task: None,
            active,
            cancel: None,
            work: drive::Work::Idle,
            batch: None,
            interrupt: None,
            stop_pending: false,
            cleanup_start: 0,
            stop_hook: None,
            report: CloseReport::default(),
            images_unsupported: None,
            hint: hints::Hint::default(),
            sent: None,
            anchor: None,
        };
        let task = tokio::spawn(actor.run(rx, urgent));
        Ok(Session {
            follow_ups,
            port,
            active: target,
            tx,
            control,
            interrupt: Default::default(),
            error,
            catalog,
            id,
            notices: weak,
            history,
            task,
        })
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Command>,
        mut urgent: mpsc::Receiver<Control>,
    ) -> Result<CloseReport, RuntimeError> {
        if let Err(err) = self.drive(&mut rx, &mut urgent).await {
            let err = self.terminal.borrow().clone().unwrap_or(err);
            self.terminal.send_replace(Some(err.clone()));
            drop(rx);
            drop(urgent);
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            self.work.shutdown().await;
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
            if let Some(tx) = self.interrupt {
                tx.send_replace(Some(Err(err.clone())));
            }
            self.commands.close(&mut self.report.cleanup_errors).await;
            let _ = self.store.close().await;
            return Err(err);
        }
        self.commands.close(&mut self.report.cleanup_errors).await;
        if let Err(err) = self.store.close().await {
            self.terminal.send_replace(Some(err.clone()));
            return Err(err);
        }
        Ok(self.report)
    }

    async fn admit(
        &mut self,
        ev: Event,
        next: Option<Activation>,
        guard: Option<CancellationToken>,
    ) -> Result<Admission, RuntimeError> {
        let steering = matches!(ev, Event::Steer { .. });
        let key = match &ev {
            Event::Submit { key, .. } | Event::Steer { key, .. } => key.clone(),
            _ => None,
        };
        let (head, rec) = self
            .store
            .call(move |s| {
                let db = s.journal();
                let rec = key
                    .as_ref()
                    .map(|key| db.lookup_key(key))
                    .transpose()?
                    .flatten();
                Ok((db.head()?, rec))
            })
            .await?;
        // The journal's receipt is authoritative, even when the original
        // provider or worker is no longer available.
        if rec.is_none() {
            if guard.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(RuntimeError::AdmissionCancelled);
            }
            match &ev {
                Event::Submit { .. } => {
                    if head.active.is_none()
                        && let Some(turn) = self.unsettled_turn()
                    {
                        return Err(MachineError::TurnActive(turn).into());
                    }
                    if let Some(active) = &head.active
                        && !self.has_active_worker()
                    {
                        return Err(RuntimeError::PassiveTurn(active.turn));
                    }
                    if !self.profile.provider.available() {
                        return Err(ion_ai::WireError::Auth("No model available".into()).into());
                    }
                }
                Event::Steer { turn, .. }
                    if !self.has_active_worker()
                        && head.active.as_ref().is_some_and(|a| a.turn == *turn) =>
                {
                    return Err(RuntimeError::PassiveTurn(*turn));
                }
                _ => {}
            }
        }
        let step = TurnMachine::step(&head, rec.as_ref(), ev)?;
        let turn = step
            .receipt
            .ok_or_else(|| MachineError::InvalidEvent("missing admission receipt".into()))?;
        if let Some(rec) = rec {
            let status = self.receipt_status(&head, &rec);
            return Ok(Admission::Existing {
                receipt: rec,
                status,
            });
        }
        // With an active turn the machine admits only steering, never a new start.
        if self.work.compacting() && head.active.is_none() {
            return Err(RuntimeError::Compacting);
        }
        let next = next.filter(|n| n.staged.is_some());
        match self.apply(step, guard.as_ref(), next).await? {
            None if steering => Ok(Admission::Steered(turn)),
            None => self.run_receipt(turn).map(Admission::Started),
            Some(rec) => {
                let status = self.receipt_status(&head, &rec);
                Ok(Admission::Existing {
                    receipt: rec,
                    status,
                })
            }
        }
    }

    fn receipt_status(&self, head: &ion_session::JournalHead, rec: &KeyReceipt) -> ReceiptStatus {
        if let Some(outcome) = &rec.ended {
            return ReceiptStatus::Settled(outcome.clone());
        }
        if head.active.as_ref().is_some_and(|a| a.turn == rec.turn) && self.has_active_worker() {
            ReceiptStatus::Active
        } else {
            ReceiptStatus::PassiveNeedsRecovery
        }
    }

    fn require_model(&self) -> Result<(), RuntimeError> {
        if self.profile.provider.available() {
            Ok(())
        } else {
            Err(ion_ai::WireError::Auth("Paused model unavailable".into()).into())
        }
    }

    async fn stop(&mut self) -> Result<bool, RuntimeError> {
        if let drive::Work::Restore { cancel, .. } = &self.work {
            cancel.cancel();
            return Ok(true);
        }
        let head = self.head().await?;
        let Some(active) = head.active else {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
                return Ok(true);
            }
            return Ok(self.stop_hook.is_some());
        };
        self.require_worker(active.turn)?;
        self.advance(
            Event::StopRequested {
                wall_ms: self.profile.clock.now_wall(),
            },
            None,
        )
        .await?;
        Ok(true)
    }

    fn has_active_worker(&self) -> bool {
        self.cancel.is_some()
    }

    fn require_worker(&self, turn: TurnId) -> Result<(), RuntimeError> {
        if self.has_active_worker() {
            Ok(())
        } else {
            Err(RuntimeError::PassiveTurn(turn))
        }
    }

    async fn head(&self) -> Result<ion_session::JournalHead, RuntimeError> {
        self.store.call(|s| Ok(s.journal().head()?)).await
    }

    async fn advance(
        &mut self,
        ev: Event,
        approved: Option<drive::Approved>,
    ) -> Result<(), RuntimeError> {
        let (effects, out) = self
            .store
            .call(move |s| {
                let step = TurnMachine::step(&s.journal().head()?, None, ev)?;
                Ok((
                    step.effects,
                    step.plan.map(|plan| s.commit(plan)).transpose()?,
                ))
            })
            .await?;
        self.applied(effects, out, approved, None).await?;
        Ok(())
    }

    async fn apply(
        &mut self,
        step: ion_session::Step,
        guard: Option<&CancellationToken>,
        next: Option<Activation>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        let out = match step.plan {
            Some(plan) => Some(self.store.call(move |s| s.commit(plan)).await?),
            None => None,
        };
        if matches!(out, Some(CommitOutcome::Applied(_)))
            && let Some(next) = next
        {
            self.install(next);
        }
        self.applied(step.effects, out, None, guard).await
    }

    async fn applied(
        &mut self,
        effects: Vec<ion_session::Effect>,
        out: Option<CommitOutcome>,
        mut approved: Option<drive::Approved>,
        guard: Option<&CancellationToken>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        let records = match out {
            Some(CommitOutcome::Existing(rec)) => return Ok(Some(rec)),
            Some(CommitOutcome::Applied(records)) => records,
            None => Vec::new(),
        };
        for rec in records {
            self.track(&rec.entry);
            match &rec.entry {
                Entry::AssistantCommitted {
                    response_id: Some(id),
                    stop: StopReason::EndTurn | StopReason::ToolUse,
                    msg,
                    ..
                } => {
                    self.anchor = self.sent.take().map(|sent| sent.finish(id.clone(), msg));
                }
                Entry::AssistantCommitted { .. }
                | Entry::Compaction { .. }
                | Entry::TurnStopRequested { .. }
                | Entry::ModelAborted { .. } => {
                    self.sent = None;
                    self.anchor = None;
                }
                _ => {}
            }
            if let Some(out) = self.output.push(&rec) {
                self.cancel = None;
                self.batch = None;
                let turn = out.turn;
                let outcome = out.outcome.clone();
                self.settled.send_replace(Some(Ok(Arc::new(out))));
                self.publish(Notice::TurnSettled {
                    turn,
                    outcome,
                    rev: rec.seq,
                    continuation: effects.iter().find_map(|eff| match eff {
                        ion_session::Effect::Compact { continuation, .. } => *continuation,
                        _ => None,
                    }),
                });
            }
        }
        // Stop may have arrived during the commit. We now own the admitted
        // turn, but must not start fresh I/O while handing back its receipt.
        if guard.is_some_and(CancellationToken::is_cancelled)
            && let Some(cancel) = &self.cancel
        {
            cancel.cancel();
            self.stop_pending = true;
        }
        for eff in effects {
            self.effect(eff, &mut approved).await?;
        }
        Ok(None)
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
        self.catalog
            .publish(next.staged.as_ref(), next.tools.clone());
        Arc::make_mut(&mut self.profile).tools = next.tools;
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
        Err(
            err @ RuntimeError::Journal(JournalError::CommitUncertain(_) | JournalError::Fenced),
        ) => Err(err.clone()),
        _ => Ok(()),
    }
}

pub(crate) fn join_error(err: tokio::task::JoinError) -> RuntimeError {
    RuntimeError::Io(Arc::new(std::io::Error::other(err)))
}
