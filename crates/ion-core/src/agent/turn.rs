//! One admitted Turn: origin publication, phase sequencing and final closure.
use super::{
    Agent, AgentError, AgentEvent, SteeringInbox,
    effects::OrderedBatch,
    inbox::CommittedInputs,
    recovery::{TurnOrigin, TurnStart},
    request_cycle::RequestCycle,
};
use crate::{
    generation::GeneratedResponse,
    request::RequestStep,
    session::{AssistantRecord, StoredToolActivity, TurnEndReason},
    tool_set::ToolActivity,
};
use ion_ai::{
    Content, IncompleteReason, ModelExecution, ModelResponse, ModelRouteReason,
    ResponseTermination, Role, ToolCall,
};
use std::{collections::BTreeSet, sync::Arc};
use tokio_util::sync::CancellationToken;

pub(super) struct Turn<'a> {
    pub agent: &'a Agent,
    pub io: &'a crate::SessionIo,
    pub start: TurnStart,
    pub instructions: String,
    pub stop: &'a CancellationToken,
}

enum TurnAnswer {
    Completed(String),
    OutputLimited,
}

fn validated_calls(
    response: &ModelResponse,
    execution: &ModelExecution,
    output_limited: bool,
) -> Result<Vec<ToolCall>, AgentError> {
    if response.message.role != Role::Assistant {
        return Err(AgentError::IncompleteModelResponse);
    }
    if matches!(response.termination, ResponseTermination::Incomplete(_)) && !output_limited {
        return Err(AgentError::IncompleteModelResponse);
    }
    if response
        .message
        .provider_replay
        .as_ref()
        .is_some_and(|replay| !replay.is_compatible_with(&execution.route.effective.provider))
    {
        return Err(AgentError::InvalidProviderReplay);
    }
    let mut ids = std::collections::HashSet::new();
    let mut calls = Vec::new();
    let mut text = false;
    for content in &response.message.content {
        match content {
            Content::ToolCall(call) => {
                if call.id.is_empty() || call.name.is_empty() || !ids.insert(&call.id) {
                    return Err(AgentError::InvalidToolCall);
                }
                calls.push(call.clone());
            }
            Content::Text(value) => text |= !value.trim().is_empty(),
            Content::Thinking(_) => {}
            Content::Image(_) | Content::ToolResult(_) => {
                return Err(AgentError::IncompleteModelResponse);
            }
        }
    }
    if calls.is_empty() && !text {
        return Err(if output_limited {
            AgentError::OutputLimitReached
        } else {
            AgentError::IncompleteModelResponse
        });
    }
    Ok(calls)
}

impl Turn<'_> {
    pub async fn run<F, M: Send + 'static>(
        self,
        steering: Option<&Arc<SteeringInbox<M>>>,
        observe: &mut F,
    ) -> Result<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        let Self {
            agent,
            io,
            start,
            instructions,
            stop,
        } = self;
        let instructions: Arc<str> = instructions.into();
        let turn = start.turn;
        let mut reason = match start.origin {
            TurnOrigin::User { entry, input } => {
                observe(AgentEvent::TurnAccepted { turn, entry, input });
                ModelRouteReason::UserRequest
            }
            TurnOrigin::Resumed { point } => {
                observe(AgentEvent::TurnResumed { point });
                ModelRouteReason::Recovery
            }
            TurnOrigin::Automated { entry, notices } => {
                observe(AgentEvent::CompletionCommitted {
                    turn,
                    entry,
                    notices,
                    new_turn: true,
                });
                ModelRouteReason::DelegationCompletion
            }
        };
        if start.interrupted > 0 {
            observe(AgentEvent::InterruptedCalls(start.interrupted));
        }
        let mut cycle = RequestCycle::new(agent, io, turn, &instructions, stop, start.catalog);
        let mut batch = None;
        let outcome = async {
            loop {
                let RequestStep {
                    generated: GeneratedResponse { response, route },
                    plan,
                    started,
                } = cycle.next(reason, steering, observe).await?;
                let catalog = plan.catalog();
                let execution = ModelExecution {
                    route,
                    returned_model: response.returned_model.clone(),
                };
                let output_limited = matches!(
                    response.termination,
                    ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens)
                );
                let calls = match validated_calls(&response, &execution, output_limited) {
                    Ok(calls) => calls,
                    Err(error) => {
                        io.run(move |session| {
                            session.record_uncommitted_usage(
                                crate::session::ModelUsagePurpose::Assistant,
                                execution,
                                response.usage,
                            )
                        })
                        .await?;
                        return Err(error);
                    }
                };
                if output_limited && calls.is_empty() {
                    let mut message = response.message;
                    message
                        .content
                        .retain(|part| matches!(part, Content::Text(_)));
                    message.provider_replay = None;
                    let content = message.content.clone();
                    let assistant = AssistantRecord {
                        message,
                        tool_activities: Vec::new(),
                        execution,
                        usage: response.usage,
                    };
                    let (entry, end) = io
                        .run(move |session| session.close_output_limited_answer(turn, assistant))
                        .await?;
                    observe(AgentEvent::AssistantCommitted {
                        turn,
                        entry,
                        content,
                        tool_activities: Vec::new(),
                        termination: response.termination,
                    });
                    observe(AgentEvent::TurnEnded {
                        turn,
                        entry: end,
                        reason: TurnEndReason::output_limit_reached(),
                    });
                    return Ok(TurnAnswer::OutputLimited);
                }
                let tool_activities = calls
                    .iter()
                    .map(|call| StoredToolActivity {
                        call_id: call.id.clone(),
                        activity: catalog.activity(call),
                    })
                    .collect::<Vec<_>>();
                let committed_content = response.message.content.clone();
                if output_limited {
                    let assistant = AssistantRecord {
                        message: response.message,
                        tool_activities: tool_activities.clone(),
                        execution: execution.clone(),
                        usage: response.usage,
                    };
                    let (entry, results) = io
                        .run(move |session| session.record_truncated_assistant(turn, assistant))
                        .await?;
                    observe(AgentEvent::AssistantCommitted {
                        turn,
                        entry,
                        content: committed_content,
                        tool_activities,
                        termination: response.termination,
                    });
                    for result in results {
                        let activity = calls
                            .iter()
                            .find(|call| call.id == result.call_id)
                            .map_or_else(
                                || ToolActivity::external(&result.name),
                                |call| catalog.activity(call),
                            );
                        observe(AgentEvent::ToolFinished {
                            call_id: result.call_id,
                            name: result.name,
                            activity,
                            outcome: result.outcome,
                        });
                    }
                    plan.record_observed_input(io, &execution, response.usage)
                        .await?;
                    reason = ModelRouteReason::ToolContinuation;
                    continue;
                }
                let final_text = response
                    .message
                    .content
                    .iter()
                    .filter_map(|content| {
                        if let Content::Text(text) = content {
                            Some(text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let batch_result_bytes = (calls.len() > 1)
                    .then(|| crate::prompt_size::MessageBytes::measure(&response.message).ok())
                    .flatten()
                    .map(|bytes| plan.batch_result_bytes(bytes, response.usage))
                    .filter(|&bytes| bytes > 0);
                let assistant = AssistantRecord {
                    message: response.message,
                    tool_activities: tool_activities.clone(),
                    execution: execution.clone(),
                    usage: response.usage,
                };
                // Assistant plus ready boundary input commits atomically. Later
                // arrivals remain in the inbox for the next request boundary.
                let commitment = if calls.is_empty()
                    && let Some(inbox) = steering
                {
                    let inbox = inbox.clone();
                    let limits = agent.limits;
                    io.run_with(move |session| {
                        inbox.record_assistant(session, turn, assistant, limits)
                    })
                    .await
                } else {
                    io.run_with(move |session| {
                        session
                            .commit_assistant(turn, assistant, Vec::new(), Vec::new())
                            .map(|(committed, _)| (committed, CommittedInputs::default()))
                            .map_err(AgentError::from)
                    })
                    .await
                };
                let (committed, committed_steering) = match commitment {
                    Ok(committed) => committed,
                    Err(error) => {
                        // Admission can reject ready boundary input before the
                        // atomic write. Storage faults never get a fallback write.
                        if !matches!(error, AgentError::Session(_)) {
                            io.run(move |session| {
                                session.record_uncommitted_usage(
                                    crate::session::ModelUsagePurpose::Assistant,
                                    execution,
                                    response.usage,
                                )
                            })
                            .await?;
                        }
                        return Err(error);
                    }
                };
                observe(AgentEvent::AssistantCommitted {
                    turn,
                    entry: committed.entry,
                    content: committed_content,
                    tool_activities,
                    termination: response.termination,
                });
                let human_continuation = !committed_steering.steering.is_empty();
                committed_steering.observe(turn, observe);
                plan.record_observed_input(io, &execution, response.usage)
                    .await?;
                if let Some(entry) = committed.end {
                    observe(AgentEvent::TurnEnded {
                        turn,
                        entry,
                        reason: TurnEndReason::Completed,
                    });
                    observe(AgentEvent::Final(final_text.clone()));
                    return Ok(TurnAnswer::Completed(final_text));
                }
                reason = if calls.is_empty() && human_continuation {
                    ModelRouteReason::Steering
                } else if calls.is_empty() {
                    ModelRouteReason::DelegationCompletion
                } else {
                    ModelRouteReason::ToolContinuation
                };
                if !calls.is_empty() {
                    batch
                        .insert(OrderedBatch::new(
                            calls,
                            committed.entry,
                            plan,
                            agent.limits.prompt_cache_warming,
                            response.usage,
                            started,
                            batch_result_bytes,
                        ))
                        .run(agent, io, turn, &instructions, stop, observe)
                        .await?;
                    batch = None;
                }
            }
        }
        .await;
        match outcome {
            Ok(TurnAnswer::Completed(answer)) => Ok(answer),
            Ok(TurnAnswer::OutputLimited) => Err(AgentError::OutputLimitReached),
            Err(error) => {
                // Storage failure blocks dependency and is never disguised by a
                // second closure write. Only the live batch proves non-dispatch.
                if !matches!(error, AgentError::Session(_)) {
                    let reason = error.end_reason();
                    let never_dispatched = batch
                        .as_ref()
                        .map_or_else(BTreeSet::new, |batch| batch.never_dispatched().clone());
                    let ending = reason.clone();
                    let closure = io
                        .run(move |session| session.end_turn(turn, ending, &never_dispatched))
                        .await?;
                    for (result, activity) in closure.settlements {
                        observe(AgentEvent::ToolFinished {
                            call_id: result.call_id,
                            name: result.name,
                            activity,
                            outcome: result.outcome,
                        });
                    }
                    observe(AgentEvent::TurnEnded {
                        turn,
                        entry: closure.entry,
                        reason,
                    });
                }
                Err(error)
            }
        }
    }
}
