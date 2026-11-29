//! Relay bounded child observations while the parent still waits for delegation.
use std::time::Duration;

use ion_core::{
    ChildRunPhase, ChildRunPreview, DelegationReceipt, DelegationTask, ToolInvocation,
    ToolOutputProgress,
};

use crate::{ChildActivity, ChildProgress};

pub(super) async fn delegate(
    invocation: &ToolInvocation<'_>,
    task: DelegationTask,
    progress: &ChildProgress,
    preview: Option<ToolOutputProgress>,
) -> Result<DelegationReceipt, String> {
    let joined = invocation.delegate(task);
    let Some(preview) = preview else {
        return joined.await;
    };
    tokio::pin!(joined);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            result = &mut joined => return result,
            _ = tick.tick() => {
                if let Some(snapshot) = progress.snapshot() {
                    let status = snapshot.status;
                    let run = status.request.id().parse().expect("managed run request UUID");
                    let phase = if status.stopping {
                        ChildRunPhase::Stopping
                    } else if let Some(tool) = status.current_tool {
                        ChildRunPhase::Tool(tool)
                    } else {
                        match status.activity {
                            Some(ChildActivity::Model) => ChildRunPhase::Model,
                            Some(ChildActivity::Thinking) => ChildRunPhase::Thinking,
                            Some(ChildActivity::Text) => ChildRunPhase::Responding,
                            _ => ChildRunPhase::Working,
                        }
                    };
                    preview.publish_child(ChildRunPreview {
                        run,
                        session: status.child_session,
                        elapsed_ms: status.elapsed_ms,
                        phase,
                        output: snapshot.provisional_output,
                    });
                }
            }
        }
    }
}
