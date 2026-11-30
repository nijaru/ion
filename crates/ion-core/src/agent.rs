//! Bound agent configuration and admission into the shared Turn engine.
#[cfg(test)]
use crate::generation::generate_with_retry;
use ion_ai::{
    Content, Message, ModelRef, ModelService, ProviderError, ProviderErrorKind, Reasoning,
    ResponseTermination, Role,
};
#[cfg(test)]
use ion_ai::{
    GenerationControls, IncompleteReason, ModelExecution, ModelRequest, ModelResponse, ModelRoute,
    ModelRouteReason, ToolChoice,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

#[cfg(not(target_arch = "wasm32"))]
use crate::tool_set::ToolSource;
use crate::{
    Clock, RequestReceipt, SubmissionRequest,
    session::{Session, SessionError, StoredToolActivity, TurnAdmission, TurnEndReason},
    tool_set::{ToolActivity, ToolSet},
};

/// A durable receipt, with a new retained operation only for the first admission.
/// Reconciliation never restarts an accepted Turn, including unfinished work.
pub struct RequestSubmission {
    pub receipt: RequestReceipt,
    pub operation: Option<crate::Operation<String, AgentError>>,
}

fn contained_observer<F: FnMut(AgentEvent) + Send>(
    mut observe: F,
    stop: CancellationToken,
) -> (
    impl FnMut(AgentEvent) + Send,
    Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let failed = Arc::new(AtomicBool::new(false));
    let flag = failed.clone();
    (
        move |event| {
            if !flag.load(Ordering::Relaxed)
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(event)))
                    .is_err()
            {
                flag.store(true, Ordering::Relaxed);
                stop.cancel();
            }
        },
        failed,
    )
}

fn observation_result<T>(result: Result<T, AgentError>, failed: bool) -> Result<T, AgentError> {
    if !failed {
        return result;
    }
    match result {
        Ok(_) | Err(AgentError::Cancelled) => Err(AgentError::ObserverPanicked),
        Err(error) => Err(AgentError::ObserverSettlementFailed(Box::new(error))),
    }
}

fn user_text(prompt: String) -> Message {
    Message {
        role: Role::User,
        content: vec![Content::Text(prompt)],
        provider_replay: None,
    }
}

mod cache_warming;
pub use cache_warming::PromptCacheWarmingPolicy;
mod completion;
pub use completion::CompletionSubmission;
mod inbox;
pub use inbox::SteeringInbox;

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct AgentLimits {
    pub max_request_bytes: usize,
    pub max_output_tokens: u32,
    /// Total input and output token capacity, when known.
    pub context_window_tokens: Option<u32>,
    pub image_input: bool,
    pub prompt_cache_warming: Option<PromptCacheWarmingPolicy>,
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_request_bytes: 8 * 1024 * 1024,
            max_output_tokens: 16_384,
            context_window_tokens: None,
            image_input: false,
            prompt_cache_warming: None,
        }
    }
}

mod compaction;
mod recovery;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod summary_recovery_tests;
use recovery::{TurnOrigin, TurnStart};
pub(crate) mod effects;
mod request_cycle;
mod turn;

/// One agent loop bound to a logical model and its immutable host contract.
#[derive(Clone)]
pub struct Agent {
    service: Arc<dyn ModelService>,
    model: ModelRef,
    tools: Arc<ToolSet>,
    clock: Arc<dyn Clock>,
    limits: AgentLimits,
    recovery_scope: Option<crate::AuthorityScope>,
}

impl Agent {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        service: Arc<dyn ModelService>,
        tools: Arc<dyn ToolSource>,
        model: ModelRef,
    ) -> Self {
        Self::with_tool_set(service, Arc::new(ToolSet::new([tools])), model)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_tool_set(
        service: Arc<dyn ModelService>,
        tools: Arc<ToolSet>,
        model: ModelRef,
    ) -> Self {
        Self::with_tool_set_and_clock(
            service,
            tools,
            model,
            Arc::new(crate::TokioClock::default()),
        )
    }

    /// Bind the agent to the host clock used throughout each live Turn.
    pub fn with_tool_set_and_clock(
        service: Arc<dyn ModelService>,
        tools: Arc<ToolSet>,
        model: ModelRef,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            service,
            model,
            tools,
            clock,
            limits: AgentLimits::default(),
            recovery_scope: None,
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_limits(mut self, limits: AgentLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    pub fn limits(&self) -> AgentLimits {
        self.limits
    }

    /// Inspect the retained context with this agent's currently loaded tools and
    /// the exact instructions its host would supply. Uses normal request planning
    /// without admitting input, generating, refreshing tools or changing calibration.
    /// Call on the host's retained blocking I/O lane, not in a render loop.
    /// This estimate excludes drafts/uncommitted input and is not the budget of
    /// an in-flight request or a promise to issue without refresh/compaction.
    /// An active Turn may retain earlier instructions and a frozen loadout.
    pub fn context_report(
        &self,
        session: &Session,
        instructions: &str,
    ) -> Result<crate::ContextReport, AgentError> {
        self.report_context(
            session,
            instructions,
            session.context_report_basis(&self.model)?,
        )
    }

    /// Inspect committed Session accounting and the retained model context at
    /// the same revision. A planning error does not hide the usage report.
    /// Like `context_report`, call on a retained blocking I/O lane.
    pub fn session_report(
        &self,
        session: &Session,
        instructions: &str,
    ) -> Result<
        (
            crate::SessionUsageSnapshot,
            Result<crate::ContextReport, AgentError>,
        ),
        SessionError,
    > {
        let (usage, basis) = session.usage_and_context_report_basis(&self.model)?;
        let context = basis
            .map_err(AgentError::from)
            .and_then(|basis| self.report_context(session, instructions, basis));
        Ok((usage, context))
    }

    fn report_context(
        &self,
        session: &Session,
        instructions: &str,
        basis: crate::session::ContextReportBasis,
    ) -> Result<crate::ContextReport, AgentError> {
        crate::request::PreparedRequest::context_report(
            session,
            basis,
            &self.service,
            &self.tools,
            ion_ai::ModelRouteReason::UserRequest,
            self.request_settings(instructions),
        )
    }

    /// Validate a restored or prospective preference for both coding and summary
    /// requests. The service, not Core, owns wire/model-specific constraints.
    pub fn validate_reasoning(&self, reasoning: Reasoning) -> Result<(), AgentError> {
        for with_tools in [true, false] {
            self.service
                .validate_controls(&self.model, &self.limits.controls(reasoning, with_tools))?;
        }
        Ok(())
    }

    pub fn select_reasoning(
        &self,
        session: &Session,
        reasoning: Reasoning,
    ) -> Result<(), AgentError> {
        let guard = session.operations.try_lock().map_err(SessionError::from)?;
        self.validate_reasoning(reasoning)?;
        session.record_selection(&guard, self.model.clone(), Some(reasoning))?;
        Ok(())
    }

    /// Publish this agent's model only if the retained preference is supported.
    pub fn select_model(&self, session: &Session) -> Result<(), AgentError> {
        let guard = session.operations.try_lock().map_err(SessionError::from)?;
        self.validate_reasoning(session.reasoning()?)?;
        session.record_selection(&guard, self.model.clone(), None)?;
        Ok(())
    }

    /// Apply an explicit model switch, reporting any change to generation effort.
    /// A configured default takes precedence over the previous model's effort.
    pub fn switch_model(
        &self,
        session: &Session,
        preferred: Option<Reasoning>,
    ) -> Result<Option<Reasoning>, AgentError> {
        let guard = session.operations.try_lock().map_err(SessionError::from)?;
        let current = session.reasoning()?;
        let effective = self.fit_reasoning(preferred.unwrap_or(current))?;
        let adjusted = (current != effective).then_some(effective);
        session.record_selection(&guard, self.model.clone(), adjusted)?;
        Ok(adjusted)
    }

    /// Fit a preference to this route. Do not use this for explicit effort
    /// overrides or for restoring a saved Session.
    pub fn fit_reasoning(&self, current: Reasoning) -> Result<Reasoning, AgentError> {
        let levels = &Reasoning::NAMED_LEVELS;
        let unsupported = match self.validate_reasoning(current) {
            Ok(()) => return Ok(current),
            Err(AgentError::Provider(error)) if error.kind == ProviderErrorKind::Unsupported => {
                error
            }
            Err(error) => return Err(error),
        };
        // Pi prefers the next higher available named level, then the next lower.
        // A numeric budget has no position on this scale. ProviderDefault is an
        // omitted control, not an effort level or a promise to disable thinking.
        let (lower, higher) = levels
            .iter()
            .position(|level| *level == current)
            .map_or((&[][..], &[][..]), |index| {
                (&levels[..index], &levels[index + 1..])
            });
        for candidate in
            higher.iter().chain(lower.iter().rev()).copied().chain(
                (current != Reasoning::ProviderDefault).then_some(Reasoning::ProviderDefault),
            )
        {
            match self.validate_reasoning(candidate) {
                Ok(()) => return Ok(candidate),
                Err(AgentError::Provider(error))
                    if error.kind == ProviderErrorKind::Unsupported => {}
                Err(error) => return Err(error),
            }
        }
        Err(unsupported.into())
    }

    pub fn tool_catalog(&self) -> crate::tool_set::ToolCatalog {
        self.tools.snapshot()
    }

    pub fn session_tool_catalog(&self, session: &Session) -> crate::tool_set::ToolCatalog {
        self.tools
            .session_catalog(&[], session.tool_selection(), false)
    }

    pub fn tool_selection(&self) -> &crate::ToolSelection {
        self.tools.selection()
    }

    pub fn submit<F>(
        &self,
        session: Arc<Session>,
        prompt: String,
        instructions: String,
        stop: CancellationToken,
        observe: F,
    ) -> crate::Operation<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        if prompt.trim().is_empty() {
            return crate::Operation::ready(Err(AgentError::EmptyPrompt));
        }
        self.submit_message(session, user_text(prompt), instructions, stop, observe)
    }

    /// Submit ordered text and image parts through the same durable Turn loop.
    pub fn submit_message<F>(
        &self,
        session: Arc<Session>,
        input: Message,
        instructions: String,
        stop: CancellationToken,
        observe: F,
    ) -> crate::Operation<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        self.prepare_submission::<_, ()>(session, input, instructions, stop, None, observe)
    }

    /// Accept steering at model-step boundaries. Restore uncommitted inputs
    /// only after joining, not after requesting stop.
    pub fn submit_with_steering<F, M: Send + 'static>(
        &self,
        session: Arc<Session>,
        prompt: String,
        instructions: String,
        stop: CancellationToken,
        steering: Arc<SteeringInbox<M>>,
        observe: F,
    ) -> crate::Operation<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        if prompt.trim().is_empty() {
            return crate::Operation::ready(Err(AgentError::EmptyPrompt));
        }
        self.submit_message_with_steering(
            session,
            user_text(prompt),
            instructions,
            stop,
            steering,
            observe,
        )
    }

    pub fn submit_message_with_steering<F, M: Send + 'static>(
        &self,
        session: Arc<Session>,
        input: Message,
        instructions: String,
        stop: CancellationToken,
        steering: Arc<SteeringInbox<M>>,
        observe: F,
    ) -> crate::Operation<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        self.prepare_submission(session, input, instructions, stop, Some(steering), observe)
    }

    /// Accept a literal message with stable delivery correlation. Only the message
    /// defines conflicting reuse; redelivery cannot change the original binding.
    /// An accepted request reconciles even while another operation is active.
    /// Dropping the wait does not stop a reserved admission or its Turn. Use
    /// the returned operation, the parent cancellation token, or Session shutdown
    /// to stop execution; inspect the request key to reconcile a lost reply.
    pub async fn submit_request<F, M: Send + 'static>(
        &self,
        session: Arc<Session>,
        request: SubmissionRequest,
        instructions: String,
        stop: CancellationToken,
        steering: Option<Arc<SteeringInbox<M>>>,
        observe: F,
    ) -> Result<RequestSubmission, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        let stop = stop.child_token();
        let SubmissionRequest { key, input } = request;
        // Reconciliation is read-only and remains available after shutdown. Do
        // not let busy/closed admission or changed preflight hide a durable key.
        let reader = session.reader()?;
        if let Some(receipt) = reader.reconcile_request(&key, &input).await? {
            return Ok(RequestSubmission {
                receipt,
                operation: None,
            });
        }
        let admission = async {
            self.preflight_access(&stop).await?;
            let io = session.io()?;
            let agent = self.clone();
            let key = key.clone();
            let input = input.clone();
            let (receipt, operation) = session
                .operations
                .start_admitting(stop.clone(), async move {
                    let admission_agent = agent.clone();
                    let admission_stop = stop.clone();
                    let admission_instructions = instructions.clone();
                    let (receipt, start) = io
                        .run_with(move |session| -> Result<_, AgentError> {
                            if let Some(receipt) = session.reconcile_request(&key, &input)? {
                                return Ok((receipt, None));
                            }
                            admission_agent.validate_submission(
                                session,
                                &input,
                                &admission_stop,
                            )?;
                            let (binding, catalog) = admission_agent
                                .admission_binding(session, &admission_instructions)?;
                            let admission = session.admit_turn(
                                input,
                                admission_agent.model,
                                Some(key.clone()),
                                binding,
                            )?;
                            match admission {
                                TurnAdmission::Existing(receipt) => Ok((receipt, None)),
                                TurnAdmission::New {
                                    turn,
                                    entry,
                                    interrupted,
                                    input,
                                } => Ok((
                                    RequestReceipt {
                                        session: session.id(),
                                        key,
                                        turn,
                                        end: None,
                                    },
                                    Some(TurnStart {
                                        turn,
                                        interrupted,
                                        origin: TurnOrigin::User { entry, input },
                                        catalog,
                                    }),
                                )),
                            }
                        })
                        .await?;
                    // The storage task has joined. The same lane can now carry
                    // the accepted Turn, and nothing runs on the pre-commit path.
                    Ok((
                        receipt,
                        start.map(|start| async move {
                            let (mut observe, failed) = contained_observer(observe, stop.clone());
                            let result = agent
                                .run_admitted(
                                    io,
                                    start,
                                    instructions,
                                    stop,
                                    steering.as_ref(),
                                    &mut observe,
                                )
                                .await;
                            observation_result(
                                result,
                                failed.load(std::sync::atomic::Ordering::Relaxed),
                            )
                        }),
                    ))
                })
                .await?;
            Ok::<_, AgentError>(RequestSubmission { receipt, operation })
        }
        .await;
        match admission {
            Ok(submission) => Ok(submission),
            Err(error) => {
                if matches!(&error, AgentError::Session(error) if error.is_commit_uncertain()) {
                    return Err(error);
                }
                // A competing admission may commit before our reservation is
                // refused. Reconcile without taking custody of that operation.
                match reader.reconcile_request(&key, &input).await {
                    Ok(Some(receipt)) => Ok(RequestSubmission {
                        receipt,
                        operation: None,
                    }),
                    Err(SessionError::RequestConflict) => Err(SessionError::RequestConflict.into()),
                    // A secondary read failure must not hide the actual worker
                    // failure, especially an unknown task/effect outcome.
                    Ok(None) | Err(_) => Err(error),
                }
            }
        }
    }

    fn prepare_submission<F, M: Send + 'static>(
        &self,
        session: Arc<Session>,
        input: Message,
        instructions: String,
        stop: CancellationToken,
        steering: Option<Arc<SteeringInbox<M>>>,
        observe: F,
    ) -> crate::Operation<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        let input = match crate::InputBudget::default().prepare(input, (), self.limits) {
            Ok(input) => input,
            Err(error) => return crate::Operation::ready(Err(error)),
        };
        self.submit_prepared(session, input, instructions, stop, steering, observe)
    }

    /// Transfer once-owned input custody into the engine. Obtain its receipt
    /// before transfer to observe admission independently of events or this wait.
    pub fn submit_prepared<F, R: Send + 'static, M: Send + 'static>(
        &self,
        session: Arc<Session>,
        input: crate::PreparedInput<R>,
        instructions: String,
        stop: CancellationToken,
        steering: Option<Arc<SteeringInbox<M>>>,
        observe: F,
    ) -> crate::Operation<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        let stop = stop.child_token();
        let agent = self.clone();
        session.operations.start(stop.clone(), {
            let session = session.clone();
            async move {
                let (mut observe, failed) = contained_observer(observe, stop.clone());
                let result = agent
                    .submit_inner(
                        &session,
                        input,
                        instructions,
                        stop,
                        steering.as_ref(),
                        &mut observe,
                    )
                    .await;
                observation_result(result, failed.load(std::sync::atomic::Ordering::Relaxed))
            }
        })
    }

    async fn submit_inner<F, R: Send + 'static, M: Send + 'static>(
        &self,
        session: &Arc<Session>,
        input: crate::PreparedInput<R>,
        instructions: String,
        stop: CancellationToken,
        steering: Option<&Arc<SteeringInbox<M>>>,
        observe: &mut F,
    ) -> Result<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        self.preflight_access(&stop).await?;
        let io = session.io()?;
        let agent = self.clone();
        let admission_stop = stop.clone();
        let admission_instructions = instructions.clone();
        let start = io
            .run_with(move |session| {
                agent.validate_submission(session, input.message(), &admission_stop)?;
                let (binding, catalog) =
                    agent.admission_binding(session, &admission_instructions)?;
                input.begin();
                let admission =
                    session.admit_turn(input.message().clone(), agent.model, None, binding);
                let TurnAdmission::New {
                    turn,
                    entry,
                    interrupted,
                    input: message,
                } = (match admission {
                    Ok(admission) => admission,
                    Err(error) => {
                        if !error.is_commit_uncertain() {
                            input.not_committed();
                        }
                        return Err(AgentError::from(error));
                    }
                })
                else {
                    unreachable!("anonymous input cannot reconcile");
                };
                let (_, metadata, acknowledgement) = input.committed(crate::InputCommit {
                    session: session.id(),
                    turn,
                    entry,
                });
                drop(acknowledgement);
                drop(metadata);
                Ok(TurnStart {
                    turn,
                    interrupted,
                    origin: TurnOrigin::User {
                        entry,
                        input: message,
                    },
                    catalog,
                })
            })
            .await?;
        self.run_admitted(io, start, instructions, stop, steering, observe)
            .await
    }

    /// Validate access to the bound model before admission, without generation.
    /// A provider may require credential or account discovery I/O. This does
    /// not grant access for a later admission or dispatch.
    pub async fn preflight_access(&self, stop: &CancellationToken) -> Result<(), AgentError> {
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(AgentError::Cancelled),
            result = self.service.validate_access() => result.map_err(AgentError::from),
        }
    }

    fn validate_submission(
        &self,
        session: &Session,
        input: &Message,
        stop: &CancellationToken,
    ) -> Result<(), AgentError> {
        crate::input::validate_input(input, self.limits)?;
        self.validate_context(session, stop)
    }

    fn validate_context(
        &self,
        session: &Session,
        stop: &CancellationToken,
    ) -> Result<(), AgentError> {
        if stop.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        self.validate_reasoning(session.reasoning()?)?;
        if !self.limits.image_input && session.context_has_images()? {
            return Err(AgentError::ImagesUnsupported);
        }
        Ok(())
    }

    async fn run_admitted<F, M: Send + 'static>(
        &self,
        io: crate::SessionIo,
        start: TurnStart,
        instructions: String,
        stop: CancellationToken,
        steering: Option<&Arc<SteeringInbox<M>>>,
        observe: &mut F,
    ) -> Result<String, AgentError>
    where
        F: FnMut(AgentEvent) + Send,
    {
        turn::Turn {
            agent: self,
            io: &io,
            start,
            instructions,
            stop: &stop,
        }
        .run(steering, observe)
        .await
    }
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Continuation, not another input acceptance. History must be reconciled.
    TurnResumed {
        point: crate::RecoveryPoint,
    },
    /// Exact normalized human input, published only after admission commits.
    TurnAccepted {
        turn: u64,
        /// Durable global Session entry coordinate.
        entry: u64,
        input: Message,
    },
    /// A durable automated context offer, never a human input acceptance.
    CompletionCommitted {
        turn: u64,
        /// TurnStarted for a new automated Turn; Completion otherwise.
        entry: u64,
        notices: Vec<crate::CompletionNotice>,
        new_turn: bool,
    },
    TurnEnded {
        turn: u64,
        /// Global Session entry coordinate of the committed TurnEnded fact.
        entry: u64,
        reason: TurnEndReason,
    },
    /// Generated content without a human delta. Not call admission or an effect.
    ModelOutputObserved,
    /// Provisional text for the current response only.
    /// Consecutive text block identity within the current response, independent
    /// of thinking blocks. Deltas can update an earlier block.
    TextDelta {
        block: usize,
        text: String,
    },
    /// Provisional human thinking, sharing the current response's custody.
    ThinkingDelta {
        block: usize,
        text: String,
    },
    /// Published after the assistant's complete content and call metadata commit.
    AssistantCommitted {
        turn: u64,
        /// Durable global Session entry coordinate.
        entry: u64,
        content: Vec<Content>,
        tool_activities: Vec<StoredToolActivity>,
        termination: ResponseTermination,
    },
    /// Published after steering enters the Session, in durable order.
    SteeringCommitted {
        turn: u64,
        /// Durable global Session entry coordinate.
        entry: u64,
        input: Message,
    },
    ProviderRetry {
        attempt: usize,
        max_retries: usize,
        delay_ms: u64,
    },
    /// A pre-output summary capacity rejection is retried at a strictly smaller
    /// settled cut. Progress only: the existing context has not been replaced.
    ContextCompactionRetry {
        through_entry: u64,
        next_through_entry: u64,
    },
    ContextCompacted {
        through_entry: u64,
    },
    /// Optional output-room planning failed; the existing context is retained.
    /// Reason contains only a provider category or a static validation cause,
    /// never an untrusted provider error payload. Not a durable context change.
    ContextCompactionSkipped {
        reason: String,
    },
    ProviderReplayRebased,
    ProviderReplayNotice {
        action: String,
        reason: String,
        count: usize,
    },
    ResponseRestarted,
    ToolCatalogWarning(String),
    ToolStarted {
        call_id: String,
        name: String,
        arguments: Value,
        activity: ToolActivity,
    },
    /// Bounded live output; never part of Session or model context.
    ToolOutputProgress {
        occurrence: crate::ToolOccurrence,
        child: Option<usize>,
        preview: crate::ToolOutputPreview,
    },
    /// Published after the typed settlement is durable, including operation closure.
    ToolFinished {
        call_id: String,
        name: String,
        activity: ToolActivity,
        outcome: crate::ToolOutcome,
    },
    ChildToolAdmitted {
        parent_call_id: String,
        intent: crate::ChildIntent,
    },
    ChildToolStarted {
        parent: crate::ToolOccurrence,
        child: usize,
    },
    ChildToolFinished {
        parent: crate::ToolOccurrence,
        child: usize,
        outcome: crate::ChildOutcome,
    },
    InterruptedCalls(usize),
    Final(String),
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("prompt is empty")]
    EmptyPrompt,
    #[error("input is not a valid user message")]
    InvalidUserInput,
    #[error(
        "selected model route does not declare image input; choose an image-capable model or configure the custom route with --images"
    )]
    ImagesUnsupported,
    #[error("turn was cancelled")]
    Cancelled,
    #[error("operation observer panicked; started work has been joined")]
    ObserverPanicked,
    #[error("operation observer panicked; settlement also failed: {0}")]
    ObserverSettlementFailed(#[source] Box<AgentError>),
    #[error("pending input queue is full ({max_encoded_bytes} encoded bytes maximum)")]
    InputQueueFull { max_encoded_bytes: usize },
    #[error("input exceeds route message limit ({max_encoded_bytes} bytes)")]
    InputTooLarge { max_encoded_bytes: usize },
    #[error(
        "model input exceeds the context or request-size limit after available compaction; shorten the current input or, for a context-window limit, select a larger-context model"
    )]
    ContextTooLarge,
    /// The initial explicit-compaction preflight refused before any work.
    #[error("compaction access refused: {0}")]
    CompactionAccess(#[source] ProviderError),
    #[error("model returned an invalid context summary: {0}")]
    InvalidSummary(&'static str),
    #[error("model did not return a complete, nonempty assistant response")]
    IncompleteModelResponse,
    #[error("model output limit reached")]
    OutputLimitReached,
    #[error("model returned continuation material for another provider")]
    InvalidProviderReplay,
    #[error("provider reasoning prefix changed after replay reset or during tool continuation")]
    ReplayContextChanged,
    #[error("model returned an invalid or duplicate tool call")]
    InvalidToolCall,
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl crate::operation::OperationFailure for AgentError {
    fn expected_cancellation(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl From<crate::OperationError> for AgentError {
    fn from(error: crate::OperationError) -> Self {
        Self::Session(error.into())
    }
}

impl AgentError {
    fn end_reason(&self) -> TurnEndReason {
        match self {
            Self::Cancelled => TurnEndReason::Cancelled,
            Self::Provider(error) => TurnEndReason::Failed(format!("provider: {:?}", error.kind)),
            Self::ContextTooLarge => TurnEndReason::Failed("context_too_large".into()),
            Self::InvalidSummary(reason) => {
                TurnEndReason::Failed(format!("invalid_summary: {reason}"))
            }
            Self::IncompleteModelResponse => {
                TurnEndReason::Failed("incomplete_model_response".into())
            }
            Self::OutputLimitReached => TurnEndReason::Failed("output_limit_reached".into()),
            Self::InvalidProviderReplay => TurnEndReason::Failed("invalid_provider_replay".into()),
            Self::ReplayContextChanged => TurnEndReason::Failed("replay_context_changed".into()),
            Self::InvalidToolCall => TurnEndReason::Failed("invalid_tool_call".into()),
            Self::EmptyPrompt
            | Self::CompactionAccess(_)
            | Self::InvalidUserInput
            | Self::ImagesUnsupported
            | Self::InputQueueFull { .. }
            | Self::InputTooLarge { .. }
            | Self::ObserverPanicked
            | Self::ObserverSettlementFailed(_)
            | Self::Session(_)
            | Self::Json(_) => TurnEndReason::Failed("agent_error".into()),
        }
    }
}

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod tests;
