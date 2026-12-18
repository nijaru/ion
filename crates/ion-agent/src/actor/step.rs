use super::{SessionActor, compact::Mode, control::Inbox, drive::Next, model};
use crate::{
    Notice, RuntimeError,
    turn::{
        self, Projection, Room, SentRequest,
        driver::{self, Attempt, Host, Ready, Review, Summary, SummaryResult},
    },
};
use ion_ai::{Request, WireError};
use ion_session::{AttemptId, CommitPlan, Entry, LiveTail, MachineError, TurnId};

struct Native<'a, 'b> {
    actor: &'a mut SessionActor,
    inbox: &'a mut Inbox<'b>,
}

impl SessionActor {
    pub(super) async fn drive(
        &mut self,
        rx: &mut tokio::sync::mpsc::Receiver<super::Command>,
        urgent: &mut tokio::sync::mpsc::Receiver<super::Control>,
    ) -> Result<(), RuntimeError> {
        driver::run(Native {
            actor: self,
            inbox: &mut Inbox::new(rx, urgent),
        })
        .await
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
}

impl Host for Native<'_, '_> {
    type Error = RuntimeError;
    async fn next(&mut self) -> Result<Option<Ready>, RuntimeError> {
        while let Some(next) = self.actor.next_work(self.inbox).await? {
            match next {
                Next::Batch(batch) => return Ok(Some(Ready::Batch(batch))),
                Next::Tool(_) => {
                    return Err(MachineError::InvalidEvent("unexpected completion".into()).into());
                }
                Next::Compacted(out) => {
                    self.actor.finish_compaction(*out).await?;
                }
                Next::Restored(job, out) => self.actor.finish_recovery(job, out).await?,
                Next::Request(turn, id, instructions) => {
                    self.actor.require_worker(turn)?;
                    let p = &self.actor.profile;
                    return Ok(Some(Ready::Request(
                        Attempt {
                            turn,
                            id,
                            context: p.context.clone(),
                            window: p.compaction.context_window,
                            cache: p.cache_retention,
                            store: p.provider.store_responses(),
                            compact: p.compaction.enabled,
                            hooks: !p.hooks.is_empty(),
                            max_steps: p.max_steps,
                        },
                        instructions,
                    )));
                }
            }
        }
        Ok(None)
    }
    async fn between_groups(&mut self) -> Result<(), RuntimeError> {
        self.actor.between_groups(self.inbox).await
    }

    async fn launch(&mut self, group: turn::Group) -> Result<(), RuntimeError> {
        self.actor.launch(group).await
    }
    async fn complete(&mut self) -> Result<(turn::Call, turn::Observation), RuntimeError> {
        let Some(Next::Tool(result)) = self.actor.next_work(self.inbox).await? else {
            return Err(MachineError::InvalidEvent("missing tool completion".into()).into());
        };
        let (call, done) = (*result)?;
        if let Some(err) = self.actor.terminal.borrow().clone() {
            return Err(err);
        }
        let observed = done
            .seal_observation(
                &self.actor.store.port(),
                &mut self.actor.report.cleanup_errors,
            )
            .await?;
        Ok((call, observed))
    }
    fn requests(&mut self) -> &mut turn::Requests {
        &mut self.actor.owner.requests
    }
    fn now(&self) -> ion_session::WallMs {
        self.actor.profile.clock.now_wall()
    }
    fn cancelled(&self) -> bool {
        self.actor
            .cancel
            .as_ref()
            .is_none_or(|token| token.is_cancelled())
    }
    async fn activate(&mut self, attempt: &Attempt) -> Result<(), RuntimeError> {
        self.actor
            .activate_for_request(attempt.turn, attempt.id)
            .await
    }
    async fn project(&mut self) -> Result<Projection, RuntimeError> {
        self.actor
            .context()
            .project(None)
            .await?
            .ok_or_else(|| MachineError::InvalidEvent("missing model projection".into()).into())
    }
    async fn prune(&mut self, id: AttemptId) -> Result<Option<Projection>, RuntimeError> {
        self.actor.context().project(Some(id)).await
    }
    async fn summarize(&mut self, mode: Summary) -> Result<SummaryResult, RuntimeError> {
        let (mode, instructions) = match mode {
            Summary::BeforeModel(i) => (Mode::BeforeModel, i),
            Summary::Overflow(id) => (Mode::Overflow(id), None),
        };
        if !self.actor.start_compaction(mode, instructions).await? {
            return Ok(SummaryResult::Unavailable);
        }
        let Some(Next::Compacted(out)) = self.actor.next_work(self.inbox).await? else {
            return Err(MachineError::InvalidEvent("missing summary".into()).into());
        };
        Ok(if self.actor.finish_compaction(*out).await? {
            SummaryResult::Saved
        } else {
            SummaryResult::Unchanged
        })
    }
    async fn steer(&mut self, attempt: &Attempt) -> Result<bool, RuntimeError> {
        self.actor.absorb_steering(attempt.turn, attempt.id).await
    }
    async fn check(&mut self, req: Review) -> Result<Result<Review, WireError>, RuntimeError> {
        let p = self.actor.profile.clone();
        let token = self.actor.token()?;
        let job = tokio::spawn(async move {
            model::check_request(&p, req.request(), &token)
                .await
                .map(|()| req)
        });
        self.actor.join_step(self.inbox, job).await
    }
    async fn commit_context(
        &mut self,
        attempt: &Attempt,
        change: ion_ai::ContextChange,
    ) -> Result<(), RuntimeError> {
        let (turn, attempt) = (attempt.turn, attempt.id);
        self.actor
            .store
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
            .await
    }
    async fn send(
        &mut self,
        req: Request,
        sent: SentRequest,
    ) -> Result<Result<turn::Model, WireError>, RuntimeError> {
        let p = self.actor.profile.clone();
        let port = self.actor.store.port();
        let cancel = self.actor.token()?;
        let worker =
            tokio::spawn(async move { model::attempt(&p, req, sent, &port, &cancel).await });
        self.actor.join_step(self.inbox, worker).await
    }
    async fn clear_live(&mut self, turn: TurnId) -> Result<(), RuntimeError> {
        self.actor
            .store
            .port()
            .live(turn, LiveTail::default())
            .await?;
        Ok(())
    }
    async fn advance(
        &mut self,
        event: ion_session::Event,
        approved: Option<Room>,
    ) -> Result<(), RuntimeError> {
        self.actor.advance(event, approved).await
    }
    fn context_tokens(&self, n: u64) {
        self.actor.publish(Notice::ContextTokens(n));
    }
}
