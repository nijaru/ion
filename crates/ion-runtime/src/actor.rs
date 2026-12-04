mod drive;
mod store;
mod work;

use std::{collections::VecDeque, path::PathBuf, sync::Arc};

use ion_core::{
    Authority, CommitOutcome, DispatchedCall, Entry, Event, JournalError, KeyReceipt, MachineError,
    RecoveryProof, RequestKey, TurnId, TurnMachine, TurnOutcome,
};
use ion_wire::{Message, Usage};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{Notice, RuntimeError, RuntimeProfile, Session};
pub(crate) use store::EFFECT;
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
    Steer {
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
        tx: Reply<Admission>,
    },
    Resume {
        proof: RecoveryProof,
        tx: Reply<Option<TurnId>>,
    },
    Wait {
        turn: TurnId,
        tx: Reply<Settlement>,
    },
    Interrupt {
        tx: Reply<InterruptReport>,
    },
    Close(CloseMode),
}

pub(crate) struct SessionActor {
    store: Store,
    profile: Arc<RuntimeProfile>,
    authority: Authority,
    notices: broadcast::Sender<Notice>,
    settled: watch::Sender<Option<Result<TurnSummary, RuntimeError>>>,
    cancel: Option<CancellationToken>,
    work: Option<drive::Work>,
    calls: VecDeque<DispatchedCall>,
    approved: bool,
    budget: usize,
    interrupts: Vec<Reply<InterruptReport>>,
    cleanup_start: usize,
    stop_hook: Option<JoinHandle<Result<(), crate::HookError>>>,
    report: CloseReport,
}

impl SessionActor {
    pub(crate) async fn open(
        profile: Arc<RuntimeProfile>,
        path: Option<(PathBuf, bool)>,
    ) -> Result<Session, RuntimeError> {
        let (store, path) = Store::open(path).await?;

        let (notices, _) = broadcast::channel(256);
        let (tx, rx) = mpsc::channel(COMMANDS);
        let (settled, _) = watch::channel(None);
        let weak = notices.downgrade();
        let actor = Self {
            authority: profile.authority(),
            store,
            profile,
            notices,
            settled,
            cancel: None,
            work: None,
            calls: VecDeque::new(),
            approved: false,
            budget: 0,
            interrupts: Vec::new(),
            cleanup_start: 0,
            stop_hook: None,
            report: CloseReport::default(),
        };
        let task = tokio::spawn(actor.run(rx));
        Ok(Session {
            tx,
            notices: weak,
            path,
            task,
        })
    }

    async fn run(mut self, mut rx: mpsc::Receiver<Command>) -> Result<CloseReport, RuntimeError> {
        if let Err(err) = self.drive(&mut rx).await {
            drop(rx);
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
        self.store.close().await?;
        Ok(self.report)
    }

    async fn drive(&mut self, rx: &mut mpsc::Receiver<Command>) -> Result<(), RuntimeError> {
        let mut closing = false;
        loop {
            if self.cancel.is_none() && self.stop_hook.is_none() {
                if !self.interrupts.is_empty() {
                    let report = InterruptReport {
                        cleanup_errors: self.report.cleanup_errors[self.cleanup_start..].to_vec(),
                    };
                    for tx in self.interrupts.drain(..) {
                        let _ = tx.send(Ok(report.clone()));
                    }
                }
                if closing {
                    return Ok(());
                }
            }
            tokio::select! {
                biased;
                cmd = rx.recv(), if !closing => {
                    match cmd {
                        Some(Command::Close(mode)) => {
                            closing = true;
                            rx.close();
                            while rx.try_recv().is_ok() {}
                            if mode == CloseMode::StopAndJoin && self.cancel.is_some() {
                                self.stop().await?;
                            }
                        }
                        Some(cmd) => self.handle(cmd).await?,
                        None => {
                            closing = true;
                            if self.cancel.is_some() {
                                self.stop().await?;
                            }
                        }
                    }
                }
                out = async {
                    match &mut self.stop_hook {
                        Some(job) => job.await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.stop_hook = None;
                    match out {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => self.report.cleanup_errors.push(err.to_string()),
                        Err(err) => self.report.cleanup_errors.push(err.to_string()),
                    }
                }
                out = async {
                    match &mut self.work {
                        Some(work) => (&mut work.join).await,
                        None => std::future::pending().await,
                    }
                }, if self.stop_hook.is_none() => {
                    self.work = None;
                    self.complete(out.map_err(join_error)?).await?;
                }
                () = std::future::ready(()), if self.work.is_none() && self.stop_hook.is_none() && !self.calls.is_empty() => {
                    self.dispatch().await?;
                }
            }
        }
    }

    async fn handle(&mut self, cmd: Command) -> Result<(), RuntimeError> {
        let wall_ms = self.profile.clock.now_wall();
        match cmd {
            Command::Submit { key, input, tx } => {
                let ev = Event::Submit {
                    key: key.clone(),
                    input,
                    authority: self.authority.clone(),
                    wall_ms,
                };
                reply(tx, self.admit(ev, key).await)?;
            }
            Command::Steer {
                turn,
                key,
                input,
                tx,
            } => {
                let ev = Event::Steer {
                    turn,
                    key: key.clone(),
                    input,
                    wall_ms,
                };
                reply(tx, self.admit(ev, key).await)?;
            }
            Command::Resume { proof, tx } => {
                let out = self.resume(proof).await;
                reply(tx, out)?;
            }
            Command::Wait { turn, tx } => {
                let _ = tx.send(self.wait(turn).await);
            }
            Command::Interrupt { tx } => match self.stop().await {
                Ok(true) => self.interrupts.push(tx),
                Ok(false) => {
                    let _ = tx.send(Ok(InterruptReport::default()));
                }
                Err(err) => reply(tx, Err(err))?,
            },
            Command::Close(_) => {
                return Err(MachineError::InvalidEvent("unexpected close".into()).into());
            }
        }
        Ok(())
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
        if rec.is_some()
            && let Event::Steer {
                turn,
                key,
                input,
                wall_ms,
            } = &ev
            && head.active.as_ref().map(|a| a.turn) != Some(*turn)
        {
            let entry = Entry::SteerAdmitted {
                turn: *turn,
                key: key.clone(),
                input: input.clone(),
                wall_ms: *wall_ms,
            };
            let (out, _) = self
                .store
                .call(move |s| {
                    s.commit(ion_core::CommitPlan {
                        expected_rev: head.rev,
                        entries: vec![entry],
                    })
                })
                .await?;
            return match out {
                CommitOutcome::Existing(rec) => Ok(Admission::Existing(rec)),
                CommitOutcome::Applied(_) => Err(JournalError::InvalidTransition(
                    "retry applied a new admission".into(),
                )
                .into()),
            };
        }
        let step = TurnMachine::step(&head, rec.as_ref(), ev)?;
        let turn = step
            .receipt
            .ok_or_else(|| MachineError::InvalidEvent("missing admission receipt".into()))?;
        if let Some(rec) = rec {
            return Ok(Admission::Existing(rec));
        }
        Ok(self
            .apply(step)
            .await?
            .map_or(Admission::Started(turn), Admission::Existing))
    }

    async fn resume(&mut self, proof: RecoveryProof) -> Result<Option<TurnId>, RuntimeError> {
        let head = self.head().await?;
        let Some(a) = head.active else {
            return Ok(None);
        };
        if self.cancel.is_some() {
            return Err(MachineError::TurnActive(a.turn).into());
        }
        let turn = a.turn;
        let ev = Event::Resume {
            proof,
            authority: self.authority.clone(),
            wall_ms: self.profile.clock.now_wall(),
        };
        self.advance(ev).await?;
        Ok(Some(turn))
    }

    async fn wait(&self, turn: TurnId) -> Result<Settlement, RuntimeError> {
        if let Some(out) = self.store.call(move |s| Ok(s.summary(turn))).await? {
            return Ok(watch::channel(Some(Ok(out))).1);
        }
        let head = self.head().await?;
        let active = head.active.as_ref().map(|a| a.turn);
        if active == Some(turn) {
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
        if head.active.is_none() {
            return Ok(self.stop_hook.is_some());
        }
        if self.cancel.is_none() {
            return Err(MachineError::InvalidEvent(
                "resume the passive turn before interrupting".into(),
            )
            .into());
        }
        self.advance(Event::StopRequested {
            wall_ms: self.profile.clock.now_wall(),
        })
        .await?;
        Ok(true)
    }

    async fn head(&self) -> Result<ion_core::JournalHead, RuntimeError> {
        self.store.call(|s| Ok(s.journal().head()?)).await
    }

    async fn advance(&mut self, ev: Event) -> Result<(), RuntimeError> {
        let head = self.head().await?;
        let step = TurnMachine::step(&head, None, ev)?;
        drop(head);
        self.apply(step).await?;
        Ok(())
    }

    async fn apply(&mut self, step: ion_core::Step) -> Result<Option<KeyReceipt>, RuntimeError> {
        let Some(plan) = step.plan else {
            return Ok(None);
        };
        let (out, records) = self.store.call(move |s| s.commit(plan)).await?;
        if let CommitOutcome::Existing(rec) = out {
            return Ok(Some(rec));
        }
        for rec in records {
            if matches!(rec.entry, Entry::TurnStarted { .. }) {
                self.settled = watch::channel(None).0;
                self.cleanup_start = self.report.cleanup_errors.len();
            }
            self.publish(Notice::Committed(rec.clone()));
            if let Entry::TurnEnded { turn, outcome, .. } = rec.entry {
                self.cancel = None;
                self.calls.clear();
                self.approved = false;
                let out = self
                    .store
                    .call(move |s| Ok(s.summary(turn)))
                    .await?
                    .ok_or_else(|| MachineError::InvalidEvent("missing turn summary".into()))?;
                self.settled.send_replace(Some(Ok(out)));
                self.publish(Notice::TurnSettled { turn, outcome });
            }
        }
        for eff in step.effects {
            self.effect(eff).await?;
        }
        Ok(None)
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
