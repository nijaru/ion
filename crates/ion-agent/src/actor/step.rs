use super::{
    SessionActor,
    compact::Mode,
    control::Inbox,
    drive::{Approved, Next},
    model,
};
use crate::{
    Notice, RuntimeError,
    turn::{
        self, Projection, Room,
        driver::{self, Host, Settings, Summary, SummaryResult},
    },
};
use ion_ai::{Request, WireError};
use ion_session::{AttemptId, CommitPlan, Entry, LiveTail, MachineError, TurnId};

struct Native<'a, 'b> {
    actor: &'a mut SessionActor,
    inbox: &'a mut Inbox<'b>,
    turn: TurnId,
    attempt: AttemptId,
    cancel: tokio_util::sync::CancellationToken,
}

impl SessionActor {
    pub(super) async fn run_step(
        &mut self,
        inbox: &mut Inbox<'_>,
        turn: TurnId,
        attempt: AttemptId,
        instructions: Option<String>,
    ) -> Result<(), RuntimeError> {
        let cancel = self.token()?;
        let mut host = Native {
            actor: self,
            inbox,
            turn,
            attempt,
            cancel,
        };
        driver::run(&mut host, instructions).await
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
    fn identity(&self) -> (TurnId, AttemptId) {
        (self.turn, self.attempt)
    }
    fn settings(&self) -> Settings<'_> {
        let p = &self.actor.profile;
        Settings {
            context: &p.context,
            cache: p.cache_retention,
            store: p.provider.store_responses(),
            compact: p.compaction.enabled,
            hooks: !p.hooks.is_empty(),
            max_steps: p.max_steps,
        }
    }
    fn requests(&mut self) -> &mut turn::Requests {
        &mut self.actor.requests
    }
    fn now(&self) -> ion_session::WallMs {
        self.actor.profile.clock.now_wall()
    }
    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
    async fn activate(&mut self) -> Result<(), RuntimeError> {
        self.actor
            .activate_for_request(self.turn, self.attempt)
            .await
    }
    async fn project(&mut self) -> Result<Projection, RuntimeError> {
        self.actor
            .context()
            .project(None)
            .await?
            .ok_or_else(|| MachineError::InvalidEvent("missing model projection".into()).into())
    }
    async fn prune(&mut self) -> Result<Option<Projection>, RuntimeError> {
        self.actor.context().project(Some(self.attempt)).await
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
    async fn steer(&mut self) -> Result<bool, RuntimeError> {
        self.actor.absorb_steering(self.turn, self.attempt).await
    }
    async fn check(&mut self, req: Request) -> Result<Result<Request, WireError>, RuntimeError> {
        let p = self.actor.profile.clone();
        let token = self.cancel.clone();
        let job =
            tokio::spawn(async move { model::check_request(&p, &req, &token).await.map(|()| req) });
        self.actor.join_step(self.inbox, job).await
    }
    async fn commit_context(&mut self, change: ion_ai::ContextChange) -> Result<(), RuntimeError> {
        let (turn, attempt) = (self.turn, self.attempt);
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
    async fn send(&mut self, req: Request) -> Result<Result<turn::Model, WireError>, RuntimeError> {
        let p = self.actor.profile.clone();
        let port = self.actor.store.port();
        let cancel = self.cancel.clone();
        let turn = self.turn;
        let worker =
            tokio::spawn(async move { model::attempt(&p, req, &port, turn, &cancel).await });
        self.actor.join_step(self.inbox, worker).await
    }
    async fn clear_live(&mut self) -> Result<(), RuntimeError> {
        self.actor
            .store
            .port()
            .live(self.turn, LiveTail::default())
            .await?;
        Ok(())
    }
    async fn advance(
        &mut self,
        event: ion_session::Event,
        approved: Option<Room>,
    ) -> Result<(), RuntimeError> {
        self.actor.advance(event, approved.map(Approved)).await
    }
    fn projected(&self, ctx: &Projection) {
        if let Some(n) = ctx
            .tokens
            .filter(|_| self.actor.profile.compaction.context_window.is_some())
        {
            self.actor.publish(Notice::ContextTokens(n));
        }
    }
}
