use super::TuiHost;
use ion_agent::{CloseMode, Compaction, Run, Session};
use uuid::Uuid;

/// A live owner, independent of terminal subscriptions, reads and drafts.
/// Even an idle actor can own commands, a writer lease and MCP processes.
#[must_use]
pub struct Task<H> {
    pub session: Session,
    pub host: H,
    pub(in crate::app) id: Uuid,
    pub(in crate::app) waits: Waits,
}

#[derive(Default)]
pub(in crate::app) struct Waits {
    pub run: Option<Run>,
    pub compact: Option<Compaction>,
    pub cancelling: bool,
}

impl<H: TuiHost> Task<H> {
    pub fn new(session: Session, host: H) -> Self {
        Self {
            session,
            host,
            id: Uuid::now_v7(),
            waits: Waits::default(),
        }
    }

    pub(in crate::app) async fn close(mut self, mode: CloseMode) -> Result<(), String> {
        let mut errors = Vec::new();
        let label = format!(
            "{} ({})",
            self.session.id().0,
            self.session
                .history_path()
                .map_or_else(|| "memory".into(), |p| p.display().to_string())
        );
        match self.session.close_with(mode).await {
            Ok(report) => errors.extend(report.cleanup_errors),
            Err(err) => errors.push(err.to_string()),
        }
        if let Some(run) = self.waits.run {
            match run.wait().await {
                Err(err) => errors.push(err.to_string()),
                Ok(summary) => {
                    if let ion_session::TurnOutcome::Failed(reason) = summary.outcome {
                        errors.push(reason);
                    }
                }
            }
        }
        if let Some(job) = &mut self.waits.compact
            && let Err(err) = job.wait().await
        {
            errors.push(err.to_string());
        }
        if let Err(err) = self.host.close_resources().await {
            errors.push(err);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("{label}: {}", errors.join("; ")))
        }
    }
}

/// One terminal's in-process owners. Never evict a task on a view change.
pub struct Tasks<H> {
    pub(in crate::app) current: Task<H>,
    pub(in crate::app) parked: Vec<Task<H>>,
}

impl<H: TuiHost> Tasks<H> {
    pub fn new(session: Session, host: H) -> Self {
        Self {
            current: Task::new(session, host),
            parked: Vec::new(),
        }
    }

    pub fn current(&self) -> &Task<H> {
        &self.current
    }

    pub async fn close(self, mode: CloseMode) -> std::io::Result<()> {
        // Cut off admission everywhere before waiting for any one cleanup.
        let mut tasks = self.parked;
        tasks.push(self.current);
        for task in &tasks {
            task.session.request_close(mode);
        }
        let results =
            futures_util::future::join_all(tasks.into_iter().map(|task| task.close(mode))).await;
        let errors = results
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(std::io::Error::other(errors.join("\n")))
        }
    }
}
