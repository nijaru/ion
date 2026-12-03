//! Request rebuild authority for one admitted Turn. Transient retries stay in
//! generation and retain the frozen request; rebuilds always return to intake.
use super::{Agent, AgentError, AgentEvent, SteeringInbox, compaction::CompactionMode};
use crate::{
    generation::OutputObservation,
    request::{RequestPlan, RequestStep},
    session::{CompactionRetention, SessionError},
    tool_set::ToolCatalog,
};
use ion_ai::{
    Content, IncompleteReason, ModelResponse, ModelRouteReason, ResponseTermination, Role,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

// Only failures of the auxiliary generation may forgo this optimization.
// Cancellation, accounting/storage and local invariants must still stop work.
fn optional_compaction_failure(error: &AgentError) -> Option<String> {
    match error {
        // A provider-cancelled summary is not our operation's cancellation.
        // Intake checks the operation token again before issuing any request.
        AgentError::Provider(error) => Some(format!("provider: {:?}", error.kind)),
        AgentError::ReplayContextChanged => Some("summary provider replay unavailable".into()),
        AgentError::InvalidSummary(reason) => Some(format!("invalid summary: {reason}")),
        AgentError::IncompleteModelResponse => Some("incomplete summary response".into()),
        _ => None,
    }
}

fn usable_public_reply(response: &ModelResponse) -> bool {
    let message = &response.message;
    message.role == Role::Assistant
        && message
            .content
            .iter()
            .all(|part| matches!(part, Content::Text(_) | Content::Thinking(_)))
        && message
            .content
            .iter()
            .any(|part| matches!(part, Content::Text(text) if !text.trim().is_empty()))
}

pub(super) struct RequestCycle<'a> {
    agent: &'a Agent,
    io: &'a crate::SessionIo,
    turn: u64,
    instructions: &'a Arc<str>,
    stop: &'a CancellationToken,
    catalog: Option<Arc<ToolCatalog>>,
    length_recovery_attempted: bool,
    replay_rebased: bool,
}

impl<'a> RequestCycle<'a> {
    pub fn new(
        agent: &'a Agent,
        io: &'a crate::SessionIo,
        turn: u64,
        instructions: &'a Arc<str>,
        stop: &'a CancellationToken,
        catalog: Option<ToolCatalog>,
    ) -> Self {
        Self {
            agent,
            io,
            turn,
            instructions,
            stop,
            catalog: catalog.map(Arc::new),
            length_recovery_attempted: false,
            replay_rebased: false,
        }
    }

    pub async fn next<F, M: Send + 'static>(
        &mut self,
        reason: ModelRouteReason,
        steering: Option<&Arc<SteeringInbox<M>>>,
        observe: &mut F,
    ) -> Result<RequestStep, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        let mut recovery_cut = None;
        let mut reserve_handled = false;
        loop {
            // Yield even for an entirely buffered service/tool sequence.
            tokio::task::yield_now().await;
            if self.stop.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            if self.catalog.is_none() {
                for diagnostic in self.agent.tools.refresh(self.stop.clone()).await {
                    observe(AgentEvent::ToolCatalogWarning(diagnostic));
                }
            }
            if self.stop.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            if let Some(inbox) = steering {
                let inbox = inbox.clone();
                let turn = self.turn;
                let limits = self.agent.limits;
                self.io
                    .run_with(move |session| inbox.record_pending(session, turn, limits))
                    .await?
                    .observe(turn, observe);
            }
            if self.stop.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            let agent = self.agent.clone();
            let instructions = self.instructions.clone();
            let catalog = self.catalog.clone();
            let turn = self.turn;
            let (plan, assistant_seen, prefix_bound) = self
                .io
                .run_with(move |session| {
                    let basis = session.request_basis(&agent.model)?;
                    if basis.turn != Some(turn) {
                        return Err(AgentError::from(SessionError::InvalidHistory));
                    }
                    let assistant_seen = basis.assistant_seen;
                    let prefix_bound = basis.prefix_bound;
                    let plan = RequestPlan::new(
                        session,
                        basis,
                        &agent.service,
                        &agent.tools,
                        reason,
                        agent.request_settings(&instructions),
                        catalog.as_deref(),
                    )?;
                    Ok((plan, assistant_seen, prefix_bound))
                })
                .await?;
            let output_budget = plan.output_budget();
            let required = output_budget.is_none();
            let keep_bytes = plan.keep_bytes();
            // Optional compaction shares the measured target but must not
            // trade away the latest tool evidence for more reply room.
            // A size-bounded partial cut may still need the remaining prefix;
            // a complete cut must not trigger a redundant optional summary.
            if !prefix_bound
                && (required
                    || (!reserve_handled
                        && output_budget.is_some_and(|budget| budget < plan.output_reserve())))
            {
                let (retention, mode) = if required {
                    (
                        CompactionRetention::RecentBytes(keep_bytes),
                        CompactionMode::Required,
                    )
                } else {
                    (
                        CompactionRetention::ReserveOutput(keep_bytes),
                        CompactionMode::Optional,
                    )
                };
                // Every outcome rebuilds or exits. Do not retain this unused
                // request while the summary builds another context view.
                drop(plan);
                match self
                    .agent
                    .compact_inner(None, self.io, self.stop, retention, mode, observe)
                    .await
                {
                    Ok(Some(chunked)) => {
                        if !chunked {
                            reserve_handled = true;
                        }
                        continue;
                    }
                    // Even a discarded summary may have awaited I/O. Return
                    // through intake for newly queued steering/stop.
                    Ok(None) | Err(AgentError::ContextTooLarge) if !required => {
                        reserve_handled = true;
                        continue;
                    }
                    Ok(None) => return Err(AgentError::ContextTooLarge),
                    Err(error) => {
                        if !required && let Some(reason) = optional_compaction_failure(&error) {
                            reserve_handled = true;
                            observe(AgentEvent::ContextCompactionSkipped { reason });
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            let output_budget = output_budget.ok_or(AgentError::ContextTooLarge)?;
            let issued = plan
                .issue(
                    self.io,
                    self.agent.clock.as_ref(),
                    &self.agent.service,
                    self.stop,
                    observe,
                )
                .await?;
            let attempt = issued.attempt;
            if !assistant_seen
                && !self.replay_rebased
                && matches!(&attempt.outcome, Err(AgentError::ReplayContextChanged))
            {
                let turn = self.turn;
                self.io
                    .run(move |session| session.rebase_provider_replay(turn))
                    .await?;
                observe(AgentEvent::ProviderReplayRebased);
                self.replay_rebased = true;
                continue;
            }
            let unobserved_overflow = attempt.context_length_exceeded()
                && attempt.output == OutputObservation::Unobserved;
            let recoverable_length = !self.length_recovery_attempted
                && matches!(
                    &attempt.outcome,
                    Ok(ModelResponse {
                        termination: ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
                        usage: ion_ai::Usage { output_tokens: Some(output), .. },
                        ..
                    }) if *output < u64::from(output_budget)
                );
            let recovery_retention = match recovery_cut {
                None if unobserved_overflow || recoverable_length => {
                    Some(CompactionRetention::RecentBytes(keep_bytes))
                }
                // The configured estimate left too much raw history. One
                // stronger cut can still help; never repeat observed output
                // or discard the latest active tool batch to get it to fit.
                Some(CompactionRetention::RecentBytes(_)) if unobserved_overflow => {
                    Some(CompactionRetention::LatestActiveBatch)
                }
                _ => None,
            };
            if !prefix_bound && let Some(retention) = recovery_retention {
                let recovery = self.compact_recovery(retention, observe).await;
                let skipped = if recoverable_length
                    && !self.stop.is_cancelled()
                    && attempt.outcome.as_ref().is_ok_and(usable_public_reply)
                {
                    recovery
                        .as_ref()
                        .err()
                        .and_then(optional_compaction_failure)
                } else {
                    None
                };
                match (recovery, skipped) {
                    (_, Some(reason)) => {
                        // A failed speculative summary must not displace the original
                        // public reply. The Turn can still commit it as incomplete.
                        observe(AgentEvent::ContextCompactionSkipped { reason });
                    }
                    (Ok(false), None) => {}
                    (Err(error @ AgentError::Session(_)), None) => return Err(error),
                    (recovery, None) => {
                        // This attempt won't reach the Turn. Failed streams
                        // were accounted by generation; account finished ones here.
                        if let Some(observed) = &attempt.usage {
                            let execution = observed.execution.clone();
                            let usage = observed.usage;
                            self.io
                                .run(move |session| {
                                    session.record_uncommitted_usage(
                                        crate::session::ModelUsagePurpose::Assistant,
                                        execution,
                                        usage,
                                    )
                                })
                                .await?;
                        }
                        recovery?;
                        recovery_cut = Some(retention);
                        if recoverable_length {
                            self.length_recovery_attempted = true;
                            observe(AgentEvent::ResponseRestarted);
                        }
                        continue;
                    }
                }
            }
            let started = attempt.timing.start;
            return Ok(RequestStep {
                generated: attempt.into_result()?,
                plan: issued.plan,
                started,
            });
        }
    }

    async fn compact_recovery<F>(
        &self,
        retention: CompactionRetention,
        observe: &mut F,
    ) -> Result<bool, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        let mut changed = false;
        // Each chunk advances the committed cut through settled history. No
        // coding request or tool step can extend that history inside this loop.
        while let Some(more) = self
            .agent
            .compact_inner(
                None,
                self.io,
                self.stop,
                retention,
                CompactionMode::Required,
                observe,
            )
            .await?
        {
            changed = true;
            if !more {
                break;
            }
        }
        Ok(changed)
    }
}
