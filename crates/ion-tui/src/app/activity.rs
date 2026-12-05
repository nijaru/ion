use std::time::{Duration, Instant};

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

    pub fn row(&self, label: &str, hint: &str, thinking: bool, queued: usize, w: u16) -> Row {
        let mut row = Row::plain(
            SPINNER[(self.tick % SPINNER.len() as u128) as usize],
            ACCENT,
        );
        let seconds = self.tick / 10;
        let tenths = self.tick % 10;
        let time = format!(" · {seconds}.{tenths}s");
        let queue = if queued == 0 {
            String::new()
        } else {
            format!(" · {queued} queued")
        };
        let room = usize::from(w).saturating_sub(2 + width(&time, w) + width(&queue, w));
        let hint_len = width(hint, w);
        let hint = if room.saturating_sub(hint_len) >= 8 {
            hint
        } else {
            ""
        };
        let label = clip(label, room.saturating_sub(width(hint, w)) as u16);
        row.push(
            &format!(" {label}{time}{hint}{queue}"),
            if thinking { THINK } else { DIM },
        );
        row
    }
}
