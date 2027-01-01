use std::collections::VecDeque;

use ion_agent::{RuntimeError, SessionClient, SteeringDraft};
use ion_session::{JournalError, TurnId};

use super::{Action, Intent, TuiApp};

/// A physical turn ending does not release the logical task's admission barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Idle,
    Paused,
    Queued,
    Running,
    Compacting,
    Stopping,
    Settling,
}

impl Phase {
    pub fn working(self) -> bool {
        !matches!(self, Self::Idle | Self::Paused)
    }
}

#[derive(Default, PartialEq, Eq)]
pub(super) enum ManualCompact {
    #[default]
    Idle,
    Queued(Option<String>),
    InFlight,
    Cancelling(Restored),
}

impl ManualCompact {
    pub(super) fn cancelling(&self) -> bool {
        matches!(self, Self::Cancelling(_))
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Stop {
    #[default]
    Idle,
    Observed,
    Requested,
}

impl Action {
    pub(super) fn sends_line(&self) -> bool {
        matches!(self, Self::Interact { input: Some(line), .. } if !line.is_empty())
    }

    pub(super) fn selects_target(&self) -> bool {
        matches!(
            self,
            Self::Navigate(_)
                | Self::DiscardAndNavigate(_)
                | Self::Agent(..)
                | Self::FindModel(_)
                | Self::Model { .. }
                | Self::CycleModel { .. }
                | Self::Reload
        )
    }

    fn holds_draft(&self) -> bool {
        // Once navigation has been requested, buffered edits belong after
        // the switch, even if it must wait for an admission or interrupt.
        self.sends_line() || self.selects_target() || matches!(self, Self::SendImage)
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

#[derive(PartialEq, Eq)]
pub(super) enum Restored {
    Draft(usize),
    History,
}

impl Restored {
    pub(super) fn suffix(self) -> &'static str {
        match self {
            Self::Draft(0) => "",
            Self::Draft(1) => " — queued prompt restored",
            Self::Draft(_) => " — queued prompts restored",
            Self::History => " — queued input saved in history (↑ to recall)",
        }
    }
}

const QUEUE_HISTORY: &str = "Queued input saved in history (↑ to recall)";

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
            self.session.pending.start,
            Admission::InFlight { holds_draft: true }
        ) || self
            .session
            .actions
            .front()
            .is_some_and(Action::holds_draft)
    }

    /// Offer drafts only after the target turn is known. Poll receipts
    /// independently of observer lag and of the next start/stop command.
    pub fn sync_steering(&mut self, session: &SessionClient) -> Result<(), RuntimeError> {
        while let Some((ticket, _)) = self.session.pending.offered.front_mut()
            && let Some(result) = ticket.try_result()
            && let Some((_, prompt)) = self.session.pending.offered.pop_front()
        {
            self.steering_result(prompt, result)?;
            self.session.scheduler.immediate();
        }
        if let Some(turn) = self.session.active
            && !self.session.pending.starting()
            && !self.stopping()
            && !self.session.passive
        {
            for prompt in self.session.pending.steers.drain(..) {
                let ticket = session.queue_steer(
                    turn,
                    ion_ai::Message {
                        role: ion_ai::Role::User,
                        parts: vec![ion_ai::ContentPart::Text(prompt.text.clone())],
                    },
                );
                self.session.pending.offered.push_back((ticket, prompt));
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

    /// Poll commands and new turns. Only a new admission must wait for the
    /// task join. Offer running-turn drafts separately via [`Self::sync_steering`].
    pub fn next_action(&mut self) -> Option<Action> {
        if matches!(
            self.session.actions.front(),
            Some(Action::Interrupt | Action::Exit)
        ) {
            return self.session.actions.pop_front();
        }
        if self.session.task_pending && self.session.pending.starting() {
            return None;
        }
        let action = if let Some(start) = self.session.pending.take_start() {
            match start {
                Start::Prompt(prompt) => prompt.submit(Intent::Start, &mut self.session.pending),
                Start::Shell(text) => Action::Shell(text),
                Start::Resume => Action::Resume,
            }
        } else if let ManualCompact::Queued(instructions) = &mut self.session.manual_compact {
            let action = Action::Compact(instructions.take());
            self.session.manual_compact = ManualCompact::InFlight;
            action
        } else if let Some(action) = self.session.actions.pop_front() {
            action
        } else if !self.session.task_pending
            && self.ready_follow_up()
            && self.sessions_scope().is_none()
        {
            // Settlement can race session discovery or selection. Let the
            // switch save unsent input as a draft, or resume it if the picker is dismissed.
            self.session
                .pending
                .follow_ups
                .pop_front()?
                .submit(Intent::FollowUp, &mut self.session.pending)
        } else {
            return None;
        };
        self.disarm();
        // The reviewed pair must not replace an earlier task's join or wait
        // in the queue while the user can still edit it.
        if action == Action::SendImage && self.busy() {
            self.ui.status = Some("Task still settling · retry Alt+S when idle".into());
            self.session.scheduler.immediate();
            return None;
        }
        if action.admits() {
            if matches!(action, Action::Interact { .. }) {
                if self.busy() {
                    self.ui.status =
                        Some("Wait for idle before collecting or sending input".into());
                    self.session.scheduler.immediate();
                    return None;
                }
                self.session.operator = true;
            }
            self.session.pending.start = Admission::InFlight {
                holds_draft: action.holds_draft(),
            };
        }
        Some(action)
    }

    pub(super) fn phase(&self) -> Phase {
        if self.stopping() || self.session.manual_compact.cancelling() {
            Phase::Stopping
        } else if self.session.compacting || self.session.manual_compact != ManualCompact::Idle {
            Phase::Compacting
        } else if self.session.pending.in_flight()
            || (self.session.active.is_some() && !self.session.passive)
        {
            Phase::Running
        } else if self.session.task_pending {
            Phase::Settling
        } else if self.session.passive && !self.session.pending.starting() {
            Phase::Paused
        } else if self.session.pending.starting() || !self.session.pending.follow_ups.is_empty() {
            Phase::Queued
        } else {
            Phase::Idle
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.phase() != Phase::Idle
    }

    // A retry typed after settlement belongs to the next admission, not to
    // the old task's dependent queue. Dispatch still waits for its join.
    fn can_queue_start(&self) -> bool {
        matches!(self.phase(), Phase::Idle | Phase::Settling)
            && !self.session.pending.starting()
            && self.session.pending.follow_ups.is_empty()
    }

    fn ready_follow_up(&self) -> bool {
        matches!(self.phase(), Phase::Queued | Phase::Settling)
            && !self.session.pending.starting()
            && !self.session.pending.follow_ups.is_empty()
    }

    pub fn admitted(&mut self, turn: TurnId) {
        self.activate(turn);
        if self.session.pending.in_flight() {
            self.session.pending.start = Admission::Idle;
            if self.session.active != Some(turn) || self.stopping() {
                self.session.pending.defer_steers();
            }
        }
    }

    pub(super) fn stopping(&self) -> bool {
        self.session.stop != Stop::Idle
    }

    pub(super) fn queue_recovery(&mut self) {
        if !self.session.pending.starting() && !self.stopping() {
            self.session.pending.start = Admission::Queued(Start::Resume);
        }
    }

    pub(super) fn queue_shell(&mut self, text: String) {
        self.session.operator = true;
        self.session.pending.start = Admission::Queued(Start::Shell(text));
    }

    pub(super) fn queue_prompt(&mut self, text: String, follow_up: bool) {
        self.queue_input(text, self.delivery(follow_up), None);
    }

    fn can_steer(&self) -> bool {
        (self.session.active.is_some() || self.session.pending.starting())
            && !self.session.operator
            && !self.stopping()
            && self.session.manual_compact == ManualCompact::Idle
    }

    pub(super) fn delivery(&self, follow_up: bool) -> Delivery {
        // Enter may start an independent retry while finishing. Alt+Enter
        // explicitly depends on the previous task joining successfully.
        if self.can_queue_start() && !(follow_up && self.session.task_pending) {
            Delivery::Start
        } else if follow_up || !self.can_steer() {
            Delivery::FollowUp
        } else {
            Delivery::Steer
        }
    }

    // Submit expansions as user text, even when they start with ! or /.
    // Keep the invocation for recall, queue withdrawal and definite refusal.
    pub(super) fn queue_expansion(&mut self, text: String, delivery: Delivery) {
        let invocation = self.ui.composer.take();
        self.ui.status = None;
        self.queue_input(text, delivery, Some(invocation));
    }

    pub(super) fn queue_input(
        &mut self,
        text: String,
        delivery: Delivery,
        invocation: Option<String>,
    ) {
        let text = Prompt { text, invocation };
        if delivery == Delivery::Start && self.can_queue_start() {
            self.session.pending.start = Admission::Queued(Start::Prompt(text));
        } else if delivery == Delivery::Steer && self.can_steer() {
            self.session.pending.steers.push_back(text);
        } else {
            self.session.pending.follow_ups.push_back(text);
        }
    }

    pub(super) fn observe_stop(&mut self, turn: TurnId) {
        if self.session.active == Some(turn)
            && !self.session.passive
            && !self.stopping()
            && !self.session.pending.starting()
        {
            self.session.stop = Stop::Observed;
            self.restore_on_stop();
        }
    }

    pub(super) fn request_stop(&mut self) {
        match self.phase() {
            Phase::Idle | Phase::Paused | Phase::Stopping => return,
            Phase::Settling if !self.session.pending.starting() && !self.ready_follow_up() => {
                // A skill may still be expanding in the editor. Unlike a
                // failed join, explicit stop also cancels a fresh retry.
                self.cancel_skill();
                return;
            }
            _ => {}
        }
        self.session.pending.withdrawn = true;
        if matches!(self.session.manual_compact, ManualCompact::Queued(_)) {
            self.session.manual_compact = ManualCompact::Idle;
            self.ui.status = Some(format!(
                "Compaction cancelled{}",
                self.restore_queue_suffix()
            ));
        } else if self.session.manual_compact != ManualCompact::Idle {
            self.session.manual_compact = ManualCompact::Cancelling(self.recall_queue());
        } else if let Some(start) = self.session.pending.take_start() {
            match start {
                Start::Resume => {
                    self.recall_queue();
                    self.ui.status = Some(Self::RECOVERY_CANCELLED.into());
                }
                Start::Shell(text) => {
                    self.session.operator = false;
                    self.recall_queue();
                    self.restore_shell(text, "Shell command not run");
                }
                Start::Prompt(text) => {
                    self.session.pending.steers.push_front(text);
                    self.restore_on_stop();
                }
            }
        } else if self.ready_follow_up() {
            self.restore_on_stop();
        } else {
            self.session.stop = Stop::Requested;
            self.restore_on_stop();
            self.session.actions.push_front(Action::Interrupt);
        }
    }

    pub(super) fn restore_on_stop(&mut self) {
        // Withdrawal is atomic with respect to actor claims. Only local drafts
        // return here; a claim still needs its own receipt, even on stop.
        self.ui.status = match self.recall_queue() {
            Restored::Draft(0) => None,
            Restored::Draft(1) => Some("1 queued prompt restored".into()),
            Restored::Draft(n) => Some(format!("{n} queued prompts restored")),
            Restored::History => Some(QUEUE_HISTORY.into()),
        };
    }

    pub(super) const RECOVERY_CANCELLED: &str = "Recovery cancelled; turn remains paused";

    pub(super) fn admission_failed(&mut self) {
        if self.session.pending.in_flight() {
            self.session.pending.start = Admission::Idle;
            if !self.session.passive {
                self.session.operator = false;
            }
            self.recall_queue();
        }
    }

    pub(super) fn retry_prompt(&mut self, text: String) {
        // A refusal can arrive after Esc has already removed a newer
        // queued start. An empty queue alone doesn't authorize a retry.
        if self.session.pending.withdrawn
            || matches!(self.session.pending.start, Admission::Queued(_))
        {
            self.admission_failed();
            self.restore(text, "Prompt not sent");
            return;
        }
        if self.session.pending.in_flight() {
            self.session.pending.start = Admission::Idle;
            self.session.pending.defer_steers();
        }
        self.session.pending.follow_ups.push_front(Prompt {
            text,
            invocation: self.session.pending.invocation.take(),
        });
    }

    pub(super) fn restore(&mut self, text: String, reason: &str) {
        let invocation = self.session.pending.invocation.take();
        self.restore_refused(Prompt { text, invocation }, reason);
    }

    fn restore_refused(&mut self, Prompt { text, invocation }: Prompt, reason: &str) {
        let restore = |composer: &mut ion_tui::Composer, text, detail| {
            if composer.prepend_prompt(text) {
                detail
            } else {
                "Prompt saved in history (↑ to recall)"
            }
        };
        let detail = if let Some(command) = invocation {
            match self.ui.composer.restore_command(command) {
                Ok(()) => "Command restored",
                Err(command) => match self.ui.composer.remember_refused(command, false) {
                    Ok(()) => "Command saved in history (↑ to recall)",
                    Err(_) => {
                        // Don't turn the newer draft into command arguments.
                        restore(&mut self.ui.composer, text, "Prompt restored above draft")
                    }
                },
            }
        } else if self.ui.composer.text().is_empty() {
            restore(&mut self.ui.composer, text, "Prompt restored")
        } else if let Err(text) = self.ui.composer.remember_refused(text, true) {
            restore(&mut self.ui.composer, text, "Prompt restored above draft")
        } else {
            "Prompt saved in history (↑ to recall)"
        };
        self.ui.status = Some(format!("{detail} · {reason}"));
        self.dismiss_complete();
    }

    pub(super) fn dequeue(&mut self) {
        self.ui.status = Some(
            match self.recall_queue() {
                Restored::Draft(0) => "No queued prompts to restore",
                Restored::Draft(1) => "Queued prompt restored",
                Restored::Draft(_) => "Queued prompts restored",
                Restored::History => QUEUE_HISTORY,
            }
            .into(),
        );
    }

    pub(super) fn restore_queue_suffix(&mut self) -> &'static str {
        self.recall_queue().suffix()
    }

    pub(super) fn save_switch_draft(&mut self) {
        let shell = match self.session.pending.take_start() {
            Some(Start::Prompt(text)) => {
                self.session.pending.steers.push_front(text);
                None
            }
            Some(Start::Shell(text)) => Some(text),
            _ => None,
        };
        let restored = self.recall_queue();
        if let Some(text) = shell {
            self.restore_shell(text, "Shell command not run");
        } else {
            match restored {
                Restored::Draft(0) => {}
                Restored::Draft(n) => {
                    let noun = if n == 1 { "prompt" } else { "prompts" };
                    self.ui.status = Some(format!("Moved {n} queued {noun} to draft"));
                }
                Restored::History => self.ui.status = Some(QUEUE_HISTORY.into()),
            }
        }
    }

    fn recall_queue(&mut self) -> Restored {
        self.session.pending.withdrawn = true;
        // An unexpanded invocation is still editable in the composer.
        let skill = usize::from(self.session.pending.skill.withdraw(self.ui.composer.rev()));
        self.session.pending.withdraw_steers();
        let n = self.session.pending.len();
        if n == 0 {
            return Restored::Draft(skill);
        }
        self.dismiss_complete();
        // Decide whether a command stands alone against the parked draft,
        // not a transient history preview that prepend_prompt would dismiss.
        self.ui.composer.cancel_preview();
        let mut prompts = self
            .session
            .pending
            .steers
            .drain(..)
            .chain(self.session.pending.follow_ups.drain(..));
        let text = if n == 1
            && let Some(prompt) = prompts.next()
        {
            // Only a standalone invocation can be re-edited as a command.
            // Otherwise unrelated text would become command arguments.
            if let Some(command) = prompt.invocation
                && self.ui.composer.restore_command(command).is_ok()
            {
                return Restored::Draft(1 + skill);
            }
            prompt.text
        } else {
            prompts.map(|p| p.text).collect::<Vec<_>>().join("\n\n")
        };
        if self.ui.composer.prepend_prompt(text) {
            Restored::Draft(n + skill)
        } else {
            Restored::History
        }
    }

    pub(super) fn activate(&mut self, turn: TurnId) {
        if self.session.settled.is_none_or(|id| id.0 < turn.0)
            && self.session.active.is_none_or(|id| id.0 < turn.0)
        {
            if let Some(old) = self.session.active {
                self.settle(old);
            }
            self.disarm();
            self.session.warning = None;
            self.session.active = Some(turn);
            self.session.activity = super::activity::Activity::default();
            self.session.scheduler.immediate();
        }
    }

    pub(super) fn settle(&mut self, turn: TurnId) {
        if self.session.settled.is_none_or(|id| id.0 < turn.0) {
            self.session.settled = Some(turn);
        }
        if self.session.active == Some(turn) {
            self.session.pending.defer_steers();
            self.session.active = None;
            self.session.operator = false;
            self.session.passive = false;
            if self.session.stop == Stop::Observed {
                self.session.stop = Stop::Idle;
            }
            self.session.scheduler.immediate();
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
                app.ui.composer.text(),
                if refused { "/skill:check" } else { "" }
            );
            assert_eq!(app.ui.composer.history().count(), 0);
            assert_eq!(app.next_action(), None);
        }
    }
}
