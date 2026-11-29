//! A fresh inspection-only Session, with the exact coding binding parked until exit.
use super::*;

const INSTRUCTIONS: &str = "You are in read-only planning mode. Inspect and discuss the workspace, \
    but do not make changes or execute the plan. When ready, write a self-contained implementation \
    plan, with relevant paths, trade-offs and verification steps. The operator may edit and submit \
    your final text separately. No plan has been approved while you are in this Session.";

impl BindingSource {
    pub(super) fn start_planning(&self, stop: &CancellationToken) -> Result<BindingDelta> {
        let tools = self
            .runtime
            .planning_tools
            .clone()
            .map_err(anyhow::Error::msg)?;
        let _idle = self.session.reserve_idle()?;
        let reasoning = self.session.reasoning()?;
        let project = self.application.resources(self.session.cwd())?;
        let resources = Resources::new(format!("{}\n\n{INSTRUCTIONS}", project.instructions()));
        let mut runtime = ApplicationRuntime::new(Arc::new(self.runtime.agent.retool(tools)));
        runtime.billing = self.runtime.billing.clone();
        runtime.allow_file_attachments = self.runtime.allow_file_attachments;
        check_stop(stop)?;
        // Keep passive evidence outside ordinary resume/continue discovery.
        let path = self.catalog.new_plan_path()?;
        let session = Arc::new(Session::create(path, self.session.cwd())?);
        runtime.agent.select_reasoning(&session, reasoning)?;
        runtime.agent.select_model(&session)?;
        Ok(BindingDelta {
            prepared: PreparedChange::EnterPlanning(
                session,
                PreparedBinding {
                    resources,
                    commands: CommandCatalog::default(),
                    runtime,
                },
            ),
            result: BindingResult::PlanningStarted,
        })
    }

    pub(super) fn leave_planning(
        &self,
        max_plan_bytes: Option<usize>,
        stop: &CancellationToken,
    ) -> Result<BindingDelta> {
        let _idle = self.session.reserve_idle()?;
        let result = match max_plan_bytes {
            Some(limit) => {
                let plan = self.session.latest_turn_answer()?.context(
                    "the latest planning turn has no completed text; ask for a final plan first",
                )?;
                ensure!(
                    plan.len() <= limit,
                    "plan is too long for the draft; ask for a shorter plan"
                );
                BindingResult::PlanAccepted { plan }
            }
            None => BindingResult::PlanningCancelled,
        };
        check_stop(stop)?;
        Ok(BindingDelta {
            prepared: PreparedChange::LeavePlanning,
            result,
        })
    }
}
