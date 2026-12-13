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
mod store;
pub(crate) use store::{Disk, Port};
mod work;

use std::{path::PathBuf, sync::Arc};

use ion_core::{
    Authority, CommitOutcome, Entry, Event, JournalError, KeyReceipt, MachineError, OperatorCall,
    Record, RecoveryProof, RequestKey, Seq, SessionId, TurnId, TurnMachine, TurnOutcome,
};
use ion_wire::{Message, ModelRef, StopReason, Usage};
use tokio::{
    sync::{Semaphore, broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    CatalogHandle, Notice, RuntimeError, RuntimeProfile, Session, SessionStatus, ToolCatalog,
};
pub(crate) use progress::Progress;
pub(crate) use scope::{EFFECT, Scope};
pub(crate) use scope::{EffectGuard, EffectTracker};
use store::Store;

const COMMANDS: usize = 64;

struct Activation {
    staged: Option<Arc<ToolCatalog>>,
    tools: ToolCatalog,
}

/// Lifecycle of a duplicate keyed admission's original turn, resolved at
/// the actor boundary: a retrying caller learns whether to wait, recover
/// explicitly, or read the settled outcome without dispatching anything.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Active,
    PassiveNeedsRecovery,
    Settled(TurnOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Started(TurnId),
    Existing {
        receipt: KeyReceipt,
        status: ReceiptStatus,
    },
}

impl Admission {
    pub fn turn(&self) -> TurnId {
        match self {
            Self::Started(turn) => *turn,
            Self::Existing { receipt, .. } => receipt.turn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub turn: TurnId,
    pub rev: Seq,
    pub outcome: TurnOutcome,
    pub text: String,
    pub usage: Usage,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CloseMode {
    #[default]
    Drain,
    StopAndJoin,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloseReport {
    pub cleanup_errors: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InterruptReport {
    pub cleanup_errors: Vec<String>,
}

pub(crate) type Reply<T> = oneshot::Sender<Result<T, RuntimeError>>;
type ResultSlot<T = TurnSummary> = Option<Result<Arc<T>, RuntimeError>>;
pub(crate) type Settlement<T = TurnSummary> = watch::Receiver<ResultSlot<T>>;
type StopReply = watch::Sender<ResultSlot<InterruptReport>>;

pub(crate) enum Command {
    Input {
        target: Option<TurnId>,
        guard: Option<CancellationToken>,
        key: Option<RequestKey>,
        input: Message,
        tx: Reply<Admission>,
    },
    Operator {
        call: OperatorCall,
        tx: Reply<Admission>,
    },
    Resume {
        proof: RecoveryProof,
        cancel: CancellationToken,
        tx: Reply<Option<TurnId>>,
    },
    Wait {
        task: bool,
        turn: TurnId,
        tx: Reply<Settlement>,
    },
    PassiveAuthority {
        tx: Reply<Option<Authority>>,
    },
    ReopenState {
        tx: Reply<ion_core::sqlite::ReopenState>,
    },
    Name {
        tx: Reply<Option<String>>,
    },
    SetName {
        name: Option<String>,
        tx: Reply<()>,
    },
    Status {
        tx: Reply<SessionStatus>,
    },
    Observe {
        tx: Reply<(crate::Observer, SessionStatus)>,
    },
    Settings {
        tx: Reply<crate::SessionSettings>,
    },
    RefreshProviders {
        active: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        summary: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        tx: Reply<()>,
    },
    SetModel {
        provider: Arc<dyn crate::ModelProvider>,
        model: ModelRef,
        context_window: Option<u64>,
        effort: Option<ion_wire::Effort>,
        tools: Option<crate::ToolUpdate>,
        tx: Reply<()>,
    },
    SetCompactionProvider {
        summarizer: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        tools: Option<crate::ToolUpdate>,
        tx: Reply<()>,
    },
    ReloadProfile {
        profile: Arc<RuntimeProfile>,
        tx: Reply<()>,
    },
    SetToolEnabled {
        tool: Arc<dyn crate::Tool>,
        enabled: bool,
        tx: Reply<()>,
    },
    SetAutoCompact {
        enabled: bool,
        tx: Reply<()>,
    },
    SetEffort {
        effort: Option<ion_wire::Effort>,
        tx: Reply<()>,
    },
    Compact {
        instructions: Option<String>,
        cancel: CancellationToken,
        tx: Reply<crate::CompactOutcome>,
    },
    MemoryArtifact {
        id: ion_core::ArtifactId,
        offset: u64,
        len: usize,
        tx: Reply<Vec<u8>>,
    },
    Page {
        after: Seq,
        limit: usize,
        tx: Reply<Vec<Record>>,
    },
}

pub(crate) enum Control {
    Interrupt(StopReply),
    Close(CloseMode),
}

pub(crate) struct SessionActor {
    store: Store,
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
    task: Option<settlement::Task>,
    active: watch::Sender<Option<TurnId>>,
    cancel: Option<CancellationToken>,
    work: drive::Work,
    batch: Option<batch::Batch>,
    interrupt: Option<StopReply>,
    stop_pending: bool,
    cleanup_start: usize,
    stop_hook: Option<JoinHandle<Result<(), crate::HookError>>>,
    report: CloseReport,
    overflow_retried: bool,
    images_unsupported: Option<ModelRef>,
    hint: hints::Hint,
    sent: Option<ion_wire::ResponsePrefix>,
    anchor: Option<ion_wire::Continuation>,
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
        let (store, history) = Store::open(path, notices.clone(), workspace).await?;
        let id = store.call(|s| Ok(s.journal().head()?.session)).await?;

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
        let actor = Self {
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
            overflow_retried: false,
            images_unsupported: None,
            hint: hints::Hint::default(),
            sent: None,
            anchor: None,
        };
        let task = tokio::spawn(actor.run(rx, urgent));
        Ok(Session {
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
            if let Some(task) = self.task.take() {
                task.finish(Err(err.clone()));
            }
            if let Some(tx) = self.interrupt {
                tx.send_replace(Some(Err(err.clone())));
            }
            let _ = self.store.close().await;
            return Err(err);
        }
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
                    if let Some(active) = &head.active
                        && !self.has_active_worker()
                    {
                        return Err(RuntimeError::PassiveTurn(active.turn));
                    }
                    if !self.profile.provider.available() {
                        return Err(ion_wire::WireError::Auth("No model available".into()).into());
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
            None => Ok(Admission::Started(turn)),
            Some(rec) => {
                let status = self.receipt_status(&head, &rec);
                Ok(Admission::Existing {
                    receipt: rec,
                    status,
                })
            }
        }
    }

    fn receipt_status(&self, head: &ion_core::JournalHead, rec: &KeyReceipt) -> ReceiptStatus {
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
            Err(ion_wire::WireError::Auth("Paused model unavailable".into()).into())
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

    async fn head(&self) -> Result<ion_core::JournalHead, RuntimeError> {
        self.store.call(|s| Ok(s.journal().head()?)).await
    }

    async fn advance(
        &mut self,
        ev: Event,
        approved: Option<drive::Approved>,
    ) -> Result<(), RuntimeError> {
        let (step, out, records) = self
            .store
            .call(move |s| {
                let step = TurnMachine::step(&s.journal().head()?, None, ev)?;
                let (out, records) = s.apply_plan(step.plan)?;
                Ok((step.effects, out, records))
            })
            .await?;
        self.applied(step, out, records, approved, None).await?;
        Ok(())
    }

    async fn apply(
        &mut self,
        step: ion_core::Step,
        guard: Option<&CancellationToken>,
        next: Option<Activation>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        let (out, records) = self.store.call(move |s| s.apply_plan(step.plan)).await?;
        if matches!(out, Some(CommitOutcome::Applied(_)))
            && let Some(next) = next
        {
            self.install(next);
        }
        self.applied(step.effects, out, records, None, guard).await
    }

    async fn applied(
        &mut self,
        effects: Vec<ion_core::Effect>,
        out: Option<CommitOutcome>,
        records: Vec<Record>,
        mut approved: Option<drive::Approved>,
        guard: Option<&CancellationToken>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        if let Some(CommitOutcome::Existing(rec)) = out {
            return Ok(Some(rec));
        }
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
            if let Entry::TurnEnded { turn, outcome, .. } = rec.entry {
                self.cancel = None;
                self.batch = None;
                let out = self
                    .store
                    .call(move |s| s.summary(turn))
                    .await?
                    .ok_or_else(|| MachineError::InvalidEvent("missing turn summary".into()))?;
                self.settled.send_replace(Some(Ok(Arc::new(out))));
                self.publish(Notice::TurnSettled {
                    turn,
                    outcome,
                    rev: rec.seq,
                    continuation: effects.iter().find_map(|eff| match eff {
                        ion_core::Effect::Compact { continuation, .. } => *continuation,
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
        let tools = staged.as_deref().unwrap_or(&self.profile.tools).clone();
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
