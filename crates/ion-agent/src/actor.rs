mod agent;
pub use agent::{Agent, Feed, Input, Outcome};
mod batch;
mod compact;
mod control;
mod drive;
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

use crate::turn::{
    Batch, Room,
    owner::{self, Work},
};
use ion_session::{Event, JournalError, KeyReceipt, MachineError, SessionId, TurnId};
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
    owner: owner::Owner,
    task: Option<settlement::Task>,
    follow_ups: Arc<crate::session::FollowUps>,
    active: watch::Sender<Option<TurnId>>,
    cancel: Option<CancellationToken>,
    work: drive::Work,
    interrupt: Option<StopReply>,
    stop_pending: bool,
    cleanup_start: usize,
    stop_hook: Option<JoinHandle<Result<(), crate::HookError>>>,
    report: CloseReport,
    hint: crate::turn::Hint,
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
            owner: Default::default(),
            task: None,
            active,
            cancel: None,
            work: drive::Work::Idle,
            interrupt: None,
            stop_pending: false,
            cleanup_start: 0,
            stop_hook: None,
            report: CloseReport::default(),
            hint: crate::turn::Hint::default(),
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
        let (turn, step) = owner::admit(&head, rec.as_ref(), ev, |ev| {
            if guard.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(RuntimeError::AdmissionCancelled);
            }
            match ev {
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
            Ok::<_, RuntimeError>(())
        })?;
        // A known receipt requires neither a writer round trip nor capacity.
        let existing = if let ion_session::Step::Existing(rec) = step {
            Some(rec)
        } else {
            if self.work.compacting() && head.active.is_none() {
                return Err(RuntimeError::Compacting);
            }
            let next = next.filter(|n| n.staged.is_some());
            self.apply(step, guard.as_ref(), next).await?
        };
        match existing {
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
        let joining = self.interrupt_work().await?;
        // Session controls and run receipts target the same work. Once either
        // succeeds, close admission for further stops but keep the join alive.
        if joining && let Some(task) = &mut self.task {
            task.stop = None;
        }
        Ok(joining)
    }

    async fn interrupt_work(&mut self) -> Result<bool, RuntimeError> {
        if let drive::Work::Restore { cancel, .. } = &self.work {
            cancel.cancel();
            return Ok(true);
        }
        let head = self.head().await?;
        let Some(target) = ion_session::ExecutionId::current(&head) else {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
                return Ok(true);
            }
            return Ok(self.stop_hook.is_some());
        };
        self.require_worker(target.turn)?;
        self.advance(owner::Update::from(Event::StopRequested {
            target,
            wall_ms: self.profile.clock.now_wall(),
        }))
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

    async fn advance(&mut self, update: owner::Update) -> Result<(), RuntimeError> {
        let out = self
            .store
            .commit(move |s| {
                update
                    .step(&s.journal().head()?)?
                    .commit(|plan| s.commit(plan))
            })
            .await?;
        self.applied(out, None, None).await?;
        Ok(())
    }

    async fn apply(
        &mut self,
        step: ion_session::Step,
        guard: Option<&CancellationToken>,
        next: Option<Activation>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        let out = self
            .store
            .commit(move |s| owner::Update::from(step).commit(|plan| s.commit(plan)))
            .await?;
        self.applied(out, guard, next).await
    }

    async fn applied(
        &mut self,
        out: owner::Update<ion_session::Committed>,
        guard: Option<&CancellationToken>,
        next: Option<Activation>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        let installed = match self
            .owner
            .install(out, guard.is_some_and(CancellationToken::is_cancelled))
        {
            owner::Installation::Applied(installed) => installed,
            owner::Installation::Existing(receipt) => return Ok(Some(receipt)),
            owner::Installation::Noop => return Ok(None),
        };
        if let Some(next) = next {
            self.install(next);
        }
        for (rec, change) in installed.records {
            self.track(change);
            if let Some(out) = self.output.push(&rec) {
                self.cancel = None;
                let turn = out.turn;
                let outcome = out.outcome.clone();
                self.settled.send_replace(Some(Ok(Arc::new(out))));
                self.publish(Notice::TurnSettled {
                    turn,
                    outcome,
                    rev: rec.seq,
                    continuation: installed.continuation,
                });
            }
        }
        if installed.stop {
            self.token()?.cancel();
            self.stop_pending = true;
        }
        for work in installed.work {
            match work {
                Work::Request(turn, attempt, instructions) => {
                    self.work = drive::Work::Request(turn, attempt, instructions)
                }
                Work::Cancel(turn) => self.signal_stop(turn),
                Work::Compact(instructions) => {
                    self.start_compaction(
                        compact::Mode::Manual {
                            cancel: self.root.child_token(),
                            tx: None,
                        },
                        instructions,
                    )
                    .await?;
                }
                Work::Batch(batch) => self.queue_batch(batch),
                Work::Estimate(calls) => {
                    let room = Room::estimate(&self.store.port(), self.profile.clone()).await?;
                    self.queue_batch(Batch::recorded(calls, room));
                }
            }
        }
        Ok(None)
    }

    fn queue_batch(&mut self, mut batch: Batch) {
        batch.group_by(|tool| {
            self.profile
                .tools
                .get(tool)
                .and_then(crate::Tool::parallel_group)
        });
        self.work = drive::Work::Batch(batch);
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
