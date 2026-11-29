//! Continuation enters the same retained operation and Turn sequencer as new work.
use super::*;
use crate::{
    AuthorityScope, RecoveryBinding, RecoveryPoint, ToolCatalog, request::RequestSettings,
};

pub(super) struct TurnStart {
    pub turn: u64,
    pub interrupted: usize,
    pub origin: TurnOrigin,
    pub catalog: Option<ToolCatalog>,
}

pub(super) enum TurnOrigin {
    User {
        entry: u64,
        input: Message,
    },
    Resumed {
        point: RecoveryPoint,
    },
    Automated {
        entry: u64,
        notices: Vec<crate::CompletionNotice>,
    },
}

impl Agent {
    /// Opt in to explicit continuation. The application attests that this versioned
    /// reference identifies the actual principal, environment, routes and grants.
    /// Never use a model/tool name or secret as a substitute. Callable declarations,
    /// instructions and controls remain pinned for each admitted Turn. Prepare
    /// dynamic sources first; their refresh takes effect on a subsequent Turn.
    pub fn with_recovery_scope(mut self, authority: AuthorityScope) -> Self {
        self.recovery_scope = Some(authority);
        self
    }

    /// The trusted application assertion this Agent uses for explicit continuation.
    pub fn recovery_authority(&self) -> Option<&AuthorityScope> {
        self.recovery_scope.as_ref()
    }

    pub(super) fn request_settings<'a>(&'a self, instructions: &'a str) -> RequestSettings<'a> {
        RequestSettings {
            model: &self.model,
            instructions,
            limits: self.limits,
            authority: self.recovery_scope.as_ref(),
        }
    }

    pub(super) fn admission_binding(
        &self,
        session: &Session,
        instructions: &str,
    ) -> Result<(Option<RecoveryBinding>, Option<ToolCatalog>), AgentError> {
        let Some(_) = self.recovery_scope else {
            return Ok((None, None));
        };
        let previous = session.model_context()?;
        let catalog = self.tools.session_catalog(
            previous
                .as_ref()
                .map_or(&[], |context| context.tools.as_slice()),
            session.tool_selection(),
            false,
        );
        let binding = self
            .request_settings(instructions)
            .binding(session, &catalog)?;
        Ok((binding, Some(catalog)))
    }

    /// Explicitly continue an unfinished Turn from one exact committed checkpoint.
    /// Missing observations become Unknown; no old call or guest is replayed.
    /// Retrying this checkpoint is stale, not another execution authorization.
    /// Losing the admission reply does not stop the reserved continuation.
    pub async fn resume_turn<F, M: Send + 'static>(
        &self,
        session: Arc<Session>,
        expected: RecoveryPoint,
        instructions: String,
        stop: CancellationToken,
        steering: Option<Arc<SteeringInbox<M>>>,
        observe: F,
    ) -> Result<(RecoveryPoint, crate::Operation<String, AgentError>), AgentError>
    where
        F: FnMut(AgentEvent) + Send + 'static,
    {
        let stop = stop.child_token();
        self.preflight_access(&stop).await?;
        let io = session.io()?;
        let agent = self.clone();
        let (point, operation) = session
            .operations
            .start_admitting(stop.clone(), async move {
                let admission_agent = agent.clone();
                let admission_stop = stop.clone();
                let admission_instructions = instructions.clone();
                let (point, start) = io
                    .run_with(move |session| -> Result<_, AgentError> {
                        admission_agent.validate_context(session, &admission_stop)?;
                        if session.model_preference()?.as_ref() != Some(&admission_agent.model) {
                            return Err(SessionError::RecoveryAuthorityChanged.into());
                        }
                        admission_agent.service.validate_controls(
                            &admission_agent.model,
                            &admission_agent.limits.controls(session.reasoning()?, true),
                        )?;
                        let (binding, catalog) =
                            admission_agent.admission_binding(session, &admission_instructions)?;
                        let binding = binding.ok_or(SessionError::RecoveryAuthorityChanged)?;
                        let (point, interrupted) = session.resume_turn(expected, &binding)?;
                        Ok((
                            point,
                            TurnStart {
                                turn: point.turn,
                                interrupted,
                                origin: TurnOrigin::Resumed { point },
                                catalog,
                            },
                        ))
                    })
                    .await?;
                Ok((
                    point,
                    Some(async move {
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
        Ok((
            point,
            operation.expect("continuation always retains an operation"),
        ))
    }
}
