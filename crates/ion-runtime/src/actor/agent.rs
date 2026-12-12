//! Experimental single-owner SDK. One joined future per user task, not per effect.
mod drive;

use std::{path::PathBuf, sync::Arc};

use ion_core::{
    CommitOutcome, Effect, Event, KeyReceipt, MachineError, RecoveryProof, RequestKey, Step,
    TurnId, TurnMachine,
};
use ion_wire::{ContentPart, Message, Role};
use tokio::{
    sync::{broadcast, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{
    join_error,
    store::{Owner, Port, Store},
};
use crate::{Notice, Observer, Record, Runtime, RuntimeError, RuntimeProfile, Seq, TurnSummary};

pub enum Input {
    Prompt {
        key: Option<RequestKey>,
        message: Message,
    },
    Recover(RecoveryProof),
}

impl Input {
    pub fn text(text: impl Into<String>) -> Self {
        Self::prompt(text, None)
    }

    pub fn prompt(text: impl Into<String>, key: Option<RequestKey>) -> Self {
        Self::Prompt {
            key,
            message: Message {
                role: Role::User,
                parts: vec![ContentPart::Text(text.into())],
            },
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Finished(TurnSummary),
    Existing(KeyReceipt),
}

/// Experimental, single-owner alternative to Session for fixed tool catalogs.
/// Adjacent parallel-safe tools overlap. Context overflow gets one recovery per turn.
/// Use join for settlement; a turn end in a feed may have a continuation.
pub struct Agent {
    store: Store,
    path: Option<PathBuf>,
    profile: Arc<RuntimeProfile>,
    notices: broadcast::Sender<Notice>,
    task: Option<Task>,
}

/// A disposable cursor. Catch-up and broadcast overlap; only the journal
/// advances the cursor. A slow reader never stalls dispatch or owns a lease.
pub struct Feed {
    port: Port,
    observer: Observer,
    after: Seq,
    replay: bool,
    page: std::collections::VecDeque<Record>,
}

impl Feed {
    pub fn revision(&self) -> Seq {
        self.after
    }

    pub async fn next(&mut self) -> Result<Notice, RuntimeError> {
        loop {
            if let Some(rec) = self.page.pop_front() {
                self.after = rec.seq;
                return Ok(Notice::Committed(rec));
            }
            if self.replay {
                let after = self.after;
                self.page = self
                    .port
                    .call(move |s| Ok(s.journal().records_from(after, 32)?.into()))
                    .await?;
                self.replay = !self.page.is_empty();
                if self.replay {
                    continue;
                }
            }
            match self.observer.recv().await.ok_or(RuntimeError::Closed)? {
                Notice::Lagged { .. } => self.replay = true,
                Notice::Committed(rec) if rec.seq <= self.after => {}
                Notice::Committed(rec) if rec.seq.0 == self.after.0.saturating_add(1) => {
                    self.after = rec.seq;
                    return Ok(Notice::Committed(rec));
                }
                Notice::Committed(_) => self.replay = true,
                Notice::Live { rev, .. } if rev != self.after => {}
                note => return Ok(note),
            }
        }
    }
}

struct Task {
    active: watch::Receiver<Option<TurnId>>,
    stop: CancellationToken,
    join: JoinHandle<Result<Outcome, RuntimeError>>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Agent {
    pub async fn memory(runtime: &Runtime) -> Result<Self, RuntimeError> {
        Self::open(runtime, None).await
    }

    pub async fn saved(runtime: &Runtime, path: impl Into<PathBuf>) -> Result<Self, RuntimeError> {
        Self::open(runtime, Some((path.into(), true))).await
    }

    pub async fn existing(
        runtime: &Runtime,
        path: impl Into<PathBuf>,
    ) -> Result<Self, RuntimeError> {
        Self::open(runtime, Some((path.into(), false))).await
    }

    async fn open(runtime: &Runtime, path: Option<(PathBuf, bool)>) -> Result<Self, RuntimeError> {
        let profile = runtime.profile().clone();
        profile.validate()?;
        if profile.restorer.is_some() {
            return Err(RuntimeError::InvalidConfig(
                "Agent requires a fixed tool catalog".into(),
            ));
        }
        let (notices, _) = broadcast::channel(256);
        let (store, binding) = Store::open(
            path,
            notices.clone(),
            profile.cwd().to_str().map(str::to_owned),
        )
        .await?;
        if binding.is_some() {
            let workspace = store.call(|s| Ok(s.reopen_state()?.workspace)).await?;
            if workspace.as_deref().map(std::path::Path::new) != Some(profile.cwd()) {
                store.close().await?;
                return Err(RuntimeError::InvalidConfig(
                    "saved session belongs to another or unknown workspace".into(),
                ));
            }
        }
        Ok(Self {
            store,
            path: binding.map(|h| h.path().to_owned()),
            profile,
            notices,
            task: None,
        })
    }

    pub fn follow(&self, after: Seq) -> Feed {
        Feed {
            port: self.store.port(),
            observer: Observer(self.notices.subscribe()),
            after,
            replay: true,
            page: Default::default(),
        }
    }

    pub async fn revision(&self) -> Result<Seq, RuntimeError> {
        self.store.call(|s| Ok(s.journal().head()?.rev)).await
    }

    pub async fn page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, RuntimeError> {
        self.store
            .call(move |s| Ok(s.journal().records_from(after, limit.min(256))?))
            .await
    }

    pub async fn recovery(&self) -> Result<Option<RecoveryProof>, RuntimeError> {
        if self.task.is_some() {
            return Ok(None);
        }
        self.store
            .call(|s| {
                let head = s.journal().head()?;
                Ok(head.active.map(|a| RecoveryProof::CustodyLost {
                    session_id: head.session,
                    turn: a.turn,
                    generation: a.generation,
                }))
            })
            .await
    }

    /// Schedules a task. Only a committed record or a receipt proves admission.
    pub fn start(&mut self, input: Input) -> Result<(), RuntimeError> {
        if self.task.is_some() {
            return Err(RuntimeError::InvalidConfig(
                "join the previous task first".into(),
            ));
        }
        let port = self.store.port();
        // Dropping the SDK owner requests stop but must not release the lease
        // while an effect can still complete or its observation is outstanding.
        let lease = port.retain().ok_or(RuntimeError::Closed)?;
        let stop = CancellationToken::new();
        let (active, target) = watch::channel(None);
        let driver = Driver {
            active,
            path: self.path.clone(),
            port,
            profile: self.profile.clone(),
            stop: stop.clone(),
            notices: self.notices.clone(),
        };
        let join = tokio::spawn(async move {
            let _lease = lease;
            // A failed driver can leave a passive turn with the same ID.
            // Revoke outstanding steering futures even before the owner joins.
            let _revoke = driver.stop.clone().drop_guard();
            driver.run(input).await
        });
        self.task = Some(Task {
            active: target,
            stop,
            join,
        });
        Ok(())
    }

    pub fn running(&self) -> bool {
        self.task.is_some()
    }

    /// A target for steering, not evidence that the task has settled.
    pub fn active_turn(&self) -> Option<TurnId> {
        let task = self.task.as_ref()?;
        if task.stop.is_cancelled() || task.join.is_finished() {
            return None;
        }
        *task.active.borrow()
    }

    /// Targets the observed physical turn, never a later prompt or continuation.
    /// Keep the key if the caller may abandon the acknowledgement.
    pub fn steer(
        &self,
        turn: TurnId,
        key: Option<RequestKey>,
        text: &str,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send + use<> {
        let port = self.store.port();
        let target = self
            .task
            .as_ref()
            .filter(|_| self.active_turn() == Some(turn))
            .map(|t| t.stop.clone());
        let clock = self.profile.clock.clone();
        let input = Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text.into())],
        };
        async move {
            port.call(move |s| {
                let head = s.journal().head()?;
                let receipt = key
                    .as_ref()
                    .map(|key| s.journal().lookup_key(key))
                    .transpose()?
                    .flatten();
                let ev = Event::Steer {
                    turn,
                    key,
                    input,
                    wall_ms: clock.now_wall(),
                };
                let step = TurnMachine::step(&head, receipt.as_ref(), ev)?;
                if receipt.is_some() {
                    return Ok(());
                }
                if target.is_none_or(|stop| stop.is_cancelled()) {
                    return Err(RuntimeError::PassiveTurn(turn));
                }
                commit(s, step)?;
                Ok(())
            })
            .await
        }
    }

    pub fn stop(&self) {
        if let Some(task) = &self.task {
            task.stop.cancel();
        }
    }

    /// Cancellation-safe: losing a select race never loses the result or stops work.
    pub async fn join(&mut self) -> Result<Outcome, RuntimeError> {
        let task = self.task.as_mut().ok_or(MachineError::NoActiveTurn)?;
        let result = (&mut task.join).await;
        self.task = None;
        result.map_err(join_error)?
    }

    pub async fn prompt(&mut self, text: impl Into<String>) -> Result<TurnSummary, RuntimeError> {
        self.start(Input::text(text))?;
        match self.join().await? {
            Outcome::Finished(end) => Ok(end),
            Outcome::Existing(_) => {
                Err(MachineError::InvalidEvent("unkeyed prompt returned a receipt".into()).into())
            }
        }
    }

    pub async fn close(mut self) -> Result<(), RuntimeError> {
        let result = if self.running() {
            self.stop();
            self.join().await.map(drop)
        } else {
            Ok(())
        };
        self.store.close().await?;
        result
    }
}

struct Driver {
    active: watch::Sender<Option<TurnId>>,
    path: Option<PathBuf>,
    port: Port,
    profile: Arc<RuntimeProfile>,
    stop: CancellationToken,
    notices: broadcast::Sender<Notice>,
}

impl Driver {
    async fn run(&self, input: Input) -> Result<Outcome, RuntimeError> {
        let p = self.profile.clone();
        let active = self.active.clone();
        let start = self
            .port
            .call(move |s| {
                let db = s.journal();
                let head = db.head()?;
                let wall_ms = p.clock.now_wall();
                let authority = p.authority();
                let (turn, ev) = match input {
                    Input::Prompt { key, message } => {
                        let receipt = key
                            .as_ref()
                            .map(|k| db.lookup_key(k))
                            .transpose()?
                            .flatten();
                        let ev = Event::Submit {
                            key,
                            input: message,
                            authority,
                            wall_ms,
                        };
                        if let Some(rec) = receipt {
                            TurnMachine::step(&head, Some(&rec), ev)?;
                            return Ok(Err(rec));
                        }
                        if let Some(active) = head.active {
                            return Err(RuntimeError::PassiveTurn(active.turn));
                        }
                        (head.next_turn, ev)
                    }
                    Input::Recover(proof) => {
                        proof.check(&head)?;
                        let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
                        if active.is_operator() {
                            return Err(RuntimeError::InvalidConfig(
                                "operator recovery requires Session".into(),
                            ));
                        }
                        (
                            active.turn,
                            Event::Resume {
                                proof,
                                authority,
                                wall_ms,
                            },
                        )
                    }
                };
                if !p.provider.available() {
                    return Err(ion_wire::WireError::Auth("No model available".into()).into());
                }
                let step = TurnMachine::step(&head, None, ev)?;
                let effects = commit(s, step)?;
                active.send_replace(Some(turn));
                Ok(Ok((head.session, turn, effects)))
            })
            .await?;
        match start {
            Err(receipt) => Ok(Outcome::Existing(receipt)),
            Ok((id, turn, effects)) => self.drive(id, turn, effects).await.map(Outcome::Finished),
        }
    }

    async fn advance(&self, ev: Event) -> Result<Vec<Effect>, RuntimeError> {
        self.port
            .call(move |s| {
                let step = TurnMachine::step(&s.journal().head()?, None, ev)?;
                commit(s, step)
            })
            .await
    }
}

fn commit(s: &mut Owner, step: Step) -> Result<Vec<Effect>, RuntimeError> {
    if let (Some(CommitOutcome::Existing(_)), _) = s.apply_plan(step.plan)? {
        return Err(MachineError::InvalidEvent("unexpected duplicate admission".into()).into());
    }
    Ok(step.effects)
}
