//! Drive a committed model attempt. Hosts own waits, not retry or delivery order.
use super::{Attempt, Model, Projection, Requests, Retry, Room, model_event};
use ion_ai::{CacheRetention, ContextChange, Request, WireError};
use ion_session::{AttemptId, ContextConfig, Event, TurnId, WallMs};

pub enum Summary {
    BeforeModel(Option<String>),
    Overflow(AttemptId),
}

pub enum SummaryResult {
    Unavailable,
    Unchanged,
    Saved,
}

pub struct Settings<'a> {
    pub context: &'a ContextConfig,
    pub cache: CacheRetention,
    pub store: bool,
    pub compact: bool,
    pub hooks: bool,
    pub max_steps: u64,
}

/// Scoped to one committed attempt. Waits must service host controls and join
/// owned work before returning. Host errors abort the driver; wire errors are
/// model outcomes. Local executors need not make their futures Send.
#[allow(async_fn_in_trait)]
pub trait Host {
    type Error;
    fn identity(&self) -> (TurnId, AttemptId);
    fn projected(&self, _ctx: &Projection) {}
    fn settings(&self) -> Settings<'_>;
    fn requests(&mut self) -> &mut Requests;
    fn cancelled(&self) -> bool;
    fn now(&self) -> WallMs;
    async fn activate(&mut self) -> Result<(), Self::Error>;
    async fn project(&mut self) -> Result<Projection, Self::Error>;
    async fn prune(&mut self) -> Result<Option<Projection>, Self::Error>;
    async fn summarize(&mut self, mode: Summary) -> Result<SummaryResult, Self::Error>;
    async fn steer(&mut self) -> Result<bool, Self::Error>;
    async fn check(&mut self, req: Request) -> Result<Result<Request, WireError>, Self::Error>;
    async fn commit_context(&mut self, change: ContextChange) -> Result<(), Self::Error>;
    async fn send(&mut self, req: Request) -> Result<Result<Model, WireError>, Self::Error>;
    async fn clear_live(&mut self) -> Result<(), Self::Error>;
    async fn advance(&mut self, event: Event, approved: Option<Room>) -> Result<(), Self::Error>;
}

pub async fn run<H: Host>(host: &mut H, instructions: Option<String>) -> Result<(), H::Error> {
    let (turn, attempt) = host.identity();
    let (out, approved) = infer(host, attempt, instructions).await?;
    let event = model_event(host.now(), turn, attempt, out);
    host.advance(event, approved).await
}

async fn prepare<H: Host>(
    host: &mut H,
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
                && let Some(pruned) = host.prune().await?
            {
                return Ok(Some(pruned));
            }
            Ok(original)
        }
        _ => {
            host.steer().await?;
            Ok(None)
        }
    }
}

async fn infer<H: Host>(
    host: &mut H,
    attempt: AttemptId,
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
    if attempt.0 > host.settings().max_steps {
        return Ok((
            Err(WireError::InvalidRequest("turn step limit reached".into())),
            None,
        ));
    }
    host.activate().await?;
    let mut projection = prepare(host, instructions).await?;
    let mut state = Attempt::default();
    loop {
        if host.cancelled() {
            return Ok(cancelled());
        }
        let ctx = match projection.take() {
            Some(ctx) => ctx,
            None => host.project().await?,
        };
        host.projected(&ctx);
        let Projection {
            mut req,
            source,
            change,
            estimated_bytes,
            hint,
            pruned,
            ..
        } = ctx;
        let Settings {
            context,
            cache,
            store,
            compact,
            hooks,
            ..
        } = host.settings();
        let room = Room::remaining(context, estimated_bytes);
        let sent_images = host.requests().prepare(&mut req, source, cache, store);
        if hooks {
            req = match host.check(req).await? {
                Ok(req) => req,
                Err(err) => return Ok((Err(err), None)),
            };
            // Reentrant steering invalidates approval only before first delivery.
            if state.can_steer() && host.steer().await? {
                host.requests().invalidate();
                continue;
            }
        }
        if host.cancelled() {
            return Ok(cancelled());
        }
        if let Some(change) = change {
            host.commit_context(change).await?;
        }
        if host.cancelled() {
            return Ok(cancelled());
        }
        state.sending(pruned);
        let model = req.model.clone();
        let out = host.send(req).await?;
        if !host.cancelled() {
            match &out {
                Ok(_) => {
                    if let Some(hint) = hint {
                        hint.sent();
                    }
                    return Ok((out, Some(room)));
                }
                Err(error) => {
                    if let Some(retry) =
                        state.retry(host.requests(), &model, error, sent_images, compact)
                    {
                        host.clear_live().await?;
                        match retry {
                            Retry::WithoutImages => continue,
                            Retry::Compact => {
                                let saved = matches!(
                                    host.summarize(Summary::Overflow(attempt)).await?,
                                    SummaryResult::Saved
                                );
                                if !host.cancelled() {
                                    if saved {
                                        continue;
                                    }
                                    projection = host.prune().await?;
                                    if projection.is_some() {
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return Ok((out, None));
    }
}
