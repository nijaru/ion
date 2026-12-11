use std::sync::Arc;

use ion_core::{Event, MachineError};
use tokio::sync::mpsc;

use super::{CloseMode, Command, Control, InterruptReport, SessionActor, join_error, reply};
use crate::{RuntimeError, ToolUpdate};

impl SessionActor {
    pub(super) async fn drive(
        &mut self,
        rx: &mut mpsc::Receiver<Command>,
        urgent: &mut mpsc::Receiver<Control>,
    ) -> Result<(), RuntimeError> {
        let mut closing = false;
        let mut stopping = false;
        loop {
            if self.cancel.is_none() && self.recovery.is_none() && self.stop_hook.is_none() {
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
                            if self.cancel.is_some() || self.recovery.is_some() {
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
                    if self.cancel.is_some() || self.recovery.is_some() {
                        self.stop().await?;
                    }
                }
                out = async {
                    match &mut self.recovery {
                        Some(job) => (&mut job.work).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(job) = self.recovery.take() {
                        self.finish_recovery(job, out.map_err(join_error)?).await?;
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
                Some((call, done)) = async {
                    match &mut self.tool_results {
                        Some(results) => results.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.complete_tool(call, done).await?;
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
        if self.recovery.is_some() {
            return Err(RuntimeError::RecoveryInProgress);
        }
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

    fn update_tools(&mut self, tools: Option<ToolUpdate>) {
        let Some(tools) = tools else { return };
        let catalog = match tools {
            ToolUpdate::Replace(catalog, restorer) => {
                Arc::make_mut(&mut self.profile).restorer = restorer;
                catalog
            }
            ToolUpdate::Overlay(tools) => {
                self.activate();
                self.profile.tools.overlay(tools)
            }
        };
        self.catalog.stage(catalog);
        self.activate();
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
                tools,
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
                    self.update_tools(tools);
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
                tools,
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
                    self.update_tools(tools);
                    self.images_unsupported = None;
                    self.hint = Default::default();
                    Ok(())
                }
                .await;
                reply(tx, out)?;
            }
            Command::SetCompactionProvider {
                summarizer,
                tools,
                tx,
            } => {
                let out = if self.recovery.is_some() {
                    Err(RuntimeError::RecoveryInProgress)
                } else if self.compacting {
                    Err(RuntimeError::Compacting)
                } else if self.has_active_worker() {
                    self.idle().await
                } else {
                    Arc::make_mut(&mut self.profile).compaction.summarizer = summarizer;
                    self.update_tools(tools);
                    Ok(())
                };
                reply(tx, out)?;
            }
            Command::ReloadProfile { profile, tx } => {
                let out = async {
                    self.idle().await?;
                    if self.depth != 0 || self.stop_hook.is_some() {
                        return Err(RuntimeError::InvalidConfig(
                            "profile reload requires an idle root session".into(),
                        ));
                    }
                    profile.validate()?;
                    if profile.model != self.profile.model || profile.cwd != self.profile.cwd {
                        return Err(RuntimeError::InvalidConfig(
                            "reload must preserve the session's model and workspace".into(),
                        ));
                    }
                    self.catalog.stage(profile.tools.clone());
                    self.profile = profile;
                    self.activate();
                    self.anchor = None;
                    self.sent = None;
                    self.images_unsupported = None;
                    self.hint = Default::default();
                    Ok(())
                };
                reply(tx, out.await)?;
            }
            Command::SetToolEnabled { tool, enabled, tx } => {
                let out = async {
                    self.idle().await?;
                    if self.depth != 0 || self.stop_hook.is_some() {
                        return Err(RuntimeError::InvalidConfig(
                            "tool changes require an idle root session".into(),
                        ));
                    }
                    self.activate();
                    let mut profile = self.profile.as_ref().clone();
                    profile.tools = if enabled {
                        profile.tools.with_tool(tool)?
                    } else {
                        profile.tools.without_tool(&tool.spec().name)
                    };
                    let next =
                        tokio::task::spawn_blocking(move || profile.refresh_workspace_prompt())
                            .await
                            .map_err(join_error)??;
                    self.catalog.stage(next.tools.clone());
                    self.profile = Arc::new(next);
                    self.activate();
                    Ok(())
                };
                reply(tx, out.await)?;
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
                let ev = Event::Steer {
                    turn,
                    key: key.clone(),
                    input,
                    wall_ms,
                };
                reply(tx, self.admit(ev, key).await)?;
            }
            Command::Resume { proof, cancel, tx } => self.start_recovery(proof, cancel, tx).await?,
            Command::Wait { turn, tx } => {
                reply(tx, self.wait(turn).await)?;
            }
            Command::PassiveAuthority { tx } => {
                reply(tx, self.passive_authority(None).await)?;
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
                    self.store.call(move |s| s.set_name(name.as_deref())).await,
                )?;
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
