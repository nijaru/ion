use std::sync::Arc;

use ion_session::{Event, MachineError};
use tokio::sync::{mpsc, watch};

use super::{CloseMode, Command, InterruptReport, SessionActor, StopReply, reply};
use crate::RuntimeError;

pub(super) struct Inbox {
    rx: mpsc::Receiver<Command>,
    urgent: mpsc::Receiver<StopReply>,
    shutdown: watch::Receiver<Option<CloseMode>>,
    closing: Option<CloseMode>,
}

enum Wake<T> {
    Step(T),
    Work(super::drive::Next),
    Closed,
}

impl Inbox {
    pub(super) fn closing(&self) -> bool {
        self.closing.is_some() || !matches!(self.shutdown.has_changed(), Ok(false))
    }

    pub(super) fn new(
        rx: mpsc::Receiver<Command>,
        urgent: mpsc::Receiver<StopReply>,
        shutdown: watch::Receiver<Option<CloseMode>>,
    ) -> Self {
        Self {
            rx,
            urgent,
            shutdown,
            closing: None,
        }
    }
}

impl SessionActor {
    // A model step can wait on hooks, summarization or inference. Service the
    // same control plane at every wait, without detaching the worker on error.
    pub(super) async fn next_work(
        &mut self,
        inbox: &mut Inbox,
    ) -> Result<Option<super::drive::Next>, RuntimeError> {
        let steering = self.steering.clone();
        loop {
            // A parent parked on its workers has no model or tool boundary
            // to wake it. Never service the draft notification inside a step.
            let wake = steering.ready.notified();
            match self.service(inbox, std::pin::pin!(wake)).await? {
                Wake::Work(done) => return Ok(Some(done)),
                Wake::Closed => return Ok(None),
                Wake::Step(()) => {
                    if self.work.idle() && !self.owner.ready() {
                        self.claim_steering(inbox).await?;
                    }
                }
            }
        }
    }

    pub(super) async fn service_controls(&mut self, inbox: &mut Inbox) -> Result<(), RuntimeError> {
        // The driver owns the remaining calls. Give stops and their hooks
        // priority before it selects the next group.
        match self.service(inbox, std::future::ready(())).await? {
            Wake::Step(()) => Ok(()),
            Wake::Closed => Err(RuntimeError::Closed),
            Wake::Work(_) => {
                Err(MachineError::InvalidEvent("expected idle tool worker".into()).into())
            }
        }
    }

    pub(super) async fn join_step<T: Send + 'static>(
        &mut self,
        inbox: &mut Inbox,
        job: tokio::task::JoinHandle<T>,
    ) -> Result<T, RuntimeError> {
        let (out, control) = self.join_owned(inbox, job).await?;
        control.map(|()| out)
    }

    // Recover resources returned by the worker before propagating control failure.
    pub(super) async fn join_owned<T: Send + 'static>(
        &mut self,
        inbox: &mut Inbox,
        mut job: tokio::task::JoinHandle<T>,
    ) -> Result<(T, Result<(), RuntimeError>), RuntimeError> {
        match self.service(inbox, &mut job).await {
            Ok(Wake::Step(out)) => Ok((out.map_err(super::join_error)?, Ok(()))),
            other => {
                // A control failure must not detach an owned provider or hook.
                // Cancel reentrant calls before waiting for the worker to leave.
                if let Some(cancel) = &self.cancel {
                    cancel.cancel();
                }
                let err = other.err().unwrap_or(RuntimeError::Closed);
                match job.await {
                    Ok(out) => Ok((out, Err(err))),
                    Err(join) => {
                        self.report.cleanup_errors.push(join.to_string());
                        Err(err)
                    }
                }
            }
        }
    }

    async fn service<T>(
        &mut self,
        inbox: &mut Inbox,
        mut job: impl Future<Output = T> + Unpin,
    ) -> Result<Wake<T>, RuntimeError> {
        let Inbox {
            rx,
            urgent,
            shutdown,
            closing,
        } = inbox;
        loop {
            if self.cancel.is_none() && self.work.idle() && self.stop_hook.is_none() {
                self.finish_task()?;
                if self.interrupt.is_some() {
                    self.finish_interrupt(Ok(InterruptReport {
                        cleanup_errors: self.report.cleanup_errors[self.cleanup_start..].to_vec(),
                    }));
                }
                if closing.is_some() {
                    return Ok(Wake::Closed);
                }
            }
            let hook_running = self.stop_hook.is_some();
            tokio::select! {
                biased;
                changed = shutdown.changed(), if *closing != Some(CloseMode::StopAndJoin) => {
                    let mode = changed.ok().and_then(|_| *shutdown.borrow_and_update());
                    // A drain closes admission, not the stop path. Drop pending
                    // replies now rather than after a potentially long tool run.
                    rx.close();
                    while rx.recv().await.is_some() {}
                    let mode = mode.unwrap_or(CloseMode::StopAndJoin);
                    *closing = Some(mode);
                    if mode == CloseMode::StopAndJoin {
                        urgent.close();
                        // An interrupt already in progress has committed its stop.
                        // A queued one shares the owner's stop and cleanup report.
                        if self.interrupt.is_none() {
                            self.interrupt = urgent.recv().await;
                            if self.cancel.is_some() || self.work.restoring() {
                                self.stop().await?;
                            } else if self.stop_hook.is_none() {
                                // An idle interrupt does not own a previous task's warnings.
                                self.finish_interrupt(Ok(InterruptReport::default()));
                            }
                        }
                    }
                }
                Some(tx) = urgent.recv(), if *closing != Some(CloseMode::StopAndJoin) => {
                    self.interrupt = Some(tx);
                    let stopped = self.stop().await;
                    super::check_commit(&stopped)?;
                    match stopped {
                        Ok(true) => {}
                        Ok(false) => self.finish_interrupt(Ok(InterruptReport::default())),
                        Err(err) => self.finish_interrupt(Err(err)),
                    }
                }
                // A run owns its stop channel across continuations. Check it
                // before dispatch, without occupying the session's urgent slot.
                Some(request) = super::settlement::stop_request(&mut self.task) => {
                    let stopped = self.stop().await;
                    match request {
                        super::settlement::Stop::Requested(tx) => reply(tx, stopped)?,
                        super::settlement::Stop::Pending => {
                            super::check_commit(&stopped)?;
                            if let Some(task) = &mut self.task {
                                task.pending_result(stopped);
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
                Some(result) = self.delegations.jobs.join_next(), if !self.delegations.jobs.is_empty() => {
                    self.finish_delegation(result).await?;
                }
                Some(launch) = self.delegations.rx.recv() => {
                    self.delegate(launch).await?;
                }
                out = &mut job, if !hook_running => return Ok(Wake::Step(out)),
                () = std::future::ready(()), if !hook_running && self.owner.ready() => {
                    return Ok(Wake::Work(super::drive::Next::Ready));
                }
                out = self.work.next(hook_running) => return out.map(Wake::Work),
                Some(cmd) = rx.recv(), if closing.is_none() => {
                    // Shutdown may race the earlier select poll. Dequeue is the
                    // admission cutoff; already-dispatched work keeps its receipt.
                    if matches!(shutdown.has_changed(), Ok(false)) {
                        self.handle(cmd).await?;
                    }
                }
            }
        }
    }

    fn finish_interrupt(&mut self, result: Result<InterruptReport, RuntimeError>) {
        if let Some(tx) = self.interrupt.take() {
            tx.send_replace(Some(result.map(Arc::new)));
        }
    }

    fn delegated_turn(&self, run: uuid::Uuid) -> Option<ion_session::TurnId> {
        // A stop closes control admission before outstanding effects join.
        // A matching run can still be active during that interval.
        if self.membership.run() != Some(run) || self.cancel.as_ref()?.is_cancelled() {
            return None;
        }
        self.owner.lifecycle.current()
    }

    pub(super) async fn idle(&self) -> Result<(), RuntimeError> {
        if self.work.restoring() {
            return Err(RuntimeError::RecoveryInProgress);
        }
        if self.work.compacting() {
            return Err(RuntimeError::Compacting);
        }
        if let Some(turn) = self.unsettled_turn() {
            return Err(MachineError::TurnActive(turn).into());
        }
        if let Some(a) = self.head().await?.active {
            if !self.owner.running() {
                return Err(RuntimeError::PassiveTurn(a.turn));
            }
            return Err(MachineError::TurnActive(a.turn).into());
        }
        Ok(())
    }

    async fn snapshot<T: Send + 'static>(
        &self,
        read: impl FnOnce(&super::store::Owner, crate::SessionStatus) -> T + Send + 'static,
    ) -> Result<T, RuntimeError> {
        let (working, compacting) = (self.owner.running(), self.work.compacting());
        let model = self.profile.model.clone();
        let effort = self.profile.effort;
        // Subscribe at the same store cut so buffered snapshots cannot precede status.
        self.store
            .call(move |s| {
                let mut st = s.status(working, compacting)?;
                st.model = Some(model);
                st.effort = effort;
                st.name = s.name()?;
                Ok(read(s, st))
            })
            .await
    }

    async fn handle(&mut self, cmd: Command) -> Result<(), RuntimeError> {
        let wall_ms = self.profile.clock.now_wall();
        match cmd {
            Command::HandoffExcerpt { tx } => {
                let result = async {
                    self.idle().await?;
                    self.store
                        .call(|s| Ok(super::peer::excerpt(s.context(), s.revision(), false)))
                        .await
                }
                .await;
                reply(tx, result)?;
            }
            Command::BeginConversation { excerpt, tx } => {
                let selection = ion_session::Entry::ModelSelected {
                    model: self.profile.model.clone(),
                    peer_id: self.profile.backend.peer_id().map(str::to_owned),
                };
                let result = self
                    .store
                    .commit(move |s| {
                        let head = s.journal().head()?;
                        if head.rev.0 != 0 {
                            return Err(RuntimeError::InvalidConfig(
                                "conversation already started".into(),
                            ));
                        }
                        let mut entries = Vec::new();
                        if let Some(excerpt) = excerpt {
                            entries.push(ion_session::Entry::Handoff { excerpt });
                        }
                        entries.push(selection);
                        s.commit(ion_session::CommitPlan::new(&head, entries))?;
                        Ok(())
                    })
                    .await;
                reply(tx, result)?;
            }
            Command::Settings { tx } => {
                let out = self
                    .context_tokens()
                    .await
                    .map(|tokens| crate::SessionSettings {
                        quota: self
                            .profile
                            .backend
                            .provider()
                            .and_then(crate::ModelProvider::quota),
                        model: self.profile.model.clone(),
                        model_available: self.profile.backend.available(),
                        peer_id: self.profile.backend.peer_id().map(str::to_owned),
                        compaction_model: self
                            .profile
                            .compaction
                            .summarizer
                            .as_ref()
                            .map(|route| route.model.clone()),
                        compaction_available: self.profile.summarizer_available(),
                        effort: self.profile.effort,
                        cwd: self.profile.cwd.clone(),
                        context_window: self.profile.compaction.context_window,
                        context_tokens: tokens,
                        auto_compact: self.profile.backend.provider().is_some()
                            && self.profile.compaction.enabled,
                    });
                reply(tx, out)?;
            }
            Command::Message {
                mail,
                text,
                closed,
                cancel,
                tx,
            } => {
                let out = if closed.is_cancelled() || cancel.is_cancelled() {
                    Err(crate::ToolError::Cancelled.into())
                } else {
                    self.receive(mail, text).await
                };
                reply(tx, out)?;
            }
            Command::Reconfigure { change, tx } => reply(tx, self.reconfigure(change).await)?,
            Command::SetAutoCompact { enabled, tx } => {
                Arc::make_mut(&mut self.profile).compaction.enabled = enabled;
                reply(tx, Ok(()))?;
            }
            Command::SetEffort { run, effort, tx } => {
                if run.is_some_and(|id| self.delegated_turn(id).is_none()) {
                    return reply(tx, Err(MachineError::NoActiveTurn.into()));
                }
                // Requests already prepared retain their effort. The next
                // request reads the updated profile, even within this turn.
                let ready =
                    if self.owner.running() && !self.work.restoring() && !self.work.compacting() {
                        Ok(())
                    } else {
                        self.idle().await
                    };
                let out = ready.and_then(|()| {
                    self.profile.backend.validate(
                        &self.profile.model,
                        effort,
                        &self.profile.policy,
                    )?;
                    Arc::make_mut(&mut self.profile).effort = effort;
                    Ok(())
                });
                reply(tx, out)?;
            }
            Command::Compact {
                instructions,
                cancel,
                tx,
            } => {
                if cancel.is_cancelled() {
                    return reply(tx, Ok(crate::CompactOutcome::Cancelled));
                }
                match self.idle().await {
                    Ok(()) => {
                        let mode = super::compact::Mode::Manual {
                            cancel,
                            tx: Some(tx),
                        };
                        self.start_compaction(mode, instructions).await?;
                    }
                    Err(err) => reply(tx, Err(err))?,
                }
            }
            Command::LookupSubmission { key, input, tx } => {
                let out = async {
                    let (head, rec) = self.admission_state(Some(key.clone())).await?;
                    let receipt = ion_session::TurnMachine::submission_receipt(
                        rec.as_ref(),
                        Some(&key),
                        &input,
                    )?;
                    Ok(receipt.map(|rec| self.existing(&head, rec)))
                }
                .await;
                reply(tx, out)?;
            }
            Command::Input {
                target,
                guard,
                key,
                input,
                tx,
            } => {
                use super::command::InputTarget;
                // A worker correction follows automatic continuations, but
                // never a later run. Resolve it in the admission command.
                let turn = match target {
                    InputTarget::Fresh => None,
                    InputTarget::Turn(turn) => Some(turn),
                    InputTarget::Run(id) => {
                        let Some(turn) = self.delegated_turn(id) else {
                            return reply(tx, Err(MachineError::NoActiveTurn.into()));
                        };
                        Some(turn)
                    }
                };
                let (ev, next) = match turn {
                    Some(turn) => (
                        Event::Steer {
                            turn,
                            key,
                            input,
                            wall_ms,
                        },
                        None,
                    ),
                    None => {
                        let next = self.prepare_tools();
                        let authority = self.profile.authority_with(&next.tools);
                        (
                            Event::Submit {
                                key,
                                input,
                                authority,
                                wall_ms,
                            },
                            Some(next),
                        )
                    }
                };
                let out = self.admit(ev, next, guard).await;
                reply(tx, out)?;
            }
            Command::Image { model, input, tx } => {
                let out = async {
                    if self.profile.model != model {
                        return Err(RuntimeError::InvalidConfig(
                            "Model changed; review the image again".into(),
                        ));
                    }
                    if self.owner.requests.images_unsupported.as_ref() == Some(&model) {
                        return Err(ion_ai::WireError::UnsupportedImage(
                            "Choose another model".into(),
                        )
                        .into());
                    }
                    let next = self.prepare_tools();
                    let authority = self.profile.authority_with(&next.tools);
                    let event = Event::Submit {
                        key: None,
                        input,
                        authority,
                        wall_ms,
                    };
                    let run = self.admit(event, Some(next), None).await?.into_run()?;
                    // The actor cannot drive the first attempt until this handler returns.
                    self.owner.requests.image_required = Some(run.turn());
                    Ok(run)
                }
                .await;
                reply(tx, out)?;
            }
            Command::Operator { call, tx } => {
                let out = async {
                    self.idle().await?;
                    let next = self.prepare_tools();
                    next.tools.validate(&call.tool, &call.args)?;
                    let authority = self.profile.authority_with(&next.tools);
                    self.admit(
                        Event::Operator {
                            call,
                            authority,
                            wall_ms,
                        },
                        Some(next),
                        None,
                    )
                    .await
                }
                .await;
                reply(tx, out)?;
            }
            Command::Resume { target, cancel, tx } => {
                self.start_recovery(target, cancel, tx).await?
            }
            Command::Wait { turn, task, tx } => {
                let result = self.wait(turn, task).await;
                reply(tx, result)?;
            }
            Command::PassiveAuthority { tx } => {
                reply(tx, self.passive_authority().await)?;
            }
            Command::ReopenState { tx } => {
                reply(tx, self.store.call(|s| s.reopen_state()).await)?;
            }
            Command::Name { tx } => {
                reply(tx, self.store.call(|s| s.name()).await)?;
            }
            Command::SetName { name, tx } => {
                reply(
                    tx,
                    self.store
                        .commit(move |s| s.set_name(name.as_deref()))
                        .await,
                )?;
            }
            Command::Status { tx } => reply(tx, self.snapshot(|_, st| st).await)?,
            Command::Observe { tx } => reply(tx, self.snapshot(|s, st| (s.observe(), st)).await)?,
            Command::MemoryArtifact {
                id,
                offset,
                len,
                tx,
            } => {
                let out = self
                    .store
                    .call(move |s| s.memory_artifact(&id, offset, len))
                    .await;
                reply(tx, out)?;
            }
            Command::Page { after, limit, tx } => {
                let out = self
                    .store
                    .call(move |s| Ok(s.journal().public_page(after, limit)?))
                    .await;
                reply(tx, out)?;
            }
        }
        Ok(())
    }
}
