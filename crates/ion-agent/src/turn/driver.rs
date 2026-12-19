//! Drive committed work until the host closes. Hosts own waits, not retry or delivery order.
use super::{
    Batch, Call, Group, Model, Observation, Projection, RetryPolicy, Room, SentRequest,
    batch::Dispatch,
    owner::{Owner, Pending, Update},
};
use ion_ai::{CacheRetention, ContextChange, Request, Response, WireError};
use ion_session::{AttemptId, CommitPlan, ContextConfig, Entry, JournalHead, TurnId, WallMs};

pub enum Summary {
    BeforeModel(Option<String>),
    Overflow(AttemptId),
}

pub enum SummaryResult {
    Unavailable,
    Unchanged,
    Saved,
}

/// Fixed for the lifetime of a committed attempt, including retries.
pub struct Attempt {
    pub turn: TurnId,
    pub id: AttemptId,
    pub config: AttemptConfig,
}

pub struct AttemptConfig {
    pub context: ContextConfig,
    pub retry: RetryPolicy,
    pub window: Option<u64>,
    pub cache: CacheRetention,
    pub store: bool,
    pub compact: bool,
    pub hooks: bool,
    pub max_steps: u64,
}

/// Only successful transport releases the matching preflight snapshot.
pub struct Delivery {
    req: Request,
    sent: SentRequest,
    retry: RetryPolicy,
}

impl Delivery {
    pub fn turn(&self) -> TurnId {
        self.sent.turn()
    }

    pub async fn execute<S, W>(
        self,
        send: impl FnMut(Request) -> S,
        wait: impl FnMut(ion_session::transcript::RetryProgress, std::time::Duration) -> W,
        cancelled: impl Fn() -> bool,
    ) -> Result<(SentRequest, Response), WireError>
    where
        S: Future<Output = Result<Response, WireError>>,
        W: Future<Output = Result<(), WireError>>,
    {
        let response = self.retry.request(self.req, send, wait, cancelled).await?;
        Ok((self.sent, response))
    }
}

/// Hooks may inspect a prepared request, not replace what was budgeted and
/// recorded. Ownership lets a host move the review to a worker without copying.
pub struct Review(Request);

impl Review {
    pub fn request(&self) -> &Request {
        &self.0
    }
}

/// A conversation has a single driver. Waits must service host controls and join
/// owned work before returning. Host errors abort the driver; wire errors are
/// model outcomes. Local executors need not make their futures Send.
#[allow(async_fn_in_trait)]
pub trait Host {
    type Error;
    fn owner(&mut self) -> &mut Owner;
    /// Service controls until the owner is ready or the host closes.
    async fn wait(&mut self) -> Result<(), Self::Error>;
    fn attempt_config(&self, turn: TurnId) -> Result<AttemptConfig, Self::Error>;
    async fn estimate(&mut self) -> Result<Room, Self::Error>;
    fn parallel_group(&self, _tool: &str) -> Option<&'static str> {
        None
    }
    /// Give pending controls priority over the next group, as in wait().
    async fn service_controls(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn launch(&mut self, group: Group) -> Result<(), Self::Error>;
    /// Return one completion per launched call. Join the group before the last.
    async fn complete(&mut self) -> Result<(Call, Observation), Self::Error>;
    fn context_tokens(&self, _tokens: u64) {}
    fn cancelled(&self) -> bool;
    fn now(&self) -> WallMs;
    async fn activate(&mut self, _attempt: &Attempt) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn project(&mut self) -> Result<Projection, Self::Error>;
    async fn prune(&mut self, _id: AttemptId) -> Result<Option<Projection>, Self::Error> {
        Ok(None)
    }
    async fn summarize(&mut self, _mode: Summary) -> Result<SummaryResult, Self::Error> {
        Ok(SummaryResult::Unavailable)
    }
    /// Plan against the current writer snapshot. Return true only after the
    /// resulting commit is acknowledged; propagate uncertain outcomes.
    async fn commit_if(
        &mut self,
        plan: impl FnOnce(&JournalHead) -> Option<CommitPlan> + Send + 'static,
    ) -> Result<bool, Self::Error>;
    async fn check(&mut self, req: Review) -> Result<Result<Review, WireError>, Self::Error>;
    async fn commit_context(
        &mut self,
        attempt: &Attempt,
        change: ContextChange,
    ) -> Result<(), Self::Error>;
    /// Deliver the request and use its matching snapshot to preflight the reply.
    async fn send(&mut self, delivery: Delivery) -> Result<Result<Model, WireError>, Self::Error>;
    async fn clear_live(&mut self, turn: TurnId) -> Result<(), Self::Error>;
    async fn advance(&mut self, update: Update) -> Result<(), Self::Error>;
}

/// A completed observation is committed before polling for another group or
/// model step. Only a successful preflight can carry a fresh tool allowance.
///
/// Consumes one activation. Keep the driver and its host together,
/// not in a caller's wait handle. Dropping this future discards that activation;
/// it does not prove external work has stopped. Fence or join such work before
/// recovering from the journal with a new host.
pub async fn run<H: Host>(mut host: H) -> Result<(), H::Error> {
    loop {
        host.wait().await?;
        let Some(next) = host.owner().take() else {
            break;
        };
        match next {
            Pending::Request(turn, id, instructions) => {
                let attempt = Attempt {
                    turn,
                    id,
                    config: host.attempt_config(turn)?,
                };
                let (out, room) = infer(&mut host, &attempt, instructions).await?;
                host.advance(Update::model(&attempt, host.now(), out, room))
                    .await?;
            }
            Pending::Batch(batch) => dispatch(&mut host, batch).await?,
            Pending::Recorded(calls) => {
                let room = host.estimate().await?;
                // Recovery reads the committed context. A stop may have arrived
                // during that read, before the first group was selected.
                host.service_controls().await?;
                dispatch(&mut host, Batch::recorded(calls, room)).await?;
            }
        }
    }
    Ok(())
}

async fn dispatch<H: Host>(host: &mut H, mut batch: Batch) -> Result<(), H::Error> {
    batch.group_by(|tool| host.parallel_group(tool));
    while let Some(next) = batch.next_group(host.cancelled()) {
        match next {
            Dispatch::Skip(call) => {
                let result = call.not_started(None);
                let event = batch.room.observe(call, result, host.now());
                host.advance(event.into()).await?;
            }
            Dispatch::Run(group) => {
                let count = group.calls.len();
                host.launch(group).await?;
                for _ in 0..count {
                    let (call, result) = host.complete().await?;
                    let event = batch.room.observe(call, result, host.now());
                    host.advance(event.into()).await?;
                }
            }
        }
        if batch.has_calls() {
            host.service_controls().await?;
        }
    }
    Ok(())
}

async fn apply_steering<H: Host>(host: &mut H, attempt: &Attempt) -> Result<bool, H::Error> {
    let (turn, attempt) = (attempt.turn, attempt.id);
    host.commit_if(move |head| {
        let active = head.active.as_ref()?;
        (active.steer_pending && !active.stopping).then(|| CommitPlan {
            expected_rev: head.rev,
            entries: vec![Entry::SteeringApplied { turn, attempt }],
        })
    })
    .await
}

async fn prepare<H: Host>(
    host: &mut H,
    attempt: &Attempt,
    instructions: Option<String>,
) -> Result<Option<Projection>, H::Error> {
    let original = if instructions.is_none() {
        let ctx = host.project().await?;
        if !ctx.compact {
            return Ok(Some(ctx));
        }
        Some(ctx)
    } else {
        None
    };
    match host.summarize(Summary::BeforeModel(instructions)).await? {
        SummaryResult::Unavailable => {
            if original.as_ref().is_some_and(|ctx| ctx.split)
                && let Some(pruned) = host.prune(attempt.id).await?
            {
                return Ok(Some(pruned));
            }
            Ok(original)
        }
        _ => {
            apply_steering(host, attempt).await?;
            Ok(None)
        }
    }
}

async fn infer<H: Host>(
    host: &mut H,
    attempt: &Attempt,
    instructions: Option<String>,
) -> Result<(Result<Model, WireError>, Option<Room>), H::Error> {
    let cancelled = || {
        (
            Err(WireError::Transport("model work cancelled".into())),
            None,
        )
    };
    if host.cancelled() {
        return Ok(cancelled());
    }
    let config = &attempt.config;
    if attempt.id.0 > config.max_steps {
        return Ok((
            Err(WireError::InvalidRequest("turn step limit reached".into())),
            None,
        ));
    }
    host.activate(attempt).await?;
    let mut projection = prepare(host, attempt, instructions).await?;
    let mut frozen = false;
    let mut overflow_retried = false;
    loop {
        if host.cancelled() {
            return Ok(cancelled());
        }
        let ctx = match projection.take() {
            Some(ctx) => ctx,
            None => host.project().await?,
        };
        if let Some(n) = ctx.tokens.filter(|_| config.window.is_some()) {
            host.context_tokens(n);
        }
        let Projection {
            mut req,
            source,
            change,
            estimated_bytes,
            hint,
            pruned,
            ..
        } = ctx;
        let room = Room::remaining(&config.context, estimated_bytes);
        let sent_images =
            host.owner()
                .requests
                .prepare(&mut req, source, config.cache, config.store);
        if config.hooks {
            req = match host.check(Review(req)).await? {
                Ok(Review(req)) => req,
                Err(err) => return Ok((Err(err), None)),
            };
            // Reentrant steering invalidates approval only before first delivery.
            if !frozen && apply_steering(host, attempt).await? {
                host.owner().requests.invalidate();
                continue;
            }
        }
        if host.cancelled() {
            return Ok(cancelled());
        }
        if let Some(change) = change {
            host.commit_context(attempt, change).await?;
        }
        if host.cancelled() {
            return Ok(cancelled());
        }
        frozen = true;
        overflow_retried |= pruned;
        let model = req.model.clone();
        let sent = SentRequest::new(attempt.turn, &req, config.window);
        let out = host
            .send(Delivery {
                req,
                sent,
                retry: config.retry,
            })
            .await?;
        if host.cancelled() {
            return Ok((out, None));
        }
        match &out {
            Ok(_) => {
                if let Some(hint) = hint {
                    hint.sent();
                }
                return Ok((out, Some(room)));
            }
            Err(WireError::UnsupportedImage(_)) if sent_images => {
                host.owner().requests.images_unsupported = Some(model);
                host.clear_live(attempt.turn).await?;
            }
            Err(WireError::ContextOverflow(_)) if config.compact && !overflow_retried => {
                overflow_retried = true;
                host.clear_live(attempt.turn).await?;
                let summary = host.summarize(Summary::Overflow(attempt.id)).await?;
                if host.cancelled() {
                    return Ok((out, None));
                }
                if !matches!(summary, SummaryResult::Saved) {
                    projection = host.prune(attempt.id).await?;
                    if projection.is_none() {
                        return Ok((out, None));
                    }
                }
            }
            Err(_) => return Ok((out, None)),
        }
    }
}
