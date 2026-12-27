//! Drive committed work until the host closes. Hosts own waits, not retry or delivery order.
use super::{
    Batch, Completion, Group, Model, Projection, RetryPolicy, Room,
    batch::Dispatch,
    owner::{Owner, Pending, Update},
};
use ion_ai::{CacheRetention, ContextChange, Request, WireError};
use ion_session::{AttemptId, CommitPlan, Entry, JournalHead, TurnId, WallMs};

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
    pub retry: RetryPolicy,
    pub window: Option<u64>,
    pub cache: CacheRetention,
    pub store: bool,
    pub compact: bool,
    pub hooks: bool,
    pub max_steps: u64,
}

pub use super::response::Delivery;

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
    type Error: From<ion_session::JournalError>;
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
    async fn complete(&mut self) -> Result<Completion, Self::Error>;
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
                let limit = attempt.config.max_steps;
                let out = if id.0 > limit && !host.cancelled() {
                    Err(format!(
                        "Ion turn step limit reached ({limit}). Send another message to continue."
                    ))
                } else {
                    infer(&mut host, &attempt, instructions)
                        .await?
                        .map_err(|err| err.to_string())
                };
                host.advance(Update::model(&attempt, host.now(), out))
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
                let event = batch.room.observe(&Room::new(0), call, result, host.now());
                host.advance(event.into()).await?;
            }
            Dispatch::Run(group, slot) => {
                let count = group.calls.len();
                host.launch(group).await?;
                for _ in 0..count {
                    let (call, result) = host.complete().await?.accept(&slot)?;
                    let event = batch.room.observe(&slot, call, result, host.now());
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
        ((active.steer_pending || active.quiet_pending) && !active.stopping)
            .then(|| CommitPlan::new(head, vec![Entry::SteeringApplied { turn, attempt }]))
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
) -> Result<Result<Model, WireError>, H::Error> {
    let cancelled = || Err(WireError::Transport("model work cancelled".into()));
    if host.cancelled() {
        return Ok(cancelled());
    }
    let config = &attempt.config;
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
            room,
            hint,
            pruned,
            ..
        } = ctx;
        let sent_images =
            host.owner()
                .requests
                .prepare(&mut req, source, config.cache, config.store);
        if config.hooks {
            req = match host.check(Review(req)).await? {
                Ok(Review(req)) => req,
                Err(err) => return Ok(Err(err)),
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
        let delivery = Delivery::new(attempt, req, room);
        let origin = delivery.origin();
        let out = host
            .send(delivery)
            .await?
            .and_then(|model| origin.accept(model));
        if host.cancelled() {
            return Ok(out);
        }
        match &out {
            Ok(_) => {
                if let Some(hint) = hint {
                    hint.sent();
                }
                return Ok(out);
            }
            Err(WireError::UnsupportedImage(_)) if sent_images => {
                let requests = &mut host.owner().requests;
                requests.images_unsupported = Some(model);
                if requests.image_required == Some(attempt.turn) {
                    return Ok(out);
                }
                host.clear_live(attempt.turn).await?;
            }
            Err(WireError::ContextOverflow(_)) if config.compact && !overflow_retried => {
                overflow_retried = true;
                host.clear_live(attempt.turn).await?;
                let summary = host.summarize(Summary::Overflow(attempt.id)).await?;
                if host.cancelled() {
                    return Ok(out);
                }
                if !matches!(summary, SummaryResult::Saved) {
                    projection = host.prune(attempt.id).await?;
                    if projection.is_none() {
                        return Ok(out);
                    }
                }
            }
            Err(_) => return Ok(out),
        }
    }
}
