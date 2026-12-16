use std::collections::VecDeque;

use ion_core::TurnId;

use super::{Action, Intent, TuiApp};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Idle,
    Queued,
    InFlight,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    Idle,
    Observed,
    Requested,
}

impl Action {
    pub(super) fn admits(&self) -> bool {
        matches!(
            self,
            Self::Resume
                | Self::Shell(_)
                | Self::Submit {
                    intent: Intent::Start | Intent::FollowUp,
                    ..
                }
        )
    }
}

impl TuiApp {
    pub fn next_action(&mut self) -> Option<Action> {
        let action = self.actions.pop_front().or_else(|| {
            if self.ready_follow_up() {
                self.follow_ups.pop_front().map(|text| Action::Submit {
                    intent: Intent::FollowUp,
                    text,
                })
            } else {
                None
            }
        })?;
        if action.admits() {
            self.starting = Admission::InFlight;
        } else if matches!(action, Action::Compact(_)) {
            self.manual_compact = Admission::InFlight;
        }
        Some(action)
    }

    pub(super) fn busy(&self) -> bool {
        self.stopping()
            || self.starting != Admission::Idle
            || self.active.is_some()
            || self.compacting
            || self.manual_compact != Admission::Idle
            || self.ready_follow_up()
    }

    pub(super) fn ready_follow_up(&self) -> bool {
        self.active.is_none()
            && self.starting == Admission::Idle
            && !self.compacting
            && self.manual_compact == Admission::Idle
            && !self.stopping()
            && !self.follow_ups.is_empty()
    }

    pub fn admitted(&mut self, turn: TurnId) {
        self.activate(turn);
        if self.starting == Admission::InFlight {
            self.starting = Admission::Idle;
            if self.active == Some(turn) && !self.stopping() {
                for text in self.pending_steers.drain(..).rev() {
                    self.actions.push_front(Action::Submit {
                        intent: Intent::Steer(turn),
                        text,
                    });
                }
            } else {
                self.defer_steers();
            }
        }
    }

    pub(super) fn stopping(&self) -> bool {
        self.stop != Stop::Idle
    }

    pub(super) fn queue_admission(&mut self, action: Action) {
        if self.starting == Admission::Idle && !self.stopping() {
            self.starting = Admission::Queued;
            self.actions.push_back(action);
        }
    }

    pub(super) fn queue_prompt(&mut self, text: String, follow_up: bool) {
        if self.operator
            || self.stopping()
            || (self.compacting && self.active.is_none())
            || self.manual_compact != Admission::Idle
            || (follow_up && (self.starting != Admission::Idle || self.active.is_some()))
        {
            self.follow_ups.push_back(text);
        } else if self.starting != Admission::Idle {
            self.pending_steers.push_back(text);
        } else if let Some(turn) = self.active {
            self.actions.push_back(Action::Submit {
                intent: Intent::Steer(turn),
                text,
            });
        } else if self.follow_ups.is_empty() {
            self.queue_admission(Action::Submit {
                intent: Intent::Start,
                text,
            });
        } else {
            self.follow_ups.push_back(text);
        }
    }

    pub(super) fn request_stop(&mut self) {
        if self.manual_compact == Admission::Queued {
            self.actions.retain(|a| !matches!(a, Action::Compact(_)));
            self.manual_compact = Admission::Idle;
            self.status = Some(self.cancelled_compaction().into());
        } else if self.manual_compact == Admission::InFlight {
            self.cancel_compact = true;
            self.status = Some("Cancelling compaction".into());
        } else if self.starting == Admission::Queued || self.ready_follow_up() {
            let action = self
                .actions
                .iter()
                .position(Action::admits)
                .and_then(|i| self.actions.remove(i));
            self.starting = Admission::Idle;
            match action {
                Some(Action::Resume) => {
                    self.recall_queue();
                    self.status = Some(Self::RECOVERY_CANCELLED.into());
                }
                Some(Action::Shell(text)) => {
                    self.operator = false;
                    self.recall_queue();
                    self.restore_shell(text, "Shell command not run");
                }
                other => {
                    if let Some(Action::Submit { text, .. }) = other {
                        self.pending_steers.push_front(text);
                    }
                    self.status = Some(self.restore_queue().into());
                }
            }
        } else if !self.stopping() {
            self.stop = Stop::Requested;
            if let Some(turn) = self.active {
                self.defer_unsent(turn);
            }
            self.actions.push_front(Action::Interrupt);
        }
    }

    pub(super) const RECOVERY_CANCELLED: &str = "Recovery cancelled; turn remains paused";

    pub(super) fn admission_failed(&mut self) {
        if self.starting == Admission::InFlight {
            self.starting = Admission::Idle;
            // Recovery failed, not the original command. Keep its kind and
            // return unsent input rather than sending it on a later retry.
            if self.passive {
                self.recall_queue();
                return;
            }
            self.operator = false;
            if !self.pending_steers.is_empty() {
                let text = self
                    .pending_steers
                    .drain(..)
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.composer.prepend(text);
                self.composer.protect_prompt();
                self.dismiss_complete();
            }
        }
    }

    pub(super) fn restore(&mut self, text: String, reason: &str) {
        let detail = if self.composer.text().is_empty() {
            self.composer.prepend(text);
            self.composer.protect_prompt();
            "Prompt restored"
        } else if let Err(text) = self.composer.remember_prompt(text) {
            self.composer.prepend(text);
            self.composer.protect_prompt();
            "Prompt restored above draft"
        } else {
            "Prompt saved in history (↑ to recall)"
        };
        self.status = Some(format!("{detail} · {reason}"));
        self.dismiss_complete();
    }

    pub(super) fn dequeue(&mut self) {
        if let Some(turn) = self.active {
            self.defer_unsent(turn);
        }
        self.status = Some(
            match self.recall_queue() {
                0 if self.transcript.queued_steers().len() != 0 => {
                    "Steering already accepted; only unsent prompts can be restored"
                }
                0 => "No queued prompts to restore",
                1 => "Queued prompt restored",
                _ => "Queued prompts restored",
            }
            .into(),
        );
    }

    pub(super) fn restore_queue(&mut self) -> &'static str {
        match self.recall_queue() {
            0 => "Stopped",
            1 => "Stopped — queued prompt restored",
            _ => "Stopped — queued prompts restored",
        }
    }

    pub(super) fn cancelled_compaction(&mut self) -> &'static str {
        match self.recall_queue() {
            0 => "Compaction cancelled",
            1 => "Compaction cancelled — queued prompt restored",
            _ => "Compaction cancelled — queued prompts restored",
        }
    }

    pub(super) fn save_switch_draft(&mut self) {
        let mut shell = None;
        self.actions.retain_mut(|action| match action {
            Action::Shell(text) => {
                shell = Some(std::mem::take(text));
                false
            }
            Action::Submit { text, .. } => {
                self.pending_steers.push_back(std::mem::take(text));
                false
            }
            _ => true,
        });
        let n = self.recall_queue();
        if let Some(text) = shell {
            self.restore_shell(text, "Shell command not run");
        } else if n > 0 {
            let noun = if n == 1 { "prompt" } else { "prompts" };
            self.status = Some(format!("Moved {n} queued {noun} to draft"));
        }
    }

    fn recall_queue(&mut self) -> usize {
        self.defer_steers();
        let n = self.follow_ups.len();
        if n != 0 {
            let text = self.follow_ups.drain(..).collect::<Vec<_>>().join("\n\n");
            self.composer.prepend(text);
            self.composer.protect_prompt();
            self.dismiss_complete();
        }
        n
    }

    pub(super) fn activate(&mut self, turn: TurnId) {
        if self.settled.is_none_or(|id| id.0 < turn.0) && self.active.is_none_or(|id| id.0 < turn.0)
        {
            if let Some(old) = self.active {
                self.settle(old);
            }
            self.active = Some(turn);
            self.activity = super::activity::Activity::default();
            self.scheduler.immediate();
        }
    }

    pub(super) fn settle(&mut self, turn: TurnId) {
        if self.settled.is_none_or(|id| id.0 < turn.0) {
            self.settled = Some(turn);
        }
        if self.active == Some(turn) {
            self.defer_unsent(turn);
            self.active = None;
            self.operator = false;
            self.passive = false;
            if self.stop == Stop::Observed {
                self.stop = Stop::Idle;
            }
            self.scheduler.immediate();
        }
    }

    fn defer_steers(&mut self) {
        for text in self.pending_steers.drain(..).rev() {
            self.follow_ups.push_front(text);
        }
    }

    fn defer_unsent(&mut self, turn: TurnId) {
        let mut steers = VecDeque::new();
        self.actions.retain_mut(|a| {
            if let Action::Submit {
                intent: Intent::Steer(id),
                text,
            } = a
                && *id == turn
            {
                steers.push_back(std::mem::take(text));
                return false;
            }
            true
        });
        steers.append(&mut self.follow_ups);
        self.follow_ups = steers;
    }
}
