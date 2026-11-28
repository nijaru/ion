//! Optional provider prefix refresh while owned tool execution continues.
//! Optimization failures never override committed effect outcomes.
use std::time::Duration;

use ion_ai::ModelRequest;
use tokio_util::sync::CancellationToken;

use super::{Agent, AgentError};
use crate::{MonotonicTime, generation::refresh_prompt_cache, tool_set::ToolExecution};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct PromptCacheWarmingPolicy {
    /// Cache lifetime. Warming is disabled when the ten-second safety margin
    /// leaves no positive refresh point within the one-hour active horizon.
    pub lifetime_seconds: u64,
    /// Micro-US-dollars per million tokens.
    pub cache_write_microusd_per_million: u64,
    pub cache_read_microusd_per_million: u64,
    pub output_microusd_per_million: u64,
    pub minimum_savings_microusd: u64,
}

impl PromptCacheWarmingPolicy {
    fn cached_prefix_tokens(self, usage: ion_ai::Usage) -> Option<u64> {
        if usage.cache_read_input_tokens.is_none() && usage.cache_write_input_tokens.is_none() {
            return None;
        }
        let tokens = usage
            .cache_read_input_tokens
            .unwrap_or(0)
            .checked_add(usage.cache_write_input_tokens.unwrap_or(0))?;
        (tokens > 0).then_some(tokens)
    }

    fn token_cost_microusd(tokens: u64, rate_microusd_per_million: u64) -> u128 {
        u128::from(tokens).saturating_mul(u128::from(rate_microusd_per_million)) / 1_000_000
    }

    fn net_refresh_savings_microusd(self, prefix_tokens: u64) -> Option<u64> {
        let miss = Self::token_cost_microusd(prefix_tokens, self.cache_write_microusd_per_million);
        let hit = Self::token_cost_microusd(prefix_tokens, self.cache_read_microusd_per_million);
        let refresh = hit.saturating_add(Self::token_cost_microusd(
            1,
            self.output_microusd_per_million,
        ));
        let net = miss.checked_sub(hit)?.checked_sub(refresh)?;
        u64::try_from(net).ok()
    }

    fn should_warm(self, usage: ion_ai::Usage) -> bool {
        self.cached_prefix_tokens(usage)
            .and_then(|tokens| self.net_refresh_savings_microusd(tokens))
            .is_some_and(|net| net >= self.minimum_savings_microusd)
    }

    /// No immediate refresh: a lifetime within the safety margin cannot be
    /// extended economically and must not create a zero-delay request loop.
    fn refresh_after(self) -> Option<Duration> {
        let ninety_percent = self.lifetime_seconds.saturating_mul(9) / 10;
        let ten_second_margin = self.lifetime_seconds.checked_sub(10)?;
        (ten_second_margin > 0).then(|| Duration::from_secs(ninety_percent.min(ten_second_margin)))
    }
}

const ACTIVE_CACHE_WARMING_LIMIT: Duration = Duration::from_secs(60 * 60);

pub(super) struct PromptCacheWarmer {
    policy: PromptCacheWarmingPolicy,
    refresh_after: Duration,
    next_refresh: MonotonicTime,
    expires_at: MonotonicTime,
    stop_at: MonotonicTime,
}

impl PromptCacheWarmer {
    pub(super) fn new(
        policy: PromptCacheWarmingPolicy,
        usage: ion_ai::Usage,
        request_started: MonotonicTime,
    ) -> Option<Self> {
        if !policy.should_warm(usage) {
            return None;
        }
        let refresh_after = policy.refresh_after()?;
        // Discard ineligible delays before constructing their deadlines.
        if refresh_after >= ACTIVE_CACHE_WARMING_LIMIT {
            return None;
        }
        let next_refresh = request_started.checked_add(refresh_after)?;
        let expires_at =
            request_started.checked_add(Duration::from_secs(policy.lifetime_seconds))?;
        let stop_at = request_started.checked_add(ACTIVE_CACHE_WARMING_LIMIT)?;
        Some(Self {
            policy,
            refresh_after,
            next_refresh,
            expires_at,
            stop_at,
        })
    }

    fn reschedule(&mut self, usage: ion_ai::Usage, refresh_started: MonotonicTime) -> bool {
        if !self.policy.should_warm(usage) {
            return false;
        }
        let (Some(next_refresh), Some(expires_at)) = (
            refresh_started
                .checked_add(self.refresh_after)
                .filter(|next| *next < self.stop_at),
            refresh_started.checked_add(Duration::from_secs(self.policy.lifetime_seconds)),
        ) else {
            return false;
        };
        self.next_refresh = next_refresh;
        self.expires_at = expires_at;
        true
    }
}

pub(super) async fn execute_with_cache_warming(
    agent: &Agent,
    io: &crate::SessionIo,
    turn: u64,
    request: &ModelRequest,
    tool: ion_ai::BoxFuture<'_, Result<ToolExecution, AgentError>>,
    stop: &CancellationToken,
    warmer: &mut Option<PromptCacheWarmer>,
) -> Result<ToolExecution, AgentError> {
    enum Selected {
        Tool(Result<ToolExecution, AgentError>),
        Refresh {
            started: MonotonicTime,
            completed: bool,
        },
        Stopped,
    }
    tokio::pin!(tool);
    loop {
        let Some(state) = warmer.as_ref() else {
            return tool.await;
        };
        let deadline = state.next_refresh;
        let valid_until = state.expires_at.min(state.stop_at);
        // The sample outlives the refresh future: a tool finishing or Stop may
        // drop that future after usage arrived but before provider completion.
        let mut observed = None;
        let outcome = {
            let refresh = async {
                agent.clock.sleep_until(deadline).await;
                let started = agent.clock.now();
                let completed = started < valid_until
                    && refresh_prompt_cache(&agent.service, request.clone(), stop, &mut observed)
                        .await;
                (started, completed)
            };
            tokio::pin!(refresh);
            tokio::select! {
                output = &mut tool => Selected::Tool(output),
                (started, completed) = &mut refresh => Selected::Refresh { started, completed },
                () = stop.cancelled() => Selected::Stopped,
            }
        };
        if let Some(sample) = &observed {
            // Optimization accounting cannot interrupt owned effects. The next
            // correctness-critical write still surfaces storage faults.
            let execution = sample.execution.clone();
            let usage = sample.usage;
            let _ = io
                .run(move |session| session.record_cache_warm(turn, execution, usage))
                .await;
        }
        match outcome {
            Selected::Tool(output) => return output,
            Selected::Stopped => {
                *warmer = None;
                // Refresh has been dropped; join owned executor/delegation cleanup.
                return tool.await;
            }
            Selected::Refresh { started, completed } => {
                if !completed
                    || !observed.is_some_and(|sample| {
                        warmer
                            .as_mut()
                            .is_some_and(|state| state.reschedule(sample.usage, started))
                    })
                {
                    *warmer = None;
                }
            }
        }
    }
}
