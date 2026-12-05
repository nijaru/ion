use ion_core::Event;
use tokio::sync::mpsc;

use super::{CloseMode, Command, Control, InterruptReport, SessionActor, join_error, reply};
use crate::{RuntimeError, SessionStatus};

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

    async fn handle(&mut self, cmd: Command) -> Result<(), RuntimeError> {
        let wall_ms = self.profile.clock.now_wall();
        match cmd {
            Command::Submit { key, input, tx } => {
                if self.manual_turn.is_none() && self.head().await?.active.is_none() {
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
                    self.head()
                        .await
                        .map(|head| head.active.and_then(|a| a.authority().cloned()))
                };
                reply(tx, out)?;
            }
            Command::Status { tx } => {
                let out = self.head().await.map(|head| SessionStatus {
                    rev: head.rev,
                    active_turn: head.active.as_ref().map(|a| a.turn),
                    passive: head.active.is_some() && !self.has_active_worker(),
                    compacting: self.manual_turn.is_some(),
                    generation: head.active.as_ref().map(|a| a.generation),
                });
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
