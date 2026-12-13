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
        let secs = self.tick / 10;
        let time = if secs < 60 {
            format!("{secs}.{}s", self.tick % 10)
        } else {
            format!("{}m{}s", secs / 60, secs % 60)
        };
        let timer = if hint.is_empty() {
            time
        } else {
            format!("{time} · {hint}")
        };
        let full = format!("{label} ({timer})");
        let fits = |s: &str| width(s, room) <= usize::from(room);
        let short = (!hint.is_empty()).then(|| format!("{label} · {hint}"));
        let bare = if hint.is_empty() {
            label.to_owned()
        } else {
            format!("{label} Esc")
        };
        let variants = [Some(full), short, Some(bare)];
        let with_queue = (queued != 0).then(|| format!(" · {queued} queued"));
        let text = with_queue
            .and_then(|queue| {
                variants
                    .iter()
                    .flatten()
                    .map(|s| format!("{s}{queue}"))
                    .find(|s| fits(s))
            })
            .or_else(|| variants.into_iter().flatten().find(|s| fits(s)))
            .unwrap_or_else(|| {
                if !hint.is_empty() && room >= 5 {
                    format!("{} Esc", clip(label, room - 4))
                } else {
                    clip(label, room)
                }
            });
        row.push(&format!(" {text}"), if thinking { THINK } else { DIM });
        row
    }
}

impl TuiApp {
    fn steers(&self) -> impl Iterator<Item = &String> {
        self.actions.iter().filter_map(|a| match a {
            super::Action::Submit {
                intent: super::Intent::Steer(_),
                text,
            } => Some(text),
            _ => None,
        })
    }

    pub(super) fn queued(&self) -> usize {
        self.follow_ups.len() + self.pending_steers.len() + self.steers().count()
    }

    pub(super) fn previews(&self) -> impl Iterator<Item = (&'static str, &String)> {
        self.steers()
            .chain(&self.pending_steers)
            .map(|s| ("Steer", s))
            .chain(self.follow_ups.iter().map(|s| ("Follow-up", s)))
    }

    pub(super) fn activity_row(&self, w: u16) -> Option<Row> {
        let live = self.transcript.live();
        let thinking = live.active_tools.is_empty()
            && !self.thinking
            && !live.reasoning.is_empty()
            && live.text.is_empty();
        let (label, hint, thinking) = if self.stopping() {
            ("Stopping", "", false)
        } else if self.compacting {
            ("Compacting context", "Esc to cancel", false)
        } else if self.active.is_some() && !self.passive {
            (
                if self.operator {
                    "Running shell"
                } else if thinking {
                    "Thinking"
                } else {
                    "Working"
                },
                "Esc to stop",
                thinking,
            )
        } else {
            return None;
        };
        Some(self.activity.row(label, hint, thinking, self.queued(), w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_timer_rolls_over_at_one_minute() {
        let start = Instant::now();
        let mut a = Activity::default();
        a.update(start, true);
        for (ms, expected) in [(59_900, "59.9s"), (60_000, "1m0s"), (90_000, "1m30s")] {
            a.update(start + Duration::from_millis(ms), true);
            let row = a.row("Working", "Esc to stop", false, 0, 80);
            assert!(row.text().contains(&format!("({expected} · Esc to stop)")));
        }
    }
}
