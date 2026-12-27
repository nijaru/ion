use std::time::{Duration, Instant};

use super::TuiApp;
use crate::view::{
    Row,
    style::{ACCENT, DIM},
};

const STEP: Duration = Duration::from_millis(100);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Default)]
pub(super) struct Activity {
    start: Option<Instant>,
    tick: u128,
    pub agents: usize,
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

    fn row(&self, w: u16, limited: bool) -> Row {
        let mut row = Row::plain(
            SPINNER[(self.tick % SPINNER.len() as u128) as usize],
            ACCENT,
        );
        if limited && w >= 17 {
            row.push(" Preview limited", DIM);
        } else if w >= 15 {
            row.push(" Working", DIM);
            let seconds = self.tick * STEP.as_millis() / 1000;
            if seconds >= 5 && w >= 28 {
                row.push(&format!(" · {seconds}s"), DIM);
            }
        }
        if self.agents != 0 && w >= 38 {
            let unit = if self.agents == 1 { "agent" } else { "agents" };
            row.push(&format!(" · {} {unit}", self.agents), DIM);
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
            .map(|text| ("Steering: ", text))
            .chain(self.pending.previews())
    }

    pub(super) fn working(&self) -> bool {
        self.stopping() || self.compacting || (self.active.is_some() && !self.passive)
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
        (self.working() || self.activity.start.is_some()).then(|| {
            self.activity.row(
                w,
                live.preview_limited && !self.stopping() && !self.compacting,
            )
        })
    }
}
