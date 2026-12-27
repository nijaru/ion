use std::collections::VecDeque;

use ion_agent::{RuntimeError, SessionClient, SteeringDraft};
use ion_session::{JournalError, TurnId};

use super::{Action, Intent, TuiApp};

#[derive(Default, PartialEq, Eq)]
pub(super) enum ManualCompact {
    #[default]
    Idle,
    Queued(Option<String>),
    InFlight,
    Cancelling,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    Idle,
    Observed,
    Requested,
}

impl Action {
    pub(super) fn sends_line(&self) -> bool {
        matches!(self, Self::Interact { input: Some(line), .. } if !line.is_empty())
    }

    fn holds_draft(&self) -> bool {
        // Once navigation has been requested, buffered edits belong after
        // the switch, even if it must wait for an admission or interrupt.
        self.sends_line()
            || matches!(
                self,
                Self::SendImage
                    | Self::New
                    | Self::Switch(_)
                    | Self::Tree(_)
                    | Self::Fork(_)
                    | Self::CloneSession
            )
    }

    pub(super) fn admits(&self) -> bool {
        matches!(
            self,
            Self::Resume
                | Self::SendImage
                | Self::Interact { .. }
                | Self::Shell(_)
                | Self::Submit { .. }
        )
    }
}

// Steers entered before a start receipt have no turn yet. Once offered,
// only the ticket decides whether the editor still owns the prompt.
#[derive(Default)]
pub(super) struct Pending {
    start: Admission,
    pub(super) skill: super::skill::Submit,
    offered: VecDeque<(SteeringDraft, Prompt)>,
    steers: VecDeque<Prompt>,
    follow_ups: VecDeque<Prompt>,
    // Only one start can be outstanding in the terminal driver.
    pub(super) invocation: Option<String>,
    withdrawn: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Delivery {
    Start,
    Steer,
    FollowUp,
}

pub(super) enum Queued<'a> {
    Steer(&'a str),
    FollowUp(&'a str),
}

struct Prompt {
    text: String,
    invocation: Option<String>,
}

impl Prompt {
    fn preview(&self) -> &str {
        self.invocation.as_deref().unwrap_or(&self.text)
    }

    fn submit(self, intent: Intent, pending: &mut Pending) -> Action {
        pending.invocation = self.invocation;
        pending.withdrawn = false;
        Action::Submit {
            intent,
            text: self.text,
        }
    }
}

#[derive(Default)]
enum Admission {
    #[default]
    Idle,
    Queued(Start),
    InFlight {
        holds_draft: bool,
    },
}

enum Start {
    Prompt(Prompt),
    Shell(String),
    Resume,
}

impl Pending {
    pub(super) fn starting(&self) -> bool {
        !matches!(self.start, Admission::Idle)
    }

    pub(super) fn in_flight(&self) -> bool {
        matches!(self.start, Admission::InFlight { .. })
    }

    pub(super) fn len(&self) -> usize {
        self.entries().count()
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = Queued<'_>> {
        self.offered
            .iter()
            .filter(|(ticket, _)| ticket.pending())
            .map(|(_, prompt)| prompt)
            .chain(&self.steers)
            .map(|s| Queued::Steer(s.preview()))
            .chain(
                self.follow_ups
                    .iter()
                    .map(|s| Queued::FollowUp(s.preview())),
            )
    }

    fn withdraw_steers(&mut self) {
        // The actor claims from the front. Take the suffix from the back;
        // a lost race leaves only receipts, never another editable copy.
        while let Some((_, prompt)) = self.offered.pop_back_if(|(ticket, _)| ticket.withdraw()) {
            self.steers.push_front(prompt);
        }
    }

    fn defer_steers(&mut self) {
        self.withdraw_steers();
        // An expansion in progress belongs to the same turn as queued steers.
        self.skill.defer_steer();
        while let Some(text) = self.steers.pop_back() {
            self.follow_ups.push_front(text);
        }
    }

    fn take_start(&mut self) -> Option<Start> {
        match std::mem::take(&mut self.start) {
            Admission::Queued(start) => Some(start),
            other => {
                self.start = other;
                None
            }
        }
    }
}

impl TuiApp {
    pub(super) fn holds_draft(&self) -> bool {
        matches!(
            self.pending.start,
            Admission::InFlight { holds_draft: true }
        ) || self.actions.front().is_some_and(Action::holds_draft)
    }

    /// Poll commands and new turns. Running-turn drafts are offered separately
    /// through [`Self::sync_steering`], never dispatched as new commands.
    pub fn next_action(&mut self) -> Option<Action> {
        self.dispatch(true)
    }

    /// Offer drafts only after the target turn is known. Poll receipts
    /// independently of observer lag and of the next start/stop command.
    pub fn sync_steering(&mut self, session: &SessionClient) -> Result<(), RuntimeError> {
        while let Some((ticket, _)) = self.pending.offered.front_mut()
            && let Some(result) = ticket.try_result()
            && let Some((_, prompt)) = self.pending.offered.pop_front()
        {
            self.steering_result(prompt, result)?;
            self.scheduler.immediate();
        }
        if let Some(turn) = self.active
            && !self.pending.starting()
            && !self.stopping()
            && !self.passive
        {
            for prompt in self.pending.steers.drain(..) {
                let ticket = session.queue_steer(
                    turn,
                    ion_ai::Message {
                        role: ion_ai::Role::User,
                        parts: vec![ion_ai::ContentPart::Text(prompt.text.clone())],
                    },
                );
                self.pending.offered.push_back((ticket, prompt));
            }
        }
        Ok(())
    }

    fn steering_result(
        &mut self,
        prompt: Prompt,
        result: Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        match result {
            Ok(()) => match prompt.invocation {
                Some(command) => self.remember_input(command, false),
                None => self.remember_input(prompt.text, true),
            },
            Err(
                err @ (RuntimeError::Machine(_)
                | RuntimeError::PassiveTurn(_)
                | RuntimeError::Journal(JournalError::Busy(_))
                | RuntimeError::Compacting
                | RuntimeError::AdmissionCancelled
                | RuntimeError::InvalidConfig(_)),
            ) => {
                self.restore_refused(prompt, &err.to_string());
            }
            // Never put a lost or uncertain receipt back into the editor.
            Err(err) => return Err(err),
        }
        Ok(())
    }

    // A physical turn may settle before its task joins. Only a new admission
    // must wait for the join; steering and host controls stay responsive.
    pub(super) fn dispatch(&mut self, allow_start: bool) -> Option<Action> {
        if matches!(self.actions.front(), Some(Action::Interrupt | Action::Exit)) {
            return self.actions.pop_front();
        }
        if !allow_start && self.pending.starting() {
            return None;
        }
        let action = if let Some(start) = self.pending.take_start() {
            match start {
                Start::Prompt(prompt) => prompt.submit(Intent::Start, &mut self.pending),
                Start::Shell(text) => Action::Shell(text),
                Start::Resume => Action::Resume,
            }
        } else if let ManualCompact::Queued(instructions) = &mut self.manual_compact {
            let action = Action::Compact(instructions.take());
            self.manual_compact = ManualCompact::InFlight;
            action
        } else if let Some(action) = self.actions.pop_front() {
            action
        } else if allow_start && self.ready_follow_up() && self.sessions_scope().is_none() {
            // Settlement can race session discovery or selection. Let the
            // switch save unsent input as a draft, or resume it if the picker is dismissed.
            self.pending
                .follow_ups
                .pop_front()?
                .submit(Intent::FollowUp, &mut self.pending)
        } else {
            return None;
        };
        self.disarm();
        // The reviewed pair must not replace an earlier task's join or wait
        // in the queue while the user can still edit it.
        if action == Action::SendImage && (!allow_start || self.busy()) {
            self.status = Some("Task still settling · retry Alt+S when idle".into());
            self.scheduler.immediate();
            return None;
        }
        if action.admits() {
            if matches!(action, Action::Interact { .. }) {
                if !allow_start || self.busy() || self.passive {
                    self.status = Some("Wait for idle before collecting or sending input".into());
                    self.scheduler.immediate();
                    return None;
                }
                self.operator = true;
            }
            self.pending.start = Admission::InFlight {
                holds_draft: action.holds_draft(),
            };
        }
        Some(action)
    }

    fn occupied(&self) -> bool {
        self.stopping()
            || self.pending.starting()
            || self.active.is_some()
            || self.compacting
            || self.manual_compact != ManualCompact::Idle
    }

    pub(super) fn busy(&self) -> bool {
        self.occupied() || !self.pending.follow_ups.is_empty()
    }

    fn ready_follow_up(&self) -> bool {
        !self.occupied() && !self.pending.follow_ups.is_empty()
    }

    pub fn admitted(&mut self, turn: TurnId) {
        self.activate(turn);
        if self.pending.in_flight() {
            self.pending.start = Admission::Idle;
            if self.active != Some(turn) || self.stopping() {
                self.pending.defer_steers();
            }
        }
    }

    pub(super) fn stopping(&self) -> bool {
        self.stop != Stop::Idle
    }

    pub(super) fn queue_recovery(&mut self) {
        if !self.pending.starting() && !self.stopping() {
            self.pending.start = Admission::Queued(Start::Resume);
        }
    }

    pub(super) fn queue_shell(&mut self, text: String) {
        self.operator = true;
        self.pending.start = Admission::Queued(Start::Shell(text));
    }

    pub(super) fn queue_prompt(&mut self, text: String, follow_up: bool) {
        self.queue_input(text, self.delivery(follow_up), None);
    }

    fn can_steer(&self) -> bool {
        (self.active.is_some() || self.pending.starting())
            && !self.operator
            && !self.stopping()
            && self.manual_compact == ManualCompact::Idle
    }

    pub(super) fn delivery(&self, follow_up: bool) -> Delivery {
        if !self.busy() {
            Delivery::Start
        } else if follow_up || !self.can_steer() {
            Delivery::FollowUp
        } else {
            Delivery::Steer
        }
    }

    pub(super) fn queue_input(
        &mut self,
        text: String,
        delivery: Delivery,
        invocation: Option<String>,
    ) {
        let text = Prompt { text, invocation };
        if delivery == Delivery::Start && !self.busy() {
            self.pending.start = Admission::Queued(Start::Prompt(text));
        } else if delivery == Delivery::Steer && self.can_steer() {
            self.pending.steers.push_back(text);
        } else {
            self.pending.follow_ups.push_back(text);
        }
    }

    pub(super) fn request_stop(&mut self) {
        self.pending.withdrawn = true;
        if matches!(self.manual_compact, ManualCompact::Queued(_)) {
            self.manual_compact = ManualCompact::Idle;
            self.status = Some(format!(
                "Compaction cancelled{}",
                self.restore_queue_suffix()
            ));
        } else if self.manual_compact != ManualCompact::Idle {
            self.manual_compact = ManualCompact::Cancelling;
            self.status = Some("Cancelling compaction".into());
        } else if let Some(start) = self.pending.take_start() {
            match start {
                Start::Resume => {
                    self.recall_queue();
                    self.status = Some(Self::RECOVERY_CANCELLED.into());
                }
                Start::Shell(text) => {
                    self.operator = false;
                    self.recall_queue();
                    self.restore_shell(text, "Shell command not run");
                }
                Start::Prompt(text) => {
                    self.pending.steers.push_front(text);
                    self.status = Some(self.restore_queue());
                }
            }
        } else if self.ready_follow_up() {
            self.status = Some(self.restore_queue());
        } else if !self.stopping() {
            // Clear old feedback now. The acknowledgement can arrive after
            // the user has already acted on the stopped transcript.
            self.status = None;
            self.stop = Stop::Requested;
            self.pending.defer_steers();
            self.actions.push_front(Action::Interrupt);
        }
    }

    pub(super) const RECOVERY_CANCELLED: &str = "Recovery cancelled; turn remains paused";

    pub(super) fn admission_failed(&mut self) {
        if self.pending.in_flight() {
            self.pending.start = Admission::Idle;
            if !self.passive {
                self.operator = false;
            }
            self.recall_queue();
        }
    }

    pub(super) fn retry_prompt(&mut self, text: String) {
        // A refusal can arrive after Esc has already removed a newer
        // queued start. An empty queue alone doesn't authorize a retry.
        if self.pending.withdrawn || matches!(self.pending.start, Admission::Queued(_)) {
            self.admission_failed();
            self.restore(text, "Prompt not sent");
            return;
        }
        if self.pending.in_flight() {
            self.pending.start = Admission::Idle;
            self.pending.defer_steers();
        }
        self.pending.follow_ups.push_front(Prompt {
            text,
            invocation: self.pending.invocation.take(),
        });
    }

    pub(super) fn restore(&mut self, text: String, reason: &str) {
        let invocation = self.pending.invocation.take();
        self.restore_refused(Prompt { text, invocation }, reason);
    }

    fn restore_refused(&mut self, Prompt { text, invocation }: Prompt, reason: &str) {
        let detail = if let Some(command) = invocation {
            match self.composer.restore_command(command) {
                Ok(()) => "Skill command restored",
                Err(command) => match self.composer.remember_refused(command, false) {
                    Ok(()) => "Skill command saved in history (↑ to recall)",
                    Err(_) => {
                        // Don't turn the newer draft into skill arguments.
                        self.composer.prepend_prompt(text);
                        "Prompt restored above draft"
                    }
                },
            }
        } else if self.composer.text().is_empty() {
            self.composer.prepend_prompt(text);
            "Prompt restored"
        } else if let Err(text) = self.composer.remember_refused(text, true) {
            self.composer.prepend_prompt(text);
            "Prompt restored above draft"
        } else {
            "Prompt saved in history (↑ to recall)"
        };
        self.status = Some(format!("{detail} · {reason}"));
        self.dismiss_complete();
    }

    pub(super) fn dequeue(&mut self) {
        self.status = Some(
            match self.recall_queue() {
                0 => "No queued prompts to restore",
                1 => "Queued prompt restored",
                _ => "Queued prompts restored",
            }
            .into(),
        );
    }

    pub(super) fn restore_queue(&mut self) -> String {
        format!("Stopped{}", self.restore_queue_suffix())
    }

    pub(super) fn restore_queue_suffix(&mut self) -> &'static str {
        match self.recall_queue() {
            0 => "",
            1 => " — queued prompt restored",
            _ => " — queued prompts restored",
        }
    }

    pub(super) fn save_switch_draft(&mut self) {
        let shell = match self.pending.take_start() {
            Some(Start::Prompt(text)) => {
                self.pending.steers.push_front(text);
                None
            }
            Some(Start::Shell(text)) => Some(text),
            _ => None,
        };
        let n = self.recall_queue();
        if let Some(text) = shell {
            self.restore_shell(text, "Shell command not run");
        } else if n > 0 {
            let noun = if n == 1 { "prompt" } else { "prompts" };
            self.status = Some(format!("Moved {n} queued {noun} to draft"));
        }
    }

    fn recall_queue(&mut self) -> usize {
        self.pending.withdrawn = true;
        // An unexpanded invocation is still editable in the composer.
        let skill = usize::from(self.pending.skill.withdraw(self.composer.rev()));
        self.pending.withdraw_steers();
        let n = self.pending.len();
        if n == 0 {
            return skill;
        }
        self.dismiss_complete();
        // Decide whether a skill stands alone against the parked draft,
        // not a transient history preview that prepend_prompt would dismiss.
        self.composer.cancel_preview();
        let mut prompts = self
            .pending
            .steers
            .drain(..)
            .chain(self.pending.follow_ups.drain(..));
        if n == 1
            && let Some(prompt) = prompts.next()
        {
            // Only a standalone invocation can be re-edited as a command.
            // Otherwise unrelated text would become part of the skill's task.
            if let Some(command) = prompt.invocation
                && self.composer.restore_command(command).is_ok()
            {
                return 1 + skill;
            }
            self.composer.prepend_prompt(prompt.text);
        } else {
            let text = prompts.map(|p| p.text).collect::<Vec<_>>().join("\n\n");
            self.composer.prepend_prompt(text);
        }
        n + skill
    }

    pub(super) fn activate(&mut self, turn: TurnId) {
        if self.settled.is_none_or(|id| id.0 < turn.0) && self.active.is_none_or(|id| id.0 < turn.0)
        {
            if let Some(old) = self.active {
                self.settle(old);
            }
            self.disarm();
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
            self.pending.defer_steers();
            self.active = None;
            self.operator = false;
            self.passive = false;
            if self.stop == Stop::Observed {
                self.stop = Stop::Idle;
            }
            self.scheduler.immediate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_definite_steering_refusal_restores_the_original_invocation() {
        for (error, refused) in [
            (JournalError::Busy("locked".into()).into(), true),
            (
                JournalError::CommitUncertain("lost ack".into()).into(),
                false,
            ),
            (JournalError::Fenced.into(), false),
            (RuntimeError::Closed, false),
        ] {
            let mut app = TuiApp::new(80, 24);
            let prompt = Prompt {
                text: "expanded".into(),
                invocation: Some("/skill:check".into()),
            };
            let result = app.steering_result(prompt, Err(error));
            assert_eq!(result.is_ok(), refused);
            app.dequeue();
            assert_eq!(
                app.composer.text(),
                if refused { "/skill:check" } else { "" }
            );
            assert_eq!(app.composer.history().count(), 0);
            assert_eq!(app.next_action(), None);
        }
    }
}
