use super::{
    SessionActor,
    compact::{Mode, context::Projection},
    control::Inbox,
    drive::{Approved, Next},
    images, model,
};
use crate::{Notice, RuntimeError};
use ion_ai::{Request, WireError, WireFormat};
use ion_session::{AttemptId, CommitPlan, Entry, LiveTail, MachineError, TurnId};

struct Dispatch {
    turn: TurnId,
    attempt: AttemptId,
    req: Request,
    change: Option<ion_ai::ContextChange>,
    sent_images: bool,
    room: super::batch::Room,
    hint: Option<super::hints::Receipt>,
}

impl SessionActor {
    // One committed attempt owns its preparation, authorization and provider retries.
    // Only the final result advances the journal machine and releases tool execution.
    pub(super) async fn run_step(
        &mut self,
        inbox: &mut Inbox<'_>,
        turn: TurnId,
        attempt: AttemptId,
        instructions: Option<String>,
    ) -> Result<(), RuntimeError> {
        let (out, approved) = self.infer(inbox, turn, attempt, instructions).await?;
        let event = model::model_event(&self.profile, turn, attempt, out);
        self.advance(event, approved).await
    }

    async fn infer(
        &mut self,
        inbox: &mut Inbox<'_>,
        turn: TurnId,
        attempt: AttemptId,
        instructions: Option<String>,
    ) -> Result<(Result<model::Model, WireError>, Option<Approved>), RuntimeError> {
        let cancel = self.token()?;
        let cancelled = || {
            (
                Err(WireError::Transport("model work cancelled".into())),
                None,
            )
        };
        if cancel.is_cancelled() {
            return Ok(cancelled());
        }
        if attempt.0 > self.profile.max_steps {
            let err = WireError::InvalidRequest("turn step limit reached".into());
            return Ok((Err(err), None));
        }
        self.activate_for_request(turn, attempt).await?;
        let mut projection = self
            .prepare_context(inbox, turn, attempt, instructions)
            .await?;

        let mut frozen = false;
        let mut overflow_retried = false;
        loop {
            if cancel.is_cancelled() {
                return Ok(cancelled());
            }
            let ctx = match projection.take() {
                Some(ctx) => ctx,
                None => self.project().await?,
            };
            overflow_retried |= ctx.pruned;
            let mut job = self.prepare_request(turn, attempt, ctx);
            if !self.profile.hooks.is_empty() {
                let p = self.profile.clone();
                let token = cancel.clone();
                let check = tokio::spawn(async move {
                    let result = model::check_request(&p, &job.req, &token).await;
                    (job, result)
                });
                let (checked, result) = self.join_step(inbox, check).await?;
                if let Err(err) = result {
                    return Ok((Err(err), None));
                }
                // A hook may re-enter the session and steer. Its approval does not
                // cover the revised request. A retry, however, keeps the original input.
                if !frozen && self.absorb_steering(turn, attempt).await? {
                    self.sent = None;
                    continue;
                }
                job = checked;
            }
            frozen = true;
            let (sent_images, room, out) = self.dispatch_model(inbox, job).await?;
            if !cancel.is_cancelled() {
                match &out {
                    Err(WireError::UnsupportedImage(_)) if sent_images => {
                        self.images_unsupported = Some(self.profile.model.clone());
                        self.store.port().live(turn, LiveTail::default()).await?;
                        continue;
                    }
                    Err(WireError::ContextOverflow(_))
                        if self.profile.compaction.enabled && !overflow_retried =>
                    {
                        overflow_retried = true;
                        self.store.port().live(turn, LiveTail::default()).await?;
                        let saved = self.start_compaction(Mode::Overflow(attempt), None).await?
                            && self.join_summary(inbox).await?;
                        if !cancel.is_cancelled() {
                            if saved {
                                continue;
                            }
                            projection = self.context().project(Some(attempt)).await?;
                            if projection.is_some() {
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
            }
            let approved = (out.is_ok() && !cancel.is_cancelled()).then_some(Approved(room));
            return Ok((out, approved));
        }
    }

    async fn prepare_context(
        &mut self,
        inbox: &mut Inbox<'_>,
        turn: TurnId,
        attempt: AttemptId,
        instructions: Option<String>,
    ) -> Result<Option<Projection>, RuntimeError> {
        if instructions.is_none() {
            let ctx = self.project().await?;
            if !ctx.compact {
                return Ok(Some(ctx));
            }
            if !self.start_compaction(Mode::BeforeModel, None).await? {
                if ctx.split
                    && let Some(pruned) = self.context().project(Some(attempt)).await?
                {
                    return Ok(Some(pruned));
                }
                return Ok(Some(ctx));
            }
        } else if !self
            .start_compaction(Mode::BeforeModel, instructions)
            .await?
        {
            return Ok(None);
        }
        self.join_summary(inbox).await?;
        self.absorb_steering(turn, attempt).await?;
        Ok(None)
    }

    async fn join_summary(&mut self, inbox: &mut Inbox<'_>) -> Result<bool, RuntimeError> {
        let Some(Next::Compacted(out)) = self.next_work(inbox).await? else {
            return Err(MachineError::InvalidEvent("missing summary".into()).into());
        };
        self.finish_compaction(*out).await
    }

    async fn project(&self) -> Result<Projection, RuntimeError> {
        self.context()
            .project(None)
            .await?
            .ok_or_else(|| MachineError::InvalidEvent("missing model projection".into()).into())
    }

    fn prepare_request(
        &mut self,
        turn: TurnId,
        attempt: AttemptId,
        projection: Projection,
    ) -> Dispatch {
        let Projection {
            mut req,
            source,
            change,
            estimated_bytes,
            tokens,
            hint,
            ..
        } = projection;
        let p = self.profile.clone();
        let window = p.compaction.context_window;
        if let Some(n) = tokens.filter(|_| window.is_some()) {
            self.publish(Notice::ContextTokens(n));
        }
        let room = super::batch::Room::new(
            p.context
                .max_input_bytes
                .saturating_sub(p.context.reply_reserve_bytes)
                .saturating_sub(estimated_bytes),
        );
        let scope = source
            .scope
            .filter(|_| source.api == Some(WireFormat::Responses) && p.provider.store_responses());
        req.cache_retention = p.cache_retention;
        req.store_responses = scope.is_some();
        let sent_images = if self.images_unsupported.as_ref() == Some(&p.model) {
            images::omit(&mut req);
            false
        } else {
            images::present(&req)
        };
        // Include any ephemeral hint in the sent prefix. Codex always sends full input.
        let previous = self.anchor.take();
        self.sent = scope.map(|scope| ion_ai::ResponsePrefix::begin(&mut req, scope, previous));
        Dispatch {
            turn,
            attempt,
            req,
            change,
            sent_images,
            room,
            hint,
        }
    }

    async fn absorb_steering(
        &self,
        turn: TurnId,
        attempt: AttemptId,
    ) -> Result<bool, RuntimeError> {
        self.store
            .call(move |s| {
                let head = s.journal().head()?;
                if !head
                    .active
                    .as_ref()
                    .is_some_and(|a| a.steer_pending && !a.stopping)
                {
                    return Ok(false);
                }
                s.commit(CommitPlan {
                    expected_rev: head.rev,
                    entries: vec![Entry::SteeringApplied { turn, attempt }],
                })?;
                Ok(true)
            })
            .await
    }

    async fn dispatch_model(
        &mut self,
        inbox: &mut Inbox<'_>,
        job: Dispatch,
    ) -> Result<(bool, super::batch::Room, Result<model::Model, WireError>), RuntimeError> {
        let Dispatch {
            turn,
            attempt,
            req,
            change,
            sent_images,
            room,
            hint,
        } = job;
        let cancel = self.token()?;
        // A stop may win the actor's select after the hook returned. The stream
        // polls cancellation before touching the provider, including on retry.
        if !cancel.is_cancelled()
            && let Some(change) = change
        {
            self.store
                .call(move |s| {
                    s.commit(CommitPlan {
                        expected_rev: s.journal().head()?.rev,
                        entries: vec![Entry::ModelContext {
                            turn,
                            attempt,
                            change: Some(Box::new(change)),
                        }],
                    })?;
                    Ok(())
                })
                .await?;
        }
        let p = self.profile.clone();
        let port = self.store.port();
        let worker = tokio::spawn(async move {
            let result = model::attempt(&p, req, &port, turn, &cancel).await;
            if result.is_ok()
                && !cancel.is_cancelled()
                && let Some(hint) = hint
            {
                hint.sent();
            }
            result
        });
        Ok((sent_images, room, self.join_step(inbox, worker).await?))
    }
}
