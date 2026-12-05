use std::time::{Duration, Instant};

use super::TuiApp;
use crate::{
    display::{clip, width},
    view::{
        Row,
        style::{ACCENT, DIM, THINK},
    },
};

const STEP: Duration = Duration::from_millis(100);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Default)]
pub(super) struct Activity {
    start: Option<Instant>,
    tick: u128,
}

impl Activity {
    pub fn update(&mut self, now: Instant, active: bool) -> bool {
        if !active {
            return self.start.take().is_some();
        }
        let Some(start) = self.start else {
            self.start = Some(now);
            self.tick = 0;
            return true;
        };
        let tick = now.saturating_duration_since(start).as_millis() / STEP.as_millis();
        std::mem::replace(&mut self.tick, tick) != tick
    }

    fn row(&self, label: &str, hint: &str, thinking: bool, queued: usize, w: u16) -> Row {
        let mut row = Row::plain(
            SPINNER[(self.tick % SPINNER.len() as u128) as usize],
            ACCENT,
        );
        let room = w.saturating_sub(2);
        if room == 0 {
            return row;
        }
        let time = format!("{}.{}s", self.tick / 10, self.tick % 10);
        let timer = if hint.is_empty() {
            time
        } else {
            format!("{time} · {hint}")
        };
        let full = format!("{label} ({timer})");
        let short = format!("{label} · {hint}");
        let fits = |s: &str| width(s, room) <= usize::from(room);
        let mut text = if fits(&full) {
            full
        } else if !hint.is_empty() && fits(&short) {
            short
        } else if !hint.is_empty() && room >= 5 {
            format!("{} Esc", clip(label, room - 4))
        } else {
            clip(label, room)
        };
        if queued != 0 {
            let queue = format!(" · {queued} queued");
            if fits(&format!("{text}{queue}")) {
                text.push_str(&queue);
            }
        }
        row.push(&format!(" {text}"), if thinking { THINK } else { DIM });
        row
    }
}

impl TuiApp {
    pub(super) fn queued(&self) -> usize {
        self.follow_ups.len() + self.pending_steers.len()
    }

    pub(super) fn activity_row(&self, w: u16) -> Option<Row> {
        let live = self.transcript.live();
        let tool = live.active_tools.first().map(|s| s.replacen(": ", " ", 1));
        let thinking =
            tool.is_none() && !self.thinking && !live.reasoning.is_empty() && live.text.is_empty();
        let (label, hint, thinking) = if self.stopping() {
            ("Stopping", "", false)
        } else if self.compacting {
            ("Compacting context", "Esc to cancel", false)
        } else if self.active.is_some() && !self.passive {
            (
                tool.as_deref()
                    .unwrap_or(if thinking { "Thinking" } else { "Working" }),
                "Esc to stop",
                thinking,
            )
        } else {
            return None;
        };
        Some(self.activity.row(label, hint, thinking, self.queued(), w))
    }
}
