use std::time::{Duration, Instant};

use super::{
    TuiApp,
    turns::{Phase, Queued},
};
use crate::view::{
    Row,
    style::{ACCENT, DIM},
};

const STEP: Duration = Duration::from_millis(100);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Default)]
pub(super) struct Activity {
    start: Option<(Phase, Instant)>,
    tick: u128,
    pub agents: usize,
}

impl Activity {
    pub fn update(&mut self, now: Instant, phase: Phase) -> bool {
        if !phase.working() {
            return self.start.take().is_some();
        }
        if let Some((previous, start)) = self.start
            && previous == phase
        {
            let tick = now.saturating_duration_since(start).as_millis() / STEP.as_millis();
            return std::mem::replace(&mut self.tick, tick) != tick;
        }
        self.start = Some((phase, now));
        self.tick = 0;
        true
    }
}

impl<'a> Queued<'a> {
    pub(super) fn preview(self, width: u16) -> (&'static str, &'a str) {
        let compact = width <= 32;
        match self {
            Self::Steer(text) => ("Steer: ", text),
            Self::FollowUp(text) => (if compact { "Next: " } else { "Follow-up: " }, text),
        }
    }
}

impl TuiApp {
    pub(super) fn queue(&self) -> impl Iterator<Item = Queued<'_>> {
        self.session.pending.entries()
    }

    pub(super) fn queued(&self) -> usize {
        self.session.pending.len()
    }

    pub(super) fn activity_row(&self, w: u16) -> Option<Row> {
        let phase = self.phase();
        if !phase.working() {
            return None;
        }
        let live = self.session.transcript.live();
        if phase == Phase::Running
            && let Some(retry) = live.retry
        {
            use ion_ai::RetryReason;
            let reason = match retry.reason {
                RetryReason::ProviderBackoff => "Provider backoff",
                RetryReason::TruncatedStream => "Stream interrupted",
                RetryReason::Transport => "Transport error",
                RetryReason::ConnectionRefused => "Connection refused",
            };
            let status = format!(
                "Retrying {}/{} in {:?}",
                retry.number, retry.limit, retry.delay
            );
            let label = if reason.len() + 3 + status.len() <= usize::from(w) {
                format!("{reason} · {status}")
            } else {
                status
            };
            return Some(Row::plain(label, DIM).clipped(w));
        }
        let tick = self.session.activity.tick;
        let seconds = tick * STEP.as_millis() / 1000;
        let mut row = Row::plain(SPINNER[(tick % SPINNER.len() as u128) as usize], ACCENT);
        let label = match phase {
            Phase::Stopping => {
                let operation = match live.active_tools.as_slice() {
                    _ if self.session.compacting
                        || self.session.manual_compact
                            == super::turns::ManualCompact::Cancelling =>
                    {
                        "compaction"
                    }
                    [tool] => tool.label.split(':').next().unwrap_or_default(),
                    [] if self.session.operator => "bash",
                    [] => "",
                    _ => "tools",
                };
                let elapsed = format!(" · {seconds}s");
                row.push(" Stopping", DIM);
                if !operation.is_empty() && operation.len() + 11 + elapsed.len() <= usize::from(w) {
                    row.push(" ", DIM);
                    row.push(operation, DIM);
                }
                row.push(&elapsed, DIM);
                return Some(row.clipped(w));
            }
            Phase::Settling => " Finishing…",
            Phase::Compacting => " Compacting context",
            Phase::Queued => " Queued",
            Phase::Running if live.preview_limited() && w >= 17 => " Preview limited",
            Phase::Running if w >= 22 && !live.active_tools.is_empty() => {
                // A streamed call name is not execution. Peer labels can be
                // arbitrary targets rather than local tool names.
                match live.active_tools.as_slice() {
                    _ if self.session.snapshot.peer().is_some() => " Working",
                    [tool] if tool.occ.is_some() => match tool.label.split(':').next() {
                        Some("bash") => " Running Bash",
                        Some("read") => " Reading",
                        Some("edit") => " Editing",
                        Some("write") => " Writing",
                        _ => " Running tool",
                    },
                    tools if tools.iter().all(|tool| tool.occ.is_some()) => " Running tools",
                    _ => " Working",
                }
            }
            Phase::Running if w >= 15 => " Working",
            _ => "",
        };
        row.push(label, DIM);
        if seconds >= 5 && w >= 28 {
            row.push(&format!(" · {seconds}s"), DIM);
        }
        if phase == Phase::Compacting && w >= 46 {
            let hint = if self.session.manual_compact == super::turns::ManualCompact::Idle {
                " · Esc stops turn"
            } else {
                " · Esc cancels"
            };
            row.push(hint, DIM);
        }
        let agents = self.session.activity.agents;
        if agents != 0 && w >= 38 {
            let unit = if agents == 1 { "agent" } else { "agents" };
            row.push(&format!(" · {agents} {unit}"), DIM);
        }
        Some(row.clipped(w))
    }
}
