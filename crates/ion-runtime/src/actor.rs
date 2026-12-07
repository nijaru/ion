mod compact;
mod control;
mod drive;
mod hints;
mod images;
mod progress;
mod scope;
mod store;
mod work;

use std::{collections::VecDeque, path::PathBuf, sync::Arc};

use ion_core::{
    Authority, CommitOutcome, DispatchedCall, Entry, Event, JournalError, KeyReceipt, MachineError,
    OperatorCall, Record, RecoveryProof, RequestKey, Seq, SessionId, TurnId, TurnMachine,
    TurnOutcome,
};
use ion_wire::{Message, ModelRef, Usage};
use tokio::{
    sync::{Semaphore, broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{CatalogHandle, Notice, RuntimeError, RuntimeProfile, Session, SessionStatus};
pub(crate) use progress::Progress;
pub(crate) use scope::{EFFECT, Scope};
pub use scope::{EffectGuard, EffectTracker};
use store::Store;

const COMMANDS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Started(TurnId),
    Existing(KeyReceipt),
}

impl Admission {
    pub fn turn(&self) -> TurnId {
        match self {
            Self::Started(turn) => *turn,
            Self::Existing(rec) => rec.turn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub turn: TurnId,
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
pub(crate) type Settlement = watch::Receiver<Option<Result<TurnSummary, RuntimeError>>>;

pub(crate) enum Command {
    Submit {
        key: Option<RequestKey>,
        input: Message,
        tx: Reply<Admission>,
    },
    Operator {
        call: OperatorCall,
        tx: Reply<Admission>,
    },
    Steer {
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
        tx: Reply<Admission>,
    },
    Resume {
        proof: RecoveryProof,
        tools: Vec<Arc<dyn crate::Tool>>,
        tx: Reply<Option<TurnId>>,
    },
    Wait {
        turn: TurnId,
        tx: Reply<Settlement>,
    },
    PassiveAuthority {
        proof: Option<RecoveryProof>,
        tx: Reply<Option<Authority>>,
    },
    ReopenState {
        tx: Reply<ion_core::sqlite::ReopenState>,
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
    ReloadProvider {
        provider: Arc<dyn crate::ModelProvider>,
        expected: ModelRef,
        tx: Reply<()>,
    },
    SetModel {
        provider: Arc<dyn crate::ModelProvider>,
        model: ModelRef,
        context_window: Option<u64>,
        effort: Option<ion_wire::Effort>,
        tx: Reply<()>,
    },
    SetCompactionProvider {
        summarizer: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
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
    Interrupt(Reply<InterruptReport>),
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
    settled: watch::Sender<Option<Result<TurnSummary, RuntimeError>>>,
    cancel: Option<CancellationToken>,
    work: Option<drive::Work>,
    calls: VecDeque<DispatchedCall>,
    approved: bool,
    budget: usize,
    image_room: usize,
    interrupts: Vec<Reply<InterruptReport>>,
    cleanup_start: usize,
    stop_hook: Option<JoinHandle<Result<(), crate::HookError>>>,
    report: CloseReport,
    overflow_retried: bool,
    images_unsupported: Option<ModelRef>,
    sent_images: bool,
    hint: hints::Hint,
    pending_compaction: Option<compact::Scheduled>,
    compacting: bool,
    manual_compact: Option<Reply<crate::CompactOutcome>>,
}

impl SessionActor {
    pub(crate) async fn open(
        profile: Arc<RuntimeProfile>,
        path: Option<(PathBuf, bool)>,
    ) -> Result<Session, RuntimeError> {
        let children = Arc::new(Semaphore::new(scope::MAX_ACTIVE_CHILDREN));
        Self::open_scoped(profile, path, CancellationToken::new(), children, 0).await
    }

    async fn open_scoped(
        profile: Arc<RuntimeProfile>,
        path: Option<(PathBuf, bool)>,
        root: CancellationToken,
        children: Arc<Semaphore>,
        depth: u8,
    ) -> Result<Session, RuntimeError> {
        profile.validate()?;
        let (notices, _) = broadcast::channel(256);
        let (store, path) = Store::open(path, notices.clone()).await?;
        let id = store.call(|s| Ok(s.journal().head()?.session)).await?;

        let (tx, rx) = mpsc::channel(COMMANDS);
        let (settled, _) = watch::channel(None);
        let weak = notices.downgrade();
        let (control, urgent) = mpsc::channel(COMMANDS);
        let (terminal, error) = watch::channel(None);
        let catalog = if depth == 0 {
            CatalogHandle::new(profile.tools.clone())
        } else {
            CatalogHandle::restricted(profile.tools.clone())
        };
        let actor = Self {
            catalog: catalog.clone(),
            path: path.clone(),
            root,
            id: id.clone(),
            children,
            depth,
            terminal,
            store,
            profile,
            notices,
            settled,
            cancel: None,
            work: None,
            calls: VecDeque::new(),
            approved: false,
            budget: 0,
            image_room: crate::TOOL_IMAGE_BYTES,
            interrupts: Vec::new(),
            cleanup_start: 0,
            stop_hook: None,
            report: CloseReport::default(),
            overflow_retried: false,
            images_unsupported: None,
            sent_images: false,
            hint: hints::Hint::default(),
            pending_compaction: None,
            compacting: false,
            manual_compact: None,
        };
        let task = tokio::spawn(actor.run(rx, urgent));
        Ok(Session {
            restorer: Default::default(),
            tx,
            control,
            error,
            catalog,
            id,
            notices: weak,
            path,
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
            if let Some(work) = self.work.take() {
                let _ = work.join.await;
            }
            if let Some(job) = self.stop_hook.take() {
                job.abort();
                let _ = job.await;
            }
            self.settled.send_replace(Some(Err(err.clone())));
            for tx in self.interrupts {
                let _ = tx.send(Err(err.clone()));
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
        key: Option<RequestKey>,
    ) -> Result<Admission, RuntimeError> {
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
        let step = TurnMachine::step(&head, rec.as_ref(), ev)?;
        let turn = step
            .receipt
            .ok_or_else(|| MachineError::InvalidEvent("missing admission receipt".into()))?;
        if let Some(rec) = rec {
            return Ok(Admission::Existing(rec));
        }
        if self.compacting {
            return Err(RuntimeError::Compacting);
        }
        Ok(self
            .apply(step)
            .await?
            .map_or(Admission::Started(turn), Admission::Existing))
    }

    fn require_model(&self) -> Result<(), RuntimeError> {
        if self.profile.provider.available() {
            Ok(())
        } else {
            Err(ion_wire::WireError::Auth("Paused model unavailable".into()).into())
        }
    }

    async fn passive_authority(
        &self,
        proof: Option<RecoveryProof>,
    ) -> Result<Option<Authority>, RuntimeError> {
        if self.has_active_worker() {
            return Ok(None);
        }
        let head = self.head().await?;
        let Some(a) = head.active.as_ref().filter(|a| !a.is_operator()) else {
            return Ok(None);
        };
        if let Some(proof) = proof {
            proof.check(&head)?;
            self.require_model()?;
        }
        Ok(a.authority().cloned())
    }

    async fn resume(
        &mut self,
        proof: RecoveryProof,
        tools: Vec<Arc<dyn crate::Tool>>,
    ) -> Result<Option<TurnId>, RuntimeError> {
        let head = self.head().await?;
        let Some(a) = &head.active else {
            return Ok(None);
        };
        if self.cancel.is_some() {
            return Err(MachineError::TurnActive(a.turn).into());
        }
        let turn = a.turn;
        let (authority, next) = if a.is_operator() {
            // Recovery observes lost custody; it cannot dispatch an operator command.
            (
                a.authority()
                    .cloned()
                    .ok_or(MachineError::AuthorityMismatch)?,
                None,
            )
        } else {
            self.require_model()?;
            self.activate();
            let mut profile = self.profile.clone();
            for tool in tools {
                let p = Arc::make_mut(&mut profile);
                p.tools = p.tools.with_tool(tool)?;
            }
            (profile.authority(), Some(profile))
        };
        let ev = Event::Resume {
            proof,
            authority,
            wall_ms: self.profile.clock.now_wall(),
        };
        let step = TurnMachine::step(&head, None, ev)?;
        if let Some(profile) = next {
            self.catalog.set_active(profile.tools.clone());
            self.profile = profile;
        }
        self.apply(step).await?;
        Ok(Some(turn))
    }

    async fn wait(&self, turn: TurnId) -> Result<Settlement, RuntimeError> {
        if let Some(out) = self.store.call(move |s| Ok(s.summary(turn))).await? {
            return Ok(watch::channel(Some(Ok(out))).1);
        }
        let head = self.head().await?;
        let active = head.active.as_ref().map(|a| a.turn);
        if active == Some(turn) {
            self.require_worker(turn)?;
            return Ok(self.settled.subscribe());
        }
        Err(MachineError::StaleTurn {
            expected: turn,
            active,
        }
        .into())
    }

    async fn stop(&mut self) -> Result<bool, RuntimeError> {
        let head = self.head().await?;
        let Some(active) = head.active else {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
                return Ok(true);
            }
            return Ok(self.stop_hook.is_some());
        };
        self.require_worker(active.turn)?;
        self.advance(Event::StopRequested {
            wall_ms: self.profile.clock.now_wall(),
        })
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

    async fn advance(&mut self, ev: Event) -> Result<(), RuntimeError> {
        let (step, out, records) = self
            .store
            .call(move |s| {
                let step = TurnMachine::step(&s.journal().head()?, None, ev)?;
                let (out, records) = s.apply_plan(step.plan)?;
                Ok((step.effects, out, records))
            })
            .await?;
        self.applied(step, out, records).await?;
        Ok(())
    }

    async fn apply(&mut self, step: ion_core::Step) -> Result<Option<KeyReceipt>, RuntimeError> {
        let (out, records) = self.store.call(move |s| s.apply_plan(step.plan)).await?;
        self.applied(step.effects, out, records).await
    }

    async fn applied(
        &mut self,
        effects: Vec<ion_core::Effect>,
        out: Option<CommitOutcome>,
        records: Vec<Record>,
    ) -> Result<Option<KeyReceipt>, RuntimeError> {
        if let Some(CommitOutcome::Existing(rec)) = out {
            return Ok(Some(rec));
        }
        for rec in records {
            if matches!(
                rec.entry,
                Entry::TurnStarted { .. } | Entry::OperatorStarted { .. }
            ) {
                self.settled = watch::channel(None).0;
                self.cleanup_start = self.report.cleanup_errors.len();
                self.overflow_retried = false;
            }
            if matches!(rec.entry, Entry::SteerAdmitted { .. })
                && let Some(scheduled) = &mut self.pending_compaction
            {
                scheduled.defer();
            }
            if let Entry::TurnEnded { turn, outcome, .. } = rec.entry {
                self.cancel = None;
                self.calls.clear();
                self.approved = false;
                if let Some(req) = self.pending_compaction.take()
                    && outcome == TurnOutcome::Completed
                    && !self.root.is_cancelled()
                {
                    self.manual_compaction(req.request).await?;
                }
                let out = self
                    .store
                    .call(move |s| Ok(s.summary(turn)))
                    .await?
                    .ok_or_else(|| MachineError::InvalidEvent("missing turn summary".into()))?;
                self.settled.send_replace(Some(Ok(out)));
                self.publish(Notice::TurnSettled { turn, outcome });
            }
        }
        for eff in effects {
            self.effect(eff).await?;
        }
        Ok(None)
    }

    fn activate(&mut self) -> bool {
        if let Some(tools) = self.catalog.take() {
            self.catalog.set_active(tools.clone());
            Arc::make_mut(&mut self.profile).tools = tools;
            return true;
        }
        false
    }

    fn publish(&self, notice: Notice) {
        let _ = self.notices.send(notice);
    }
}

fn reply<T>(tx: Reply<T>, out: Result<T, RuntimeError>) -> Result<(), RuntimeError> {
    let fatal = match &out {
        Err(
            err @ RuntimeError::Journal(JournalError::CommitUncertain(_) | JournalError::Fenced),
        ) => Some(err.clone()),
        _ => None,
    };
    let _ = tx.send(out);
    fatal.map_or(Ok(()), Err)
}

pub(crate) fn join_error(err: tokio::task::JoinError) -> RuntimeError {
    RuntimeError::Io(Arc::new(std::io::Error::other(err)))
}
