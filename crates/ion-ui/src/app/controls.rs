use crate::app::keys::*;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use ion_agent::Notice;

use super::{
    Action, Mode, TuiApp, TuiError,
    commands::{MenuKind, Preference, SKILL, Setting},
    history::shortcuts::Shortcut,
};
use crate::{FrameScheduler, Key, TermEvent};

const CLEARED: &str = "Draft cleared · Ctrl+- to undo";
const NOT_UNDOABLE: &str = "Draft cleared · too large to undo";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Confirmation {
    Quit(Instant),
    Branch,
}

impl Confirmation {
    pub(super) fn prompt(self) -> &'static str {
        match self {
            Self::Quit(_) => "Press Ctrl+C again to quit",
            Self::Branch => "Press Esc again to branch",
        }
    }
}

#[cfg(test)]
#[path = "tests/keys.rs"]
mod tests;

// Derive focus from the same cover order as the frame. A covered picker or
// draft is parked, not destroyed; neither may accept input or confirm a row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Surface {
    Log,
    Viewer,
    Picker,
    Draft,
}

impl TuiApp {
    pub(super) fn surface(&self) -> Surface {
        if self.log.is_some() {
            Surface::Log
        } else if self.mode == Mode::Viewer {
            Surface::Viewer
        } else if self.menu.is_some() {
            Surface::Picker
        } else {
            Surface::Draft
        }
    }

    pub(super) fn invalidate_selection(&mut self) {
        self.pointer_frame = None;
        self.drag = None;
        self.complete.invalidate_paint();
        if let Some(super::attachment::Attachment::Ready { review, .. }) = &mut self.attachment {
            review.invalidate();
        }
        if let Some(menu) = &mut self.menu {
            menu.picker.invalidate_paint();
        }
    }

    pub(super) fn acknowledge_selection<W: std::io::Write>(&mut self, out: &crate::ShadowDiff<W>) {
        match self.surface() {
            Surface::Picker => {
                if let Some(menu) = &mut self.menu {
                    menu.picker.acknowledge(out);
                }
            }
            Surface::Draft => {
                self.complete.acknowledge(out);
                if let Some(super::attachment::Attachment::Ready { review, .. }) =
                    &mut self.attachment
                {
                    review.acknowledge(out);
                }
            }
            Surface::Log | Surface::Viewer => {}
        }
    }

    // Admit repeats by editing/navigation intent, not by a blacklist of effects.
    // For example, Backspace can confirm a thinking level and Space can toggle a setting.
    fn repeatable(&self, key: Key) -> bool {
        use Key::*;
        if matches!(
            key,
            Up | Down | PageUp | PageDown | Home | End | CtrlHome | CtrlEnd | CtrlUp | CtrlDown
        ) {
            return true;
        }
        match self.surface() {
            Surface::Draft => {
                matches!(
                    key,
                    Char(_)
                        | ShiftEnter
                        | Backspace
                        | Delete
                        | Left
                        | Right
                        | WordLeft
                        | WordRight
                        | DeleteWordBack
                        | DeleteWordForward
                        | Ctrl('a' | 'b' | 'e' | 'f' | 'j' | 'k' | 'u' | 'w' | 'y' | '-')
                ) || (key == EXIT && !self.composer.text().is_empty())
            }
            Surface::Picker => self.menu.as_ref().is_some_and(|m| {
                m.filterable() && matches!(key, Char(_) | Backspace | Ctrl('w')) && !m.confirms(key)
            }),
            Surface::Viewer => self.search.is_some() && matches!(key, Char(_) | Backspace),
            Surface::Log => {
                matches!(key, Left | Right | Backspace)
                    || matches!(key, Char(_))
                        && self.log.as_ref().is_some_and(|log| log.editing_query())
            }
        }
    }

    pub fn step(&mut self, event: TermEvent, notice: Option<Notice>) -> Result<(), TuiError> {
        if let Some(notice) = notice {
            self.notice(notice)?;
        }
        // Ignore held shortcuts before they can consume or satisfy an armed press.
        let event = match event {
            TermEvent::Repeat(key) if self.repeatable(key) => TermEvent::Key(key),
            TermEvent::Repeat(_) => return Ok(()),
            event => event,
        };
        let surface = self.surface();
        // Paste, pointer input and global shortcuts bypass the picker key handler.
        if !matches!(event, TermEvent::Key(SAVE) if surface == Surface::Picker)
            && self
                .menu
                .as_mut()
                .is_some_and(super::commands::Menu::cancel_scope_save)
        {
            self.scheduler.immediate();
        }
        if matches!(
            event,
            TermEvent::Paste(_) | TermEvent::PasteAborted | TermEvent::PasteTooLarge
        ) {
            self.repeat_guard = None;
            let discarded = !matches!(event, TermEvent::Paste(_));
            self.discarded_in_overlay = discarded && surface != Surface::Draft;
            if discarded && surface == Surface::Draft {
                if let Some(super::attachment::Attachment::Path(path)) = &mut self.attachment {
                    path.clear();
                } else {
                    self.composer.discard_paste();
                }
            }
            self.composer.cancel_jump();
        }
        if !matches!(event, TermEvent::Key(_)) {
            self.disarm();
            self.dismiss_feedback();
        }
        if !matches!(event, TermEvent::Pointer { .. }) {
            self.drag = None;
        }
        if self.copy_notice.take().is_some() {
            self.scheduler.immediate();
        }
        let pasted = surface == Surface::Draft && matches!(event, TermEvent::Paste(_));
        let changed = match event {
            TermEvent::Key(key) => self.key(key),
            TermEvent::Paste(text) => match surface {
                Surface::Log => self.paste_log(&text),
                Surface::Viewer => self.paste_search(&text),
                Surface::Picker => {
                    if let Some(menu) = &mut self.menu
                        && menu
                            .kind
                            .request()
                            .is_none_or(|id| self.decision.as_ref().is_some_and(|p| p.id() == id))
                    {
                        menu.paste(&text);
                    }
                    true
                }
                Surface::Draft => {
                    if matches!(
                        self.attachment,
                        Some(super::attachment::Attachment::Path(_))
                    ) {
                        self.image_path(&text);
                    } else {
                        self.status = None;
                        self.composer.paste(&text);
                    }
                    true
                }
            },
            TermEvent::Pointer { kind, x, y } => self.pointer(kind, x, y),
            TermEvent::MouseWheel(n) if let Some(log) = &mut self.log => {
                log.scroll(
                    isize::from(n) * 3,
                    usize::from(self.size.1.saturating_sub(2)),
                );
                true
            }
            TermEvent::PasteAborted | TermEvent::PasteTooLarge
                if surface == Surface::Picker
                    && let Some(menu) = &mut self.menu
                    && (menu.kind == MenuKind::ControlInput || menu.kind.request().is_some()) =>
            {
                menu.picker.clear_selection();
                menu.warning = Some("Paste discarded".into());
                true
            }
            TermEvent::PasteAborted => {
                self.warning = Some("Paste discarded".into());
                true
            }
            TermEvent::PasteTooLarge => {
                self.warning = Some("Paste exceeded 1 MiB limit and was discarded".into());
                true
            }
            TermEvent::MouseWheel(n)
                if surface == Surface::Picker
                    && !self.inline()
                    && let Some(menu) = &mut self.menu =>
            {
                if menu.request.len() > 0 {
                    if matches!(menu.kind, MenuKind::Review(_)) {
                        menu.picker.clear_selection();
                    }
                    menu.request.scroll(isize::from(n));
                } else {
                    let before = menu.picker.position();
                    menu.picker.scroll_by(isize::from(n));
                    menu.models.navigated |= before != menu.picker.position();
                }
                true
            }
            TermEvent::MouseWheel(n) if !self.inline() => {
                self.scroll(isize::from(n) * 3);
                true
            }
            TermEvent::Resize(w, h) => {
                if let Some(log) = &mut self.log {
                    log.cancel_drag();
                }
                self.resize(w, h);
                true
            }
            _ => false,
        };
        if changed {
            if self.surface() != surface {
                self.invalidate_selection();
            }
            if pasted {
                self.dismiss_complete();
            } else {
                self.update_complete();
            }
            self.scheduler.immediate();
        }
        Ok(())
    }

    pub(super) fn confirming(&self, input: &VecDeque<TermEvent>) -> bool {
        let Some(TermEvent::Key(key)) = input.front() else {
            return false;
        };
        if self.surface() == Surface::Picker
            && let Some(menu) = &self.menu
        {
            return menu.confirms(*key)
                || menu.edits_scope(key)
                || (menu.kind == super::commands::MenuKind::Scoped && *key == SAVE);
        }
        self.surface() == Surface::Draft
            && matches!(*key, SEND | QUEUE | COMPLETE)
            && self.complete.selected_file().is_some()
    }

    fn confirmation_id(&mut self) -> Option<u64> {
        match self.surface() {
            Surface::Picker => Some(self.menu.as_mut()?.picker.confirmation_id()),
            Surface::Draft => Some(self.complete.confirmation_id()),
            _ => None,
        }
    }

    fn selection_visible(&self) -> bool {
        match self.surface() {
            Surface::Picker => self
                .menu
                .as_ref()
                .is_some_and(|m| m.picker.painted_selection().is_some()),
            Surface::Draft => self.complete.file_visible(),
            _ => false,
        }
    }

    pub(super) fn pump_input<W: std::io::Write>(
        &mut self,
        input: &mut VecDeque<TermEvent>,
        out: &crate::ShadowDiff<W>,
    ) -> Result<bool, TuiError> {
        // The terminal prepends resizes ahead of buffered keys. Apply them
        // before revalidating the selection that owned the pending key.
        while (self.queued_confirmation.is_some() || self.holds_draft())
            && let Some(resize) = input.pop_front_if(|e| matches!(e, TermEvent::Resize(..)))
        {
            self.step(resize, None)?;
        }
        // Reviewed input stays in the editor until its receipt. Keep
        // subsequent edits in terminal order, including paste and removal.
        if self.holds_draft() {
            return Ok(false);
        }
        if let Some((key, id)) = self.queued_confirmation.take()
            && input.front() == Some(&TermEvent::Key(key))
        {
            if self.confirmation_id() != Some(id) {
                // A refresh can remove the popup entirely. Never reinterpret
                // its Enter as permission to submit the underlying draft.
                input.pop_front();
                self.repeat_guard = Some((key, Instant::now()));
            } else if out.has_pending_output() && !self.selection_visible() {
                // A screen switch can block before the first selection frame.
                // Let an adjacent cancellation withdraw the unseen confirmation,
                // then dispatch it normally without reordering other input.
                if matches!(input.get(1), Some(TermEvent::Key(BACK | CANCEL))) {
                    input.pop_front();
                } else {
                    self.queued_confirmation = Some((key, id));
                    return Ok(true);
                }
            }
        }
        self.input(input)?;
        if !input.is_empty()
            && let Some(menu) = self.pending_review()
        {
            menu.picker.clear_selection();
        }
        if self.confirming(input)
            && let Some(TermEvent::Key(key)) = input.front()
            && let Some(id) = self.confirmation_id()
        {
            self.queued_confirmation = Some((*key, id));
        }
        Ok(self.queued_confirmation.is_some())
    }

    pub(super) fn input(&mut self, input: &mut VecDeque<TermEvent>) -> Result<(), TuiError> {
        // Don't dispatch work between Enter and an already buffered Esc
        // just because the input budget ends there.
        let batch = FrameScheduler::INPUT_BATCH;
        let extra = usize::from(matches!(
            input.get(batch),
            Some(TermEvent::Key(BACK | CANCEL))
        ));
        for _ in 0..batch + extra {
            let Some(event) = input.pop_front() else {
                break;
            };
            let surface = self.surface();
            let picker = surface == Surface::Picker;
            let moved = picker
                && (matches!(
                    event,
                    TermEvent::Key(Key::Up | Key::Down | Key::PageUp | Key::PageDown)
                        | TermEvent::Repeat(Key::Up | Key::Down | Key::PageUp | Key::PageDown)
                ) || !self.inline() && matches!(event, TermEvent::MouseWheel(_)));
            // Buffered presses belong to the original surface, even if its
            // confirmation would normally allow a fresh Enter immediately.
            let mut burst = None;
            if let TermEvent::Key(key @ (SEND | QUEUE)) = event
                && (picker
                    || surface == Surface::Draft
                        && (self.composer.browsing() || self.complete.file_open()))
            {
                while matches!(input.front(), Some(TermEvent::Key(k) | TermEvent::Repeat(k)) if *k == key)
                {
                    input.pop_front();
                    burst = Some(key);
                }
            }
            self.step(event, None)?;
            if let Some(key) = burst {
                self.repeat_guard = Some((key, Instant::now()));
            }
            // Let the renderer acknowledge locally filtered or navigated rows
            // before consuming a bundled confirmation. Async replacements still
            // invalidate that acknowledgement.
            let needs_arguments = self.surface() == Surface::Draft
                && self.complete.needs_arguments()
                && matches!(
                    input.front(),
                    Some(TermEvent::Key(COMPLETE | Key::Down | Key::Up))
                );
            if self.confirming(input)
                || needs_arguments
                || moved
                || picker != (self.surface() == Surface::Picker)
                // Only turn controls may share an input batch. Host actions can
                // replace the session, draft, or picker before the next key.
                || !self.actions.is_empty()
            {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn key(&mut self, key: Key) -> bool {
        // Consume the arm before any early return, even for an ignored key.
        self.expire_quit(Instant::now());
        let armed = self.disarm();
        // Legacy terminals encode auto-repeat as plain CR. Guard burst tails,
        // executable recalls and unrelated drafts uncovered by a selection.
        // A single prompt recall just prepares the text the user wants to send.
        let surface = self.surface();
        let previous = self.repeat_guard.take();
        if matches!(key, SEND | QUEUE) {
            let now = Instant::now();
            let repeated = surface == Surface::Draft
                && previous.is_some_and(|(last, at)| {
                    key == last && now.duration_since(at) < Duration::from_millis(500)
                });
            if repeated
                || (surface == Surface::Picker
                    && self.menu.as_ref().is_some_and(|m| !m.recalls_prompt()))
                || (surface == Surface::Draft && self.composer.browsing())
            {
                self.repeat_guard = Some((key, now));
            }
            if repeated {
                return true;
            }
        }
        if matches!(key, SEND | QUEUE | SEND_IMAGE | SAVE)
            && (self.discarded_in_overlay
                || (surface == Surface::Draft && self.composer.paste_discarded()))
        {
            if surface == Surface::Draft {
                self.status = Some("Edit the draft or paste again before sending".into());
            }
            return true;
        }
        self.discarded_in_overlay = false;
        self.dismiss_feedback();
        if !matches!(key, Key::Char(_) | Key::Ctrl(']') | Key::JumpBack) {
            self.composer.cancel_jump();
        }
        if surface == Surface::Draft && self.attachment.is_some() {
            self.image_key(key);
            return true;
        }
        let toggle_thinking = match surface {
            Surface::Log => false,
            Surface::Viewer => false,
            Surface::Picker => self
                .menu
                .as_ref()
                .is_some_and(|m| m.kind == super::commands::MenuKind::Settings),
            Surface::Draft => true,
        };
        if key == THINKING && toggle_thinking {
            self.change_setting(Setting::Ui(Preference::ShowThinking), None);
            return true;
        }
        match surface {
            Surface::Picker => self.menu_key(key),
            Surface::Viewer => self.viewer_key(key),
            Surface::Draft => self.draft_key(key, armed),
            Surface::Log => self.log_key(key),
        }
    }

    fn draft_key(&mut self, key: Key, armed: Option<Confirmation>) -> bool {
        if key == BACK && self.cancel_skill() {
            return true;
        }
        if self.complete_key(key) {
            return true;
        }
        // A hidden popup must not steal Esc from a running turn.
        if key == BACK && self.complete.file_open() {
            self.dismiss_complete();
            if !self.busy() {
                return true;
            }
        }
        match key {
            IMAGE => self.begin_image(),
            CHANGES => self.review_changes(),
            COMMANDS => self.review_commands(),
            PROMPTS => self.search_prompts(),
            RESPOND => self.show_request(),
            MODELS => self.start_models(""),
            NEXT_MODEL | PREV_MODEL | ALT_PREV_MODEL => {
                self.actions.push_back(Action::CycleModel {
                    backward: key != NEXT_MODEL,
                });
            }
            DEQUEUE => self.dequeue(),
            EDIT => self.actions.push_back(Action::EditDraft),
            COPY_REPLY => self.copy_answer(),
            EFFORT => self.cycle_effort(),
            BACK | CANCEL if self.busy() => self.request_stop(),
            BACK if self.composer.cancel_preview() => {}
            BACK if self.warning.take().is_some() => {}
            BACK if self.composer.text().is_empty() => {
                if armed == Some(Confirmation::Branch) {
                    self.fork_menu();
                } else {
                    self.armed = Some(Confirmation::Branch);
                }
            }
            CANCEL if matches!(armed, Some(Confirmation::Quit(_))) => {
                self.actions.push_front(Action::Exit)
            }
            CANCEL => {
                self.armed = Some(Confirmation::Quit(Instant::now()));
                if !self.composer.text().is_empty() {
                    self.composer.clear();
                    let hint = if self.composer.can_undo() {
                        CLEARED
                    } else {
                        NOT_UNDOABLE
                    };
                    self.status = Some(hint.into());
                }
            }
            #[cfg(unix)]
            SUSPEND => self.actions.push_back(Action::Suspend),
            Key::Ctrl('-') => {
                if !self.composer.key(key) {
                    return false;
                }
                self.status = None;
            }
            EXIT if self.composer.text().is_empty() => {
                if !self.composer.cancel_preview() && !self.busy() {
                    if self.drafts.values().any(|draft| draft.has_draft()) {
                        self.status =
                            Some("Unsent drafts · /resume to edit or /quit to discard".into());
                    } else {
                        self.actions.push_front(Action::Exit);
                    }
                }
            }
            key if Shortcut::Find.matches(key) => self.open_find(),
            TOOLS => {
                self.expanded = !self.expanded;
                self.live_dirty = true;
                self.drag = None;
                self.status = Some(
                    if self.expanded {
                        "Tool output expanded"
                    } else {
                        "Tool output collapsed"
                    }
                    .into(),
                );
            }
            FULLSCREEN => {
                let mode = if self.mode == Mode::Fullscreen {
                    Mode::Inline
                } else {
                    Mode::Fullscreen
                };
                self.set_mode(mode);
            }
            SEND | QUEUE => self.submit(key),
            key if self.inline()
                && self.expanded
                && matches!(
                    Shortcut::viewport(key),
                    Some(Shortcut::Previous | Shortcut::Top)
                ) =>
            {
                // Native scrollback has no addressable message positions.
                // Only an explicit navigation key should open History.
                self.set_mode(Mode::Viewer);
                self.viewport_key(key);
            }
            key if !self.inline() && self.viewport_key(key) => {}
            Key::PageUp | Key::PageDown => {
                let (rows, _) = self.draft_page();
                self.composer.page(key == Key::PageDown, rows);
            }
            _ => {
                let revision = self.composer.rev();
                let handled = self.composer.key(key);
                if self.composer.rev() != revision {
                    // Editing supersedes confirmations, not actionable failures.
                    self.status = None;
                }
                return handled;
            }
        }
        true
    }

    fn viewer_key(&mut self, key: Key) -> bool {
        if self.search_key(key) || self.viewport_key(key) {
            return true;
        }
        use Shortcut::*;
        match Shortcut::viewer(key) {
            Some(Back | Cancel | Close) => self.set_mode(self.previous),
            Some(Fullscreen) => self.set_mode(Mode::Fullscreen),
            Some(Thinking) if self.search.is_none() => {
                self.change_setting(Setting::Ui(Preference::ShowThinking), None)
            }
            Some(Output) => self.open_log(),
            Some(Copy) => self.copy_item(),
            Some(Revise) => self.revise_visible(),
            Some(Up) => self.scroll(-1),
            Some(Down) => self.scroll(1),
            _ => return false,
        }
        true
    }

    fn viewport_key(&mut self, key: Key) -> bool {
        use Shortcut::*;
        match Shortcut::viewport(key) {
            Some(action @ (PageUp | PageDown)) => {
                let h = self.history_height();
                let n = isize::try_from(h.max(1)).unwrap_or(isize::MAX);
                self.scroll(if action == PageUp { -n } else { n });
            }
            Some(action @ (Top | Previous | Next)) => {
                self.set_view_geometry();
                let h = self.history_height();
                let items = self.transcript.items();
                if action == Top {
                    let n = self.live_rows.len();
                    self.viewport.top(items, n, h);
                } else {
                    self.viewport
                        .prompt(items, &self.live_rows, h, action == Previous);
                }
            }
            Some(Follow) => self.viewport.follow(),
            _ => return false,
        }
        true
    }

    pub(super) fn expire_quit(&mut self, now: Instant) {
        if let Some(Confirmation::Quit(at)) = self.armed
            && now.saturating_duration_since(at) >= Duration::from_secs(3)
        {
            self.disarm();
        }
    }

    pub(super) fn disarm(&mut self) -> Option<Confirmation> {
        let armed = self.armed.take()?;
        if matches!(armed, Confirmation::Quit(_))
            && matches!(self.status.as_deref(), Some(CLEARED | NOT_UNDOABLE))
        {
            self.status = None;
        }
        self.scheduler.immediate();
        Some(armed)
    }

    pub(super) fn scroll(&mut self, by: isize) {
        self.set_view_geometry();
        let h = self.history_height();
        self.viewport
            .scroll_items(self.transcript.items(), self.live_rows.len(), h, by);
    }

    pub(super) fn history_height(&mut self) -> usize {
        self.dock_layout().live.len()
    }

    fn submit(&mut self, key: Key) {
        let at = self.composer.caret();
        if key == SEND
            && self.composer.text()[..at].ends_with('\\')
            && !self.composer.is_folded(at - 1..at)
        {
            self.composer.replace(at - 1..at, "\n");
            return;
        }
        if self.composer.text().trim().is_empty() {
            return;
        }
        let text = self.composer.text();
        let literal = self.composer.literal();
        let start = text.len() - text.trim_start().len();
        let escaped = !literal && text[start..].starts_with("//");
        let skill = !literal && text[start..].starts_with(SKILL);
        if !literal && !escaped && !skill && text[start..].starts_with('/') {
            self.submit_command();
            return;
        }
        if self.shell_draft().is_some() {
            self.submit_shell(key == SEND);
            return;
        }
        let follow_up = key == QUEUE;
        if !self.can_submit_prompt(follow_up) {
            return;
        }
        if skill {
            // A slow expansion must still depend on the work active at Enter.
            self.pending
                .skill
                .start(self.composer.rev(), self.delivery(follow_up));
            return;
        }
        let mut text = self.composer.take();
        self.status = None;
        if escaped {
            text.remove(start);
        }
        self.queue_prompt(text, follow_up);
    }

    pub(super) fn can_submit_prompt(&mut self, follow_up: bool) -> bool {
        if self.phase() == super::turns::Phase::Stopping {
            // A stop receipt would immediately withdraw another dependent
            // prompt. Leave edits in place rather than appearing to send it.
            self.status = Some("Wait for stop to finish before sending".into());
        } else if self.operator && !self.passive && !follow_up {
            self.status = Some("Shell command running · Alt-Enter to queue · Esc to stop".into());
        } else if self
            .session
            .settings
            .as_ref()
            .is_some_and(|s| !s.model_available)
        {
            self.status = Some("No model configured; run /providers or press Ctrl+L twice".into());
        } else if self.passive && !self.pending.starting() {
            self.status = Some("Turn paused; run /recover or /new".into());
        } else {
            return true;
        }
        false
    }

    pub(super) fn restore_prompt(&mut self, text: &str) {
        self.composer.replace(0..self.composer.text().len(), text);
        self.composer.protect_prompt();
    }
}
