//! One committed, ordered batch. Its non-dispatch proof is live custody, never
//! reconstructed from a missing observation after process loss.
use super::{
    Agent, AgentError, AgentEvent, PromptCacheWarmingPolicy,
    cache_warming::{PromptCacheWarmer, execute_with_cache_warming},
};
use crate::{
    Clock, MonotonicTime,
    clock::sleep,
    request::RequestPlan,
    session::ModelContextSnapshot,
    tool_set::{ToolDispatch, ToolExecution},
};
use ion_ai::{Content, Message, Role, ToolCall, ToolResult};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

fn framed_message_bytes(message: &Message) -> Result<usize, serde_json::Error> {
    Ok(
        crate::json_size::encoded_len(&crate::prompt_size::NeutralMessage::from(message))?
            .saturating_add(1),
    ) // Array separator in the next request.
}

fn result_frame_bytes(call: &ToolCall) -> Result<usize, serde_json::Error> {
    let empty = Message {
        role: Role::Tool,
        content: vec![Content::ToolResult(ToolResult {
            call_id: call.id.clone(),
            name: call.name.clone(),
            result: serde_json::Value::Null,
            images: Vec::new(),
            is_error: false,
        })],
        provider_replay: None,
    };
    Ok(framed_message_bytes(&empty)?.saturating_sub(b"null".len()))
}

pub(super) struct OrderedBatch {
    calls: Vec<ToolCall>,
    entry: u64,
    plan: RequestPlan,
    warmer: Option<PromptCacheWarmer>,
    result_bytes: Option<usize>,
    never_dispatched: BTreeSet<String>,
}

impl OrderedBatch {
    pub fn new(
        calls: Vec<ToolCall>,
        entry: u64,
        plan: RequestPlan,
        policy: Option<PromptCacheWarmingPolicy>,
        usage: ion_ai::Usage,
        started: MonotonicTime,
        result_bytes: Option<usize>,
    ) -> Self {
        let warmer = policy.and_then(|policy| PromptCacheWarmer::new(policy, usage, started));
        Self {
            result_bytes,
            never_dispatched: calls.iter().map(|call| call.id.clone()).collect(),
            calls,
            entry,
            plan,
            warmer,
        }
    }

    pub fn never_dispatched(&self) -> &BTreeSet<String> {
        &self.never_dispatched
    }

    pub async fn run<F>(
        &mut self,
        agent: &Agent,
        io: &crate::SessionIo,
        turn: u64,
        instructions: &str,
        stop: &CancellationToken,
        observe: &mut F,
    ) -> Result<(), AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        let session = io.session();
        let clock = agent.clock.as_ref();
        let catalog = self.plan.catalog();
        let route_budget = agent.limits.model_tool_output_budget();
        let mut remaining_bytes = self.result_bytes;
        let mut activate_tools: Vec<ion_ai::ToolSpec> = Vec::new();
        for (index, call) in self.calls.iter().enumerate() {
            if stop.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            let activity = catalog.activity(call);
            let occurrence = crate::ToolOccurrence {
                assistant_entry: self.entry,
                ordinal: index,
            };
            let (invocation, gateway) = crate::ToolInvocation::admitted(
                call,
                stop.clone(),
                session.id(),
                turn,
                occurrence,
                None,
                self.plan.reasoning(),
            );
            let (progress, preview) = tokio::sync::watch::channel(Default::default());
            let slots = self.calls.len() - index;
            let output_budget = remaining_bytes
                .and_then(|bytes| {
                    result_frame_bytes(call)
                        .ok()
                        .map(|frame| (bytes / slots).saturating_sub(frame))
                })
                .map_or(route_budget, |share| route_budget.min(share));
            let invocation = invocation
                .with_output_progress(progress)
                .with_model_output_budget(output_budget)
                .with_model_messages(&self.plan.request().messages)
                .with_artifact_sink(session.artifact_sink());
            let tool = Box::pin(async {
                if stop.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let dispatch = catalog.execute_model_call(invocation).await;
                if !matches!(dispatch, ToolDispatch::Rejected(_)) {
                    observe(AgentEvent::ToolStarted {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        activity: activity.clone(),
                    });
                    // The observer can cancel the Turn (including on panic).
                    // Every route is still cold before this dispatch boundary.
                    if stop.is_cancelled() {
                        return Ok(ToolExecution::NotDispatched {
                            reason: "stopped before tool dispatch".into(),
                        });
                    }
                    self.never_dispatched.remove(&call.id);
                }
                match dispatch {
                    ToolDispatch::History => Ok(ToolExecution::output(
                        crate::session::history::execute(session, call, occurrence, stop.clone())
                            .await,
                    )),
                    ToolDispatch::Composition(runtime, limits) => crate::code_gateway::run(
                        clock,
                        runtime,
                        limits,
                        session,
                        turn,
                        catalog,
                        call,
                        occurrence,
                        self.plan.reasoning(),
                        &self.plan.request().messages,
                        stop,
                        observe,
                    )
                    .await
                    .map(ToolExecution::output),
                    ToolDispatch::Execution(execution) => Ok(observe_execution(
                        clock, execution, preview, occurrence, None, observe,
                    )
                    .await),
                    ToolDispatch::Rejected(reason) => Ok(ToolExecution::NotDispatched { reason }),
                }
            });
            let tool = Box::pin(async { gateway.run(clock, session, stop, tool).await? });
            let execution = execute_with_cache_warming(
                agent,
                io,
                turn,
                self.plan.request(),
                tool,
                stop,
                &mut self.warmer,
            )
            .await?;
            let (outcome, activated) = match execution {
                ToolExecution::NotDispatched { reason } => {
                    (crate::ToolOutcome::NotDispatched { reason }, Vec::new())
                }
                ToolExecution::Observed {
                    output,
                    model_output,
                    activate,
                } => {
                    let projection = output.model_projection(agent.limits, model_output)?;
                    (
                        crate::ToolOutcome::Observed { output, projection },
                        activate,
                    )
                }
            };
            let changed = !activated.is_empty();
            for spec in activated {
                if let Some(previous) = activate_tools
                    .iter_mut()
                    .find(|previous| previous.name == spec.name)
                {
                    *previous = spec;
                } else {
                    activate_tools.push(spec);
                }
            }
            let next_context = changed.then(|| ModelContextSnapshot {
                instructions: instructions.into(),
                tools: catalog.context_after_discovery(&activate_tools),
            });
            let settlement = crate::ToolSettlement {
                call_id: call.id.clone(),
                name: call.name.clone(),
                outcome: outcome.clone(),
            };
            let next_remaining = remaining_bytes.filter(|_| slots > 1).and_then(|bytes| {
                // Price the same model message that the journal will expose.
                // Use the largest possible entry coordinate for a retrieval note.
                framed_message_bytes(&settlement.message(u64::MAX, false))
                    .ok()
                    .map(|cost| bytes.saturating_sub(cost))
            });
            io.run(move |session| {
                session.record_tool_settlement_with_context(
                    turn,
                    occurrence,
                    settlement,
                    next_context,
                )
            })
            .await?;
            remaining_bytes = next_remaining;
            self.never_dispatched.remove(&call.id);
            observe(AgentEvent::ToolFinished {
                call_id: call.id.clone(),
                name: call.name.clone(),
                activity,
                outcome,
            });
        }
        Ok(())
    }
}

// Deliver the first preview promptly and coalesce subsequent updates. Always
// continue polling execution while throttled, and prefer the final result.
pub(crate) async fn observe_execution<T>(
    clock: &dyn Clock,
    execution: impl Future<Output = T>,
    mut progress: tokio::sync::watch::Receiver<crate::ToolOutputPreview>,
    occurrence: crate::ToolOccurrence,
    child: Option<usize>,
    observe: &mut (impl FnMut(AgentEvent) + Send),
) -> T {
    tokio::pin!(execution);
    loop {
        tokio::select! {
            biased;
            result = &mut execution => return result,
            change = progress.changed() => {
                if change.is_err() {
                    return execution.await;
                }
            }
        }
        let preview = progress.borrow_and_update().clone();
        observe(AgentEvent::ToolOutputProgress {
            occurrence,
            child,
            preview,
        });
        tokio::select! {
            biased;
            result = &mut execution => return result,
            () = sleep(clock, std::time::Duration::from_millis(50)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MonotonicTime, OutputStream, ToolOutputPreview, clock::test_clock::FakeClock};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot, watch};

    #[tokio::test]
    async fn preview_throttle_uses_host_time_and_releases_its_wait_on_completion() {
        let clock = FakeClock::default();
        let (output, progress) = watch::channel(ToolOutputPreview::default());
        let (previews, mut observed) = mpsc::unbounded_channel();
        let (finish, completed) = oneshot::channel();
        let mut observe = |event| {
            if let AgentEvent::ToolOutputProgress { preview, .. } = event {
                previews.send(preview).unwrap();
            }
        };
        let execution = observe_execution(
            &clock,
            async { completed.await.unwrap() },
            progress,
            crate::ToolOccurrence {
                assistant_entry: 1,
                ordinal: 0,
            },
            None,
            &mut observe,
        );
        tokio::pin!(execution);

        output.send_modify(|preview| preview.append(OutputStream::Stdout, b"a"));
        assert!(futures_util::poll!(&mut execution).is_pending());
        assert_eq!(
            observed.try_recv().unwrap().bytes(OutputStream::Stdout),
            b"a"
        );
        assert_eq!(
            clock.next_sleep().await,
            MonotonicTime::from_elapsed(Duration::from_millis(50))
        );

        output.send_modify(|preview| preview.append(OutputStream::Stdout, b"b"));
        clock.advance(Duration::from_millis(49));
        assert!(futures_util::poll!(&mut execution).is_pending());
        assert!(observed.try_recv().is_err());
        clock.advance(Duration::from_millis(1));
        assert!(futures_util::poll!(&mut execution).is_pending());
        assert_eq!(
            observed.try_recv().unwrap().bytes(OutputStream::Stdout),
            b"ab"
        );
        assert_eq!(clock.pending_sleeps(), 1);
        finish
            .send(ToolExecution::NotDispatched {
                reason: "fixture".into(),
            })
            .unwrap();
        assert!(matches!(
            execution.await,
            ToolExecution::NotDispatched { .. }
        ));
        assert_eq!(clock.pending_sleeps(), 0);
    }
}
