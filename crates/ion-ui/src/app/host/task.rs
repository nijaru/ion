use super::TuiHost;
use ion_agent::{CloseMode, Compaction, Run, Session};

/// A session and its host resources. Close the actor before retiring its tools.
#[must_use]
pub struct Task<H> {
    pub session: Session,
    pub host: H,
    pub notice: Option<String>,
    pub(in crate::app) waits: Waits,
}

#[derive(Default)]
pub(in crate::app) struct Waits {
    pub run: Option<Run>,
    pub compact: Option<Compaction>,
}

impl<H: TuiHost> Task<H> {
    pub fn new(session: Session, host: H) -> Self {
        Self {
            session,
            host,
            notice: None,
            waits: Waits::default(),
        }
    }

    pub async fn close(self, mode: CloseMode) -> std::io::Result<()> {
        let mut errors = Vec::new();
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
        if let Some(job) = self.waits.compact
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
            Err(std::io::Error::other(errors.join("; ")))
        }
    }
}
