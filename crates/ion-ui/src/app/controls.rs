use crate::app::keys::*;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use ion_agent::Notice;

use super::{
    Action, Mode, TuiApp, TuiError,
    attachment::Attachment,
    commands::{MenuScreen, Preference, SKILL, Setting},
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
        if self.session.log.is_some() {
            Surface::Log
        } else if self.ui.mode == Mode::Viewer {
            Surface::Viewer
        } else if self.session.menu.is_some() {
            Surface::Picker
        } else {
            Surface::Draft
        }
    }

    pub(super) fn invalidate_selection(&mut self) {
        self.session.pointer_frame = None;
        self.session.drag = None;
        self.session.complete.invalidate_paint();
        if let Some(Attachment::Ready { review, .. }) = &mut self.session.attachment {
            review.invalidate();
        }
        if let Some(menu) = &mut self.session.menu {
            menu.picker.invalidate_paint();
        }
    }

    pub(super) fn acknowledge_selection<W: std::io::Write>(&mut self, out: &crate::ShadowDiff<W>) {
        match self.surface() {
            Surface::Picker => {
                if let Some(menu) = &mut self.session.menu {
                    menu.picker.acknowledge(out);
                }
            }
            Surface::Draft => {
                self.session.complete.acknowledge(out);
                if let Some(Attachment::Ready { review, .. }) = &mut self.session.attachment {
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
                ) || (key == EXIT && !self.ui.composer.text().is_empty())
            }
            Surface::Picker => self
                .session
                .menu
                .as_ref()
                .is_some_and(|m| m.repeatable(key, self.session.snapshot.meta)),
            Surface::Viewer => self.session.search.is_some() && matches!(key, Char(_) | Backspace),
            Surface::Log => {
                matches!(key, Left | Right | Backspace)
                    || matches!(key, Char(_))
                        && self
                            .session
                            .log
                            .as_ref()
                            .is_some_and(|log| log.editing_query())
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
        // Picker key bindings handle their own save confirmation. Other input
        // (including paste, pointer events and keys on a covering surface) cancels it.
        if !matches!(event, TermEvent::Key(_) if surface == Surface::Picker)
            && self
                .session
                .menu
                .as_mut()
                .is_some_and(super::commands::Menu::cancel_scope_save)
        {
            self.session.scheduler.immediate();
        }
        // Empty clipboard reports still disarm confirmations, but don't
        // dismiss the completion that owns Enter or release a repeat guard.
        let pasted = matches!(&event, TermEvent::Paste(text) if !text.is_empty());
        let discarded = matches!(event, TermEvent::PasteAborted | TermEvent::PasteTooLarge);
        if pasted || discarded {
            self.ui.repeat_guard = None;
            if discarded || surface != Surface::Picker {
                self.session.discarded_in_overlay = discarded && surface != Surface::Draft;
            }
            if discarded && surface == Surface::Draft {
                if let Some(Attachment::Path { rejected, .. }) = &mut self.session.attachment {
                    *rejected = true;
                } else {
                    self.ui.composer.discard_paste();
                }
            }
            self.ui.composer.cancel_jump();
        }
        if !matches!(event, TermEvent::Key(_)) {
            self.disarm();
            self.dismiss_feedback();
        }
        if !matches!(event, TermEvent::Pointer { .. }) {
            self.session.drag = None;
        }
        if self.session.copy_notice.take().is_some() {
            self.session.scheduler.immediate();
        }
        let changed = match event {
            TermEvent::Key(key) => self.key(key),
            TermEvent::Paste(text) => match surface {
                Surface::Log => self.paste_log(&text),
                Surface::Viewer => self.paste_search(&text),
                Surface::Picker => {
                    if let Some(menu) = &mut self.session.menu
                        && menu.screen.request().is_none_or(|request| {
                            self.session
                                .decision
                                .as_ref()
                                .is_some_and(|p| p.id() == request.id)
                        })
                        && menu.paste(&text)
                    {
                        self.session.discarded_in_overlay = false;
                    }
                    true
                }
                Surface::Draft => {
                    if matches!(self.session.attachment, Some(Attachment::Path { .. })) {
                        self.image_path(&text);
                    } else if pasted {
                        self.ui.status = None;
                        self.ui.composer.paste(&text);
                    }
                    true
                }
            },
            TermEvent::Pointer { kind, x, y } => self.pointer(kind, x, y),
            TermEvent::MouseWheel(n) if let Some(log) = &mut self.session.log => {
                log.scroll(
                    isize::from(n) * 3,
                    usize::from(self.ui.size.1.saturating_sub(2)),
                );
                true
            }
            TermEvent::PasteAborted | TermEvent::PasteTooLarge
                if matches!(surface, Surface::Viewer | Surface::Log)
                    && self.discard_search_paste() =>
            {
                true
            }
            TermEvent::PasteAborted | TermEvent::PasteTooLarge
                if surface == Surface::Picker
                    && let Some(menu) = &mut self.session.menu
                    && (matches!(menu.screen, MenuScreen::ControlInput)
                        || menu.screen.request().is_some()) =>
            {
                menu.picker.clear_selection();
                menu.warning = Some("Paste discarded".into());
                true
            }
            TermEvent::PasteAborted => {
                self.session.warning = Some("Paste discarded".into());
                true
            }
            TermEvent::PasteTooLarge => {
                self.session.warning = Some("Paste exceeded 1 MiB limit and was discarded".into());
                true
            }
            TermEvent::MouseWheel(n)
                if surface == Surface::Picker
                    && !self.inline()
                    && let Some(menu) = &mut self.session.menu =>
            {
                let review = matches!(menu.screen, MenuScreen::Review(_));
                if let Some(request) = menu.screen.request_mut() {
                    if review {
                        menu.picker.clear_selection();
                    }
                    request.view.scroll(isize::from(n));
                } else {
                    menu.navigate(|picker| picker.scroll_by(isize::from(n)));
                }
                true
            }
            TermEvent::MouseWheel(n) if !self.inline() => {
                self.scroll(isize::from(n) * 3);
                true
            }
            TermEvent::Resize(w, h) => {
                if let Some(log) = &mut self.session.log {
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
            if pasted && surface == Surface::Draft {
                self.dismiss_complete();
            } else {
                self.update_complete();
            }
            self.session.scheduler.immediate();
        }
        Ok(())
    }

    pub(super) fn confirming(&self, input: &VecDeque<TermEvent>) -> bool {
        let Some(TermEvent::Key(key)) = input.front() else {
            return false;
        };
        if self.surface() == Surface::Picker
            && let Some(menu) = &self.session.menu
        {
            return menu.confirming(*key, self.session.snapshot.meta);
        }
        self.surface() == Surface::Draft
            && matches!(*key, SEND | QUEUE | COMPLETE)
            && self.session.complete.selected_file().is_some()
    }

    fn confirmation_id(&mut self) -> Option<u64> {
        match self.surface() {
            Surface::Picker => Some(self.session.menu.as_mut()?.picker.confirmation_id()),
            Surface::Draft => Some(self.session.complete.confirmation_id()),
            _ => None,
        }
    }

    fn selection_visible(&self) -> bool {
        match self.surface() {
            Surface::Picker => self
                .session
                .menu
                .as_ref()
                .is_some_and(|m| m.picker.presented()),
            Surface::Draft => self.session.complete.file_visible(),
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
        while (self.session.queued_confirmation.is_some() || self.holds_draft())
            && let Some(resize) = input.pop_front_if(|e| matches!(e, TermEvent::Resize(..)))
        {
            self.step(resize, None)?;
        }
        // Reviewed input stays in the editor until its receipt. Keep
        // subsequent edits in terminal order, including paste and removal.
        if self.holds_draft() {
            return Ok(false);
        }
        // Enter can arrive in a separate read while switching screens or
        // painting filtered history. Treat it like bundled typeahead. Recall has
        // immutable rows and merely edits the draft; don't arm a fresh Enter
        // against an unseen async replacement or an executable action.
        if self.session.queued_confirmation.is_none()
            && input.front() == Some(&TermEvent::Key(SEND))
            && out.has_pending_output()
            && self.surface() == Surface::Picker
            && let Some(menu) = &mut self.session.menu
            && matches!(menu.screen, MenuScreen::Prompts)
            && menu.picker.selected().is_some()
            && !menu.picker.presented()
        {
            self.session.queued_confirmation = Some((SEND, menu.picker.confirmation_id()));
        }
        if let Some((key, id)) = self.session.queued_confirmation.take()
            && input.front() == Some(&TermEvent::Key(key))
        {
            if self.confirmation_id() != Some(id) {
                // A refresh can remove the popup entirely. Never reinterpret
                // its Enter as permission to submit the underlying draft.
                input.pop_front();
                self.ui.repeat_guard = Some((key, Instant::now()));
            } else if out.has_pending_output() && !self.selection_visible() {
                // A screen switch can block before the first selection frame.
                // Let an adjacent cancellation withdraw the unseen confirmation,
                // then dispatch it normally without reordering other input.
                if matches!(input.get(1), Some(TermEvent::Key(BACK | CANCEL))) {
                    input.pop_front();
                } else {
                    self.session.queued_confirmation = Some((key, id));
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
            self.session.queued_confirmation = Some((*key, id));
        }
        Ok(self.session.queued_confirmation.is_some())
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
            // A bundled Tab or arrow belongs to the pending argument snapshot.
            // Leave it queued while discovery yields to the other terminal jobs.
            if self.surface() == Surface::Draft
                && self.session.complete.needs_arguments()
                && matches!(
                    input.front(),
                    Some(TermEvent::Key(COMPLETE | Key::Down | Key::Up))
                )
            {
                break;
            }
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
                        && (self.ui.composer.browsing() || self.session.complete.len() > 0))
            {
                while matches!(input.front(), Some(TermEvent::Key(k) | TermEvent::Repeat(k)) if *k == key)
                {
                    input.pop_front();
                    burst = Some(key);
                }
            }
            self.step(event, None)?;
            if let Some(key) = burst {
                self.ui.repeat_guard = Some((key, Instant::now()));
            }
            // Let the renderer acknowledge locally filtered or navigated rows
            // before consuming a bundled confirmation. Async replacements still
            // invalidate that acknowledgement.
            if self.confirming(input)
                || moved
                || picker != (self.surface() == Surface::Picker)
                // Only turn controls may share an input batch. Host actions can
                // replace the session, draft, or picker before the next key.
                || !self.session.actions.is_empty()
            {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn key(&mut self, key: Key) -> bool {
        // A workspace change can precede the next post-edit completion refresh.
        if matches!(key, SEND | QUEUE | COMPLETE) {
            self.update_complete();
        }
        // Consume the arm before any early return, even for an ignored key.
        self.expire_quit(Instant::now());
        let armed = self.disarm();
        // Legacy terminals encode auto-repeat as plain CR. Guard burst tails,
        // executable recalls and unrelated drafts uncovered by a selection.
        // A single prompt recall just prepares the text the user wants to send.
        let surface = self.surface();
        let previous = self.ui.repeat_guard.take();
        if matches!(key, SEND | QUEUE) {
            let now = Instant::now();
            let repeated = surface == Surface::Draft
                && previous.is_some_and(|(last, at)| {
                    key == last && now.duration_since(at) < Duration::from_millis(500)
                });
            if repeated
                || (surface == Surface::Picker
                    && self
                        .session
                        .menu
                        .as_ref()
                        .is_some_and(|m| !m.recalls_prompt()))
                || (surface == Surface::Draft
                    && (self.ui.composer.browsing()
                        || self.session.complete.file_open()
                        || self.session.complete.template_prefix_open()))
            {
                self.ui.repeat_guard = Some((key, now));
            }
            if repeated {
                return true;
            }
        }
        if matches!(key, SEND | QUEUE | SEND_IMAGE | SAVE)
            && (self.session.discarded_in_overlay
                || (surface == Surface::Draft
                    && self.ui.composer.paste_discarded()
                    && !matches!(self.session.attachment, Some(Attachment::Path { .. }))))
        {
            if surface == Surface::Draft {
                self.ui.status = Some("Edit the draft or paste again before sending".into());
            }
            return true;
        }
        self.session.discarded_in_overlay = false;
        self.dismiss_feedback();
        if !matches!(key, Key::Char(_) | Key::Ctrl(']') | Key::JumpBack) {
            self.ui.composer.cancel_jump();
        }
        if surface == Surface::Draft && self.session.attachment.is_some() {
            self.image_key(key);
            return true;
        }
        if key == THINKING && surface == Surface::Draft {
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
        if key == BACK && self.session.complete.file_open() {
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
                self.session.actions.push_back(Action::CycleModel {
                    backward: key != NEXT_MODEL,
                });
            }
            DEQUEUE => self.dequeue(),
            EDIT => self.session.actions.push_back(Action::EditDraft),
            COPY_REPLY => self.copy_answer(),
            EFFORT => self.thinking_menu(),
            BACK | CANCEL if self.busy() => self.request_stop(),
            BACK if self.ui.composer.cancel_preview() => {}
            BACK if self.session.warning.take().is_some() => {}
            BACK if self.ui.composer.text().is_empty() => {
                if armed == Some(Confirmation::Branch) {
                    self.fork_menu();
                } else {
                    self.session.armed = Some(Confirmation::Branch);
                }
            }
            CANCEL if matches!(armed, Some(Confirmation::Quit(_))) => {
                self.session.actions.push_front(Action::Exit)
            }
            CANCEL => {
                self.session.armed = Some(Confirmation::Quit(Instant::now()));
                if !self.ui.composer.text().is_empty() {
                    self.ui.composer.clear();
                    let hint = if self.ui.composer.can_undo() {
                        CLEARED
                    } else {
                        NOT_UNDOABLE
                    };
                    self.ui.status = Some(hint.into());
                }
            }
            #[cfg(unix)]
            SUSPEND => self.session.actions.push_back(Action::Suspend),
            Key::Ctrl('-') => {
                if !self.ui.composer.key(key) {
                    return false;
                }
                self.ui.status = None;
            }
            EXIT if self.ui.composer.text().is_empty() => {
                if !self.ui.composer.cancel_preview() && !self.busy() {
                    if self.ui.drafts.values().any(|draft| draft.has_draft()) {
                        self.ui.status =
                            Some("Unsent drafts · /resume to edit or /quit to discard".into());
                    } else {
                        self.session.actions.push_front(Action::Exit);
                    }
                }
            }
            key if Shortcut::Find.matches(key) => self.open_find(),
            TOOLS => {
                self.session.expanded = !self.session.expanded;
                self.session.live_dirty = true;
                self.session.drag = None;
                self.ui.status = Some(
                    if self.session.expanded {
                        "Tool output expanded"
                    } else {
                        "Tool output collapsed"
                    }
                    .into(),
                );
            }
            FULLSCREEN => {
                let mode = if self.ui.mode == Mode::Fullscreen {
                    Mode::Inline
                } else {
                    Mode::Fullscreen
                };
                self.set_mode(mode);
            }
            SEND | QUEUE => self.submit(key),
            key if self.inline()
                && self.session.expanded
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
                let rows = self.draft_layout().input_len();
                self.ui.composer.page(key == Key::PageDown, rows);
            }
            _ => {
                let revision = self.ui.composer.rev();
                let handled = self.ui.composer.key(key);
                if self.ui.composer.rev() != revision {
                    // Editing supersedes confirmations, not actionable failures.
                    self.ui.status = None;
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
            Some(Back | Cancel | Close) => self.set_mode(self.ui.previous),
            Some(Fullscreen) => self.set_mode(Mode::Fullscreen),
            Some(Thinking) if self.session.search.is_none() => {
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
                let items = self.session.transcript.items();
                if action == Top {
                    let n = self.session.live_rows.len();
                    self.session.viewport.top(items, n, h);
                } else {
                    self.session.viewport.prompt(
                        items,
                        &self.session.live_rows,
                        h,
                        action == Previous,
                    );
                }
            }
            Some(Follow) => self.session.viewport.follow(),
            _ => return false,
        }
        true
    }

    pub(super) fn expire_quit(&mut self, now: Instant) {
        if let Some(Confirmation::Quit(at)) = self.session.armed
            && now.saturating_duration_since(at) >= Duration::from_secs(3)
        {
            self.disarm();
        }
    }

    pub(super) fn disarm(&mut self) -> Option<Confirmation> {
        let armed = self.session.armed.take()?;
        if matches!(armed, Confirmation::Quit(_))
            && matches!(self.ui.status.as_deref(), Some(CLEARED | NOT_UNDOABLE))
        {
            self.ui.status = None;
        }
        self.session.scheduler.immediate();
        Some(armed)
    }

    pub(super) fn scroll(&mut self, by: isize) {
        self.set_view_geometry();
        let h = self.history_height();
        let items = self.session.transcript.items();
        let live = self.session.live_rows.len();
        self.session.viewport.scroll_items(items, live, h, by);
        if by > 0
            && h > 0
            && live > h
            && self.session.viewport.anchor().is_none()
            && self
                .session
                .viewport
                .following_window(items, &self.session.live_rows, h)
                .is_some()
        {
            self.session
                .viewport
                .set_anchor(Some(crate::view::Anchor::LiveTail { row: live - h }));
        }
    }

    pub(super) fn history_height(&mut self) -> usize {
        self.dock_layout().live.len()
    }

    fn enter_inserts_newline(&self) -> bool {
        let at = self.ui.composer.caret();
        self.ui.composer.text()[..at].ends_with('\\') && !self.ui.composer.is_folded(at - 1..at)
    }

    pub(super) fn delivery_hint(&self, width: u16) -> Option<&'static str> {
        use super::turns::{Delivery, Phase};

        if self.phase() != Phase::Running
            || self.session.attachment.is_some()
            || self.session.complete.len() != 0
            || self.ui.composer.browsing()
            || self.ui.composer.paste_discarded()
            || self.prompt_block(true).is_some()
        {
            return None;
        }
        let text = self.ui.composer.text().trim_start();
        if text.is_empty() || text.starts_with(['!', '/']) || self.enter_inserts_newline() {
            return None;
        }
        let hint = if self.delivery(false) == Delivery::Steer {
            "Enter steer · Alt+Enter follow-up"
        } else {
            "Alt+Enter follow-up"
        };
        (hint.chars().count() + 6 <= usize::from(width)).then_some(hint)
    }

    fn submit(&mut self, key: Key) {
        if key == SEND && self.enter_inserts_newline() {
            let at = self.ui.composer.caret();
            self.ui.composer.replace(at - 1..at, "\n");
            return;
        }
        if self.ui.composer.text().trim().is_empty() {
            return;
        }
        let text = self.ui.composer.text();
        let literal = self.ui.composer.literal();
        let start = text.len() - text.trim_start().len();
        let escaped = !literal && text[start..].starts_with("//");
        let skill = !literal && text[start..].starts_with(SKILL);
        let follow_up = key == QUEUE;
        if !literal && !escaped && !skill && text[start..].starts_with('/') {
            self.submit_command(follow_up);
            return;
        }
        if self.shell_draft().is_some() {
            self.submit_shell(key == SEND);
            return;
        }
        if !self.can_submit_prompt(follow_up) {
            return;
        }
        if skill {
            // A slow expansion must still depend on the work active at Enter.
            self.session
                .pending
                .skill
                .start(self.ui.composer.rev(), self.delivery(follow_up));
            return;
        }
        let mut text = self.ui.composer.take();
        self.ui.status = None;
        if escaped {
            text.remove(start);
        }
        self.queue_prompt(text, follow_up);
    }

    pub(super) fn can_submit_prompt(&mut self, follow_up: bool) -> bool {
        if let Some(reason) = self.prompt_block(follow_up) {
            self.ui.status = Some(reason.into());
            return false;
        }
        true
    }

    fn prompt_block(&self, follow_up: bool) -> Option<&'static str> {
        if self.phase() == super::turns::Phase::Stopping {
            // A stop receipt would immediately withdraw another dependent
            // prompt. Leave edits in place rather than appearing to send it.
            Some("Wait for stop to finish before sending")
        } else if self.session.operator && !self.session.passive && !follow_up {
            Some("Shell command running · Alt+Enter to queue · Esc to stop")
        } else if self
            .session
            .snapshot
            .settings
            .as_ref()
            .is_some_and(|s| !s.model_available)
        {
            Some("No model configured; run /providers or press Ctrl+L twice")
        } else if self.session.passive && !self.session.pending.starting() {
            Some("Turn paused; run /recover or /new")
        } else {
            None
        }
    }

    pub(super) fn restore_prompt(&mut self, text: &str) {
        self.ui
            .composer
            .replace(0..self.ui.composer.text().len(), text);
        self.ui.composer.protect_prompt();
    }
}
