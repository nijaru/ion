use std::sync::Arc;

use ion_core::{Event, MachineError};
use tokio::sync::mpsc;

use super::{CloseMode, Command, Control, InterruptReport, SessionActor, join_error, reply};
use crate::RuntimeError;

impl SessionActor {
    pub(super) async fn drive(
        &mut self,
        rx: &mut mpsc::Receiver<Command>,
        urgent: &mut mpsc::Receiver<Control>,
    ) -> Result<(), RuntimeError> {
        let mut closing = false;
        let mut stopping = false;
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
                cmd = urgent.recv(), if !stopping => {
                    match cmd {
                        Some(Control::Close(CloseMode::Drain)) => closing = true,
                        Some(Control::Close(CloseMode::StopAndJoin)) | None => {
                            closing = true;
                            stopping = true;
                            rx.close();
                            if self.cancel.is_some() {
                                self.stop().await?;
                            }
                        }
                        Some(Control::Interrupt(tx)) => match self.stop().await {
                            Ok(true) => self.interrupts.push(tx),
                            Ok(false) => { let _ = tx.send(Ok(InterruptReport::default())); }
                            Err(err) => reply(tx, Err(err))?,
                        },
                    }
                }
                () = self.root.cancelled(), if !stopping => {
                    closing = true;
                    stopping = true;
                    rx.close();
                    if self.cancel.is_some() {
                        self.stop().await?;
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
                Some(cmd) = rx.recv(), if !closing => self.handle(cmd).await?,
            }
        }
    }

    async fn idle(&self) -> Result<(), RuntimeError> {
        if self.compacting {
            return Err(RuntimeError::Compacting);
        }
        if let Some(a) = self.head().await?.active {
            if !self.has_active_worker() {
                return Err(RuntimeError::PassiveTurn(a.turn));
            }
            return Err(MachineError::TurnActive(a.turn).into());
        }
        Ok(())
    }

    async fn handle(&mut self, cmd: Command) -> Result<(), RuntimeError> {
        let wall_ms = self.profile.clock.now_wall();
        match cmd {
            Command::Settings { tx } => {
                let out = self
                    .context_tokens()
                    .await
                    .map(|tokens| crate::SessionSettings {
                        model: self.profile.model.clone(),
                        model_available: self.profile.provider.available(),
                        compaction_model: self
                            .profile
                            .compaction
                            .summarizer
                            .as_ref()
                            .map(|(_, m)| m.clone()),
                        compaction_available: self
                            .profile
                            .compaction
                            .summarizer
                            .as_ref()
                            .is_none_or(|(p, _)| p.available()),
                        effort: self.profile.effort,
                        cwd: self.profile.cwd.clone(),
                        context_window: self.profile.compaction.context_window,
                        context_tokens: tokens,
                        auto_compact: self.profile.compaction.enabled,
                    });
                reply(tx, out)?;
            }
            Command::SetModel {
                provider,
                model,
                context_window,
                effort,
                tx,
            } => {
                let out = async {
                    self.idle().await?;
                    if model.provider.0.is_empty() || model.model.0.is_empty() {
                        return Err(RuntimeError::InvalidConfig("invalid model route".into()));
                    }
                    if context_window == Some(0) {
                        return Err(RuntimeError::InvalidConfig(
                            "context window must be positive".into(),
                        ));
                    }
                    let entry = ion_core::Entry::ModelSelected {
                        model: model.clone(),
                    };
                    self.store
                        .call(move |s| {
                            let expected_rev = s.journal().head()?.rev;
                            s.commit(ion_core::CommitPlan {
                                expected_rev,
                                entries: vec![entry],
                            })?;
                            Ok(())
                        })
                        .await?;
                    let p = Arc::make_mut(&mut self.profile);
                    p.provider = provider;
                    p.model = model;
                    p.compaction.context_window = context_window;
                    p.effort = effort;
                    self.images_unsupported = None;
                    self.hint = Default::default();
                    Ok(())
                }
                .await;
                reply(tx, out)?;
            }
            Command::ReloadProvider {
                expected,
                provider,
                tx,
            } => {
                let out = async {
                    if self.profile.model != expected {
                        return Err(RuntimeError::InvalidConfig(
                            "model changed before provider reload".into(),
                        ));
                    }
                    match self.idle().await {
                        Ok(()) | Err(RuntimeError::PassiveTurn(_)) => {}
                        Err(err) => return Err(err),
                    }
                    Arc::make_mut(&mut self.profile).provider = provider;
                    self.images_unsupported = None;
                    self.hint = Default::default();
                    Ok(())
                }
                .await;
                reply(tx, out)?;
            }
            Command::SetCompactionProvider { summarizer, tx } => {
                let out = if self.compacting {
                    Err(RuntimeError::Compacting)
                } else if self.has_active_worker() {
                    self.idle().await
                } else {
                    Arc::make_mut(&mut self.profile).compaction.summarizer = summarizer;
                    Ok(())
                };
                reply(tx, out)?;
            }
            Command::SetAutoCompact { enabled, tx } => {
                Arc::make_mut(&mut self.profile).compaction.enabled = enabled;
                reply(tx, Ok(()))?;
            }
            Command::SetEffort { effort, tx } => {
                let out = self.idle().await.map(|()| {
                    Arc::make_mut(&mut self.profile).effort = effort;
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
                let out = match self.idle().await {
                    Ok(()) => self.compact(instructions, cancel).await,
                    Err(err) => Err(err),
                };
                match out {
                    Ok(true) => self.manual_compact = Some(tx),
                    Ok(false) => reply(tx, Ok(crate::CompactOutcome::NothingToCompact))?,
                    Err(err) => reply(tx, Err(err))?,
                }
            }
            Command::Submit { key, input, tx } => {
                if !self.profile.provider.available() {
                    return reply(
                        tx,
                        Err(ion_wire::WireError::Auth("No model available".into()).into()),
                    );
                }
                if !self.compacting && self.head().await?.active.is_none() {
                    self.activate();
                }
                let ev = Event::Submit {
                    key: key.clone(),
                    input,
                    authority: self.profile.authority(),
                    wall_ms,
                };
                reply(tx, self.admit(ev, key).await)?;
            }
            Command::Operator { call, tx } => {
                let out = async {
                    self.idle().await?;
                    self.activate();
                    self.profile.tools.validate(&call.tool, &call.args)?;
                    self.admit(
                        Event::Operator {
                            call,
                            authority: self.profile.authority(),
                            wall_ms,
                        },
                        None,
                    )
                    .await
                }
                .await;
                reply(tx, out)?;
            }
            Command::Steer {
                turn,
                key,
                input,
                tx,
            } => {
                if !self.has_active_worker()
                    && self.head().await?.active.is_some_and(|a| a.turn == turn)
                {
                    return reply(tx, Err(RuntimeError::PassiveTurn(turn)));
                }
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
                reply(tx, self.wait(turn).await)?;
            }
            Command::PassiveAuthority { tx } => {
                let out = if self.has_active_worker() {
                    Ok(None)
                } else {
                    self.head().await.map(|head| {
                        head.active
                            .filter(|a| !a.is_operator())
                            .and_then(|a| a.authority().cloned())
                    })
                };
                reply(tx, out)?;
            }
            Command::Status { tx } => {
                let (working, compacting) = (self.has_active_worker(), self.compacting);
                let out = self
                    .store
                    .call(move |s| s.status(working, compacting))
                    .await;
                reply(tx, out)?;
            }
            Command::Observe { tx } => {
                let (working, compacting) = (self.has_active_worker(), self.compacting);
                // Subscribe at the same store cut so buffered snapshots cannot precede status.
                let out = self
                    .store
                    .call(move |s| {
                        let status = s.status(working, compacting)?;
                        Ok((s.observe(), status))
                    })
                    .await;
                reply(tx, out)?;
            }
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
                    .call(move |s| Ok(s.journal().records_from(after, limit)?))
                    .await;
                reply(tx, out)?;
            }
        }
        Ok(())
    }
}
