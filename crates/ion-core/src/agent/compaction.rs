//! Bounded settled-prefix summarization through the shared generation lifecycle.
use std::sync::Arc;

use ion_ai::{
    Content, IncompleteReason, ModelExecution, ModelRequest, ModelRoute, ModelRouteReason,
    ResponseTermination, Role,
};
use tokio_util::sync::CancellationToken;

use super::{Agent, AgentError, AgentEvent, contained_observer, observation_result};
use crate::{
    generation::{GeneratedResponse, OutputObservation, generate_with_retry},
    session::{CompactionPlanning, CompactionRetention, Session},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactionMode {
    Optional,
    Required,
    FirstExplicitChunk,
}

impl Agent {
    /// Summarize a settled prefix while retaining the complete raw Session.
    /// Optional literal focus applies only to this operation, including its chunks.
    pub fn compact<F>(
        &self,
        instructions: Option<String>,
        session: Arc<Session>,
        stop: CancellationToken,
        observe: F,
    ) -> crate::Operation<bool, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        let stop = stop.child_token();
        let instructions = instructions.filter(|text| !text.trim().is_empty());
        let agent = self.clone();
        session.operations.start(stop.clone(), {
            let session = session.clone();
            async move {
                let (mut observe, failed) = contained_observer(observe, stop.clone());
                let result = agent
                    .compact_owned(instructions.as_deref(), &session, stop, &mut observe)
                    .await;
                observation_result(result, failed.load(std::sync::atomic::Ordering::Relaxed))
            }
        })
    }

    async fn compact_owned<F>(
        &self,
        instructions: Option<&str>,
        session: &Arc<Session>,
        stop: CancellationToken,
        observe: &mut F,
    ) -> Result<bool, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        if stop.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let io = session.io()?;
        let (reasoning, context_bytes) = io
            .run(move |session| {
                Ok((
                    session.reasoning()?,
                    crate::json_size::encoded_len(&crate::prompt_size::NeutralMessages(
                        &session.context_messages()?,
                    ))?,
                ))
            })
            .await?;
        self.validate_reasoning(reasoning)?;
        let keep_bytes = self.limits.compaction_keep_bytes(0).min(context_bytes / 2);
        let mut changed = false;
        loop {
            let mode = if changed {
                CompactionMode::Required
            } else {
                CompactionMode::FirstExplicitChunk
            };
            match self
                .compact_inner(
                    instructions,
                    &io,
                    &stop,
                    CompactionRetention::RecentBytes(keep_bytes),
                    mode,
                    observe,
                )
                .await?
            {
                Some(chunked) => {
                    changed = true;
                    if !chunked {
                        return Ok(true);
                    }
                }
                None => return Ok(changed),
            }
        }
    }

    pub(super) async fn compact_inner<F>(
        &self,
        instructions: Option<&str>,
        io: &crate::SessionIo,
        stop: &CancellationToken,
        retention: CompactionRetention,
        mode: CompactionMode,
        observe: &mut F,
    ) -> Result<Option<bool>, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        let mut check_access = mode == CompactionMode::FirstExplicitChunk;
        let output_tokens = self.limits.max_output_tokens.min(4096);
        let mut max_through_entry = u64::MAX;
        let focus = instructions.map(Arc::<str>::from);
        let (through_entry, chunked, source_bytes, retained_input_bytes, generated) = loop {
            if stop.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            let focus = focus.clone();
            let limits = self.limits;
            let planned = io
                .run_with(move |session| {
                    let plan = match session.compaction_plan(
                        focus.as_deref(),
                        retention,
                        limits.max_request_bytes,
                        limits.image_input,
                        max_through_entry,
                    )? {
                        CompactionPlanning::Plan(plan) => plan,
                        CompactionPlanning::NothingToCompact => return Ok(None),
                        CompactionPlanning::CannotFitBounds => {
                            return Err(AgentError::ContextTooLarge);
                        }
                    };
                    Ok(Some((plan, session.reasoning()?)))
                })
                .await?;
            let Some((plan, reasoning)) = planned else {
                return Ok(None);
            };
            let source_bytes = crate::json_size::encoded_len(
                &crate::prompt_size::NeutralMessages(&plan.messages),
            )?;
            let mut request = ModelRequest {
                route: ModelRoute::direct(self.model.clone(), ModelRouteReason::Auxiliary),
                provider_session_id: Some(io.session().provider_session_id().to_string()),
                instructions: Some(crate::summary::INSTRUCTIONS.into()),
                messages: vec![crate::summary::input(
                    instructions,
                    plan.messages,
                    self.limits.image_input,
                )?],
                tools: Vec::new(),
                context_timeline: None,
                prompt_cache: ion_ai::PromptCacheIntent::Default,
                controls: self.limits.controls(reasoning, false),
            };
            let context_overhead = self
                .service
                .context_encoding_overhead(ion_ai::ModelContextEncoding::from_request(&request))?;
            let Some(available) =
                self.limits
                    .request_output_budget(&request, output_tokens, context_overhead)?
            else {
                max_through_entry = plan
                    .smaller_through_entry
                    .ok_or(AgentError::ContextTooLarge)?;
                continue;
            };
            request.controls.max_output_tokens = available;
            if check_access {
                // Planning is read-only. Only this first preflight can prove
                // there has been no generation, usage, or committed chunk.
                self.preflight_access(stop)
                    .await
                    .map_err(|error| match error {
                        AgentError::Provider(error) => AgentError::CompactionAccess(error),
                        error => error,
                    })?;
                check_access = false;
            }
            let attempt = generate_with_retry(
                self.clock.as_ref(),
                &self.service,
                &mut request,
                stop,
                &mut |_| {},
                |observed| {
                    io.run_with(move |session| {
                        session
                            .record_uncommitted_usage(
                                crate::session::ModelUsagePurpose::Compaction,
                                observed.execution,
                                observed.usage,
                            )
                            .map_err(AgentError::from)
                    })
                },
            )
            .await;
            let overflow = attempt.context_length_exceeded();
            // Estimates can miss provider capacity. Halve the remaining settled
            // cuts, never replay a partial summary or change the model/authority.
            if overflow
                && attempt.output == OutputObservation::Unobserved
                && let Some(smaller) = plan.smaller_through_entry
            {
                observe(AgentEvent::ContextCompactionRetry {
                    through_entry: plan.through_entry,
                    next_through_entry: smaller,
                });
                if let Some(observed) = attempt.usage {
                    io.run(move |session| {
                        session.record_uncommitted_usage(
                            crate::session::ModelUsagePurpose::Compaction,
                            observed.execution,
                            observed.usage,
                        )
                    })
                    .await?;
                }
                max_through_entry = smaller;
                continue;
            }
            break (
                plan.through_entry,
                plan.chunked,
                source_bytes,
                plan.retained_input_bytes,
                attempt.into_result()?,
            );
        };
        let GeneratedResponse { response, route } = generated;
        let summary = summary_text(&response).and_then(|summary| {
            if stop.is_cancelled() {
                Err(AgentError::Cancelled)
            } else {
                Ok(summary)
            }
        });
        let execution = ModelExecution {
            route,
            returned_model: response.returned_model,
        };
        let summary = match summary {
            Ok(summary) => summary,
            Err(error) => {
                io.run(move |session| {
                    session.record_uncommitted_usage(
                        crate::session::ModelUsagePurpose::Compaction,
                        execution,
                        response.usage,
                    )
                })
                .await?;
                return Err(error);
            }
        };
        // Optional output-room planning must not replace a usable context with
        // a larger summary. Mandatory recovery and explicit compaction retain
        // their existing policy; their provider wire can differ from this view.
        if mode == CompactionMode::Optional
            && crate::json_size::encoded_len(&crate::prompt_size::NeutralMessages(&[
                crate::session::summary_message(through_entry, &summary),
            ]))?
            .saturating_add(retained_input_bytes)
                >= source_bytes
        {
            io.run(move |session| {
                session.record_uncommitted_usage(
                    crate::session::ModelUsagePurpose::Compaction,
                    execution,
                    response.usage,
                )
            })
            .await?;
            return Ok(None);
        }
        io.run(move |session| {
            session.record_compaction(through_entry, summary, execution, response.usage)
        })
        .await?;
        observe(AgentEvent::ContextCompacted { through_entry });
        Ok(Some(chunked))
    }
}

fn summary_text(response: &ion_ai::ModelResponse) -> Result<String, AgentError> {
    if let ResponseTermination::Incomplete(reason) = &response.termination {
        let reason = match reason {
            IncompleteReason::MaxOutputTokens => "model output limit reached",
            IncompleteReason::ContextLength => "model context limit reached",
            IncompleteReason::ContentFilter => "provider content filter interrupted response",
            IncompleteReason::Other(_) => "provider ended response before completion",
        };
        return Err(AgentError::InvalidSummary(reason));
    }
    if response.message.role != Role::Assistant {
        return Err(AgentError::InvalidSummary(
            "response is not an assistant message",
        ));
    }
    if response
        .message
        .content
        .iter()
        .any(|part| !matches!(part, Content::Text(_) | Content::Thinking(_)))
    {
        return Err(AgentError::InvalidSummary(
            "response contains non-text content",
        ));
    }
    let summary = response
        .message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if summary.trim().is_empty() {
        return Err(AgentError::InvalidSummary(
            "response contains no summary text",
        ));
    }
    Ok(summary)
}
