use std::time::{Duration, Instant};

use super::TuiApp;
use crate::view::{
    Row,
    style::{ACCENT, DIM, THINK},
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

    fn row(&self, thinking: bool, w: u16) -> Row {
        let mut row = Row::plain(
            SPINNER[(self.tick % SPINNER.len() as u128) as usize],
            ACCENT,
        );
        if w >= 15 {
            let (label, style) = if thinking {
                (" Thinking", THINK)
            } else {
                (" Working", DIM)
            };
            row.push(label, style);
        }
        row
    }
}

impl TuiApp {
    pub(super) fn queued(&self) -> usize {
        self.transcript.queued_steers().len() + self.pending.len()
    }

    pub(super) fn previews(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let admitted = self.transcript.queued_steers().map(|msg| {
            msg.parts
                .iter()
                .filter_map(ion_ai::ContentPart::text)
                .find(|s| !s.is_empty())
                .unwrap_or("[attachment]")
        });
        admitted
            .map(|s| ("Steer", s))
            .chain(self.pending.previews())
    }

    pub(super) fn activity_row(&self, w: u16) -> Option<Row> {
        let live = self.transcript.live();
        if let Some(retry) = live.retry
            && self.active.is_some()
            && !self.passive
            && !self.stopping()
            && !self.compacting
        {
            let reason = if retry.refused {
                "Connection refused · "
            } else {
                ""
            };
            return Some(
                Row::plain(
                    format!("{reason}Retrying {}/{}", retry.number, retry.limit),
                    DIM,
                )
                .clipped(w),
            );
        }
        let thinking = live.active_tools.is_empty()
            && !self.thinking
            && !live.reasoning.is_empty()
            && live.text.is_empty();
        (self.compacting || self.stopping() || self.active.is_some() && !self.passive).then(|| {
            self.activity
                .row(thinking && !self.compacting && !self.stopping(), w)
        })
    }
}
