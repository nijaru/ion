use super::{SessionActor, compact::Mode, control::Inbox, drive::Next, model};
use crate::{
    Notice, RuntimeError,
    turn::{
        self, Projection,
        driver::{self, Attempt, AttemptConfig, Delivery, Host, Review, Summary, SummaryResult},
    },
};
use ion_ai::WireError;
use ion_session::{AttemptId, LiveTail, MachineError, TurnId, context::RetryBudget};

struct Native<'a> {
    actor: &'a mut SessionActor,
    inbox: &'a mut Inbox,
}

impl SessionActor {
    pub(super) async fn drive(&mut self, inbox: &mut Inbox) -> Result<(), RuntimeError> {
        driver::run(Native { actor: self, inbox }).await
    }
}

impl Host for Native<'_> {
    type Error = RuntimeError;
    async fn wait(&mut self) -> Result<(), RuntimeError> {
        while let Some(next) = self.actor.next_work(self.inbox).await? {
            match next {
                Next::Ready => break,
                Next::Tool(_) => {
                    return Err(MachineError::InvalidEvent("unexpected completion".into()).into());
                }
                Next::Compacted(out) => {
                    self.actor.finish_compaction(*out).await?;
                }
                Next::Restored(job, out) => self.actor.finish_recovery(job, out).await?,
            }
        }
        Ok(())
    }
    async fn agent_attempt(&mut self, turn: TurnId, id: AttemptId) -> Result<bool, RuntimeError> {
        let crate::ExecutionBackend::Agent(backend) = &self.actor.profile.backend else {
            return Ok(false);
        };
        self.actor
            .agent_attempt(self.inbox, backend.clone(), turn, id)
            .await?;
        Ok(true)
    }
    fn attempt_config(&self, turn: TurnId) -> Result<AttemptConfig, RuntimeError> {
        self.actor.require_worker(turn)?;
        let p = &self.actor.profile;
        Ok(AttemptConfig {
            retry: p.retry,
            window: p.compaction.context_window,
            cache: p.cache_retention,
            store: p
                .backend
                .provider()
                .is_some_and(crate::ModelProvider::store_responses),
            compact: p.compaction.enabled,
            hooks: !p.hooks.is_empty(),
        })
    }
    async fn estimate(&mut self) -> Result<turn::Room, RuntimeError> {
        turn::Room::estimate(&self.actor.store.port(), self.actor.profile.clone()).await
    }
    fn parallel_group(&self, tool: &str) -> Option<&'static str> {
        let tool = self.actor.profile.tools.get(tool)?;
        // Intents are committed. A broken opt-in to concurrency must not
        // strand the batch or allow this call to overlap another effect.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tool.parallel_group()))
            .unwrap_or(None)
    }
    async fn service_controls(&mut self) -> Result<(), RuntimeError> {
        self.actor.service_controls(self.inbox).await
    }

    async fn claim_steering(&mut self) -> Result<bool, RuntimeError> {
        self.actor.claim_steering(self.inbox).await
    }

    async fn launch(&mut self, group: turn::Group) -> Result<(), RuntimeError> {
        self.actor.launch(group).await
    }
    async fn complete(&mut self) -> Result<turn::Completion, RuntimeError> {
        let Some(Next::Tool(result)) = self.actor.next_work(self.inbox).await? else {
            return Err(MachineError::InvalidEvent("missing tool completion".into()).into());
        };
        let (call, done) = *result;
        if let Some(err) = self.actor.terminal.borrow().clone() {
            return Err(err);
        }
        let observed = done
            .seal_observation(
                &self.actor.store.port(),
                &mut self.actor.report.cleanup_errors,
            )
            .await?;
        Ok(call.complete(observed))
    }
    fn owner(&mut self) -> &mut turn::owner::Owner {
        &mut self.actor.owner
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
    async fn prune(&mut self, budget: RetryBudget) -> Result<Option<Projection>, RuntimeError> {
        self.actor.context().project(Some(budget)).await
    }
    async fn summarize(&mut self, mode: Summary) -> Result<SummaryResult, RuntimeError> {
        let (mode, instructions) = match mode {
            Summary::BeforeModel(i) => (Mode::BeforeModel, i),
            Summary::Overflow(budget) => (Mode::Overflow(budget), None),
        };
        if !self.actor.start_compaction(mode, instructions).await? {
            return Ok(SummaryResult::Skipped);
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
    async fn send(
        &mut self,
        delivery: Delivery,
    ) -> Result<Result<turn::Model, WireError>, RuntimeError> {
        let p = self.actor.profile.clone();
        let port = self.actor.store.port();
        let cancel = self.actor.token()?;
        let session = self.actor.id.clone();
        let worker =
            tokio::spawn(
                async move { model::attempt(&p, &session, delivery, &port, &cancel).await },
            );
        Ok(self
            .actor
            .join_step(self.inbox, worker)
            .await?
            .map(|(model, timing)| {
                if let Some(note) = timing {
                    self.actor.publish(note);
                }
                model
            }))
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
        update: turn::owner::Update,
    ) -> Result<turn::owner::Disposition, RuntimeError> {
        self.actor.advance(update).await
    }
    fn context_tokens(&self, n: u64) {
        self.actor.publish(Notice::ContextTokens(n));
    }
}
