use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use ion_agent::Notice;

use super::{
    Action, Mode, TuiApp, TuiError,
    commands::{SKILL, Setting},
};
use crate::{FrameScheduler, Key, TermEvent};

#[cfg(test)]
#[path = "tests/keys.rs"]
mod tests;

impl TuiApp {
    pub fn step(&mut self, event: TermEvent, notice: Option<Notice>) -> Result<(), TuiError> {
        if let Some(notice) = notice {
            self.notice(notice)?;
        }
        if matches!(
            event,
            TermEvent::Paste(_) | TermEvent::PasteAborted | TermEvent::PasteTooLarge
        ) {
            self.last_clear = None;
            self.composer.cancel_jump();
        }
        if !matches!(event, TermEvent::Key(_)) {
            self.dismiss_feedback();
        }
        if !matches!(event, TermEvent::Pointer { .. }) {
            self.drag = None;
        }
        if self.copy_notice.take().is_some() {
            self.scheduler.immediate();
        }
        let mode = self.mode;
        let pasted =
            self.menu.is_none() && mode != Mode::Viewer && matches!(event, TermEvent::Paste(_));
        let changed = match event {
            TermEvent::Key(key) => self.key(key),
            TermEvent::Paste(text) if self.log.is_some() => self.paste_log(&text),
            TermEvent::Pointer { kind, x, y } if let Some(log) = &mut self.log => {
                log.pointer(kind, x, y, self.size)
            }
            TermEvent::Pointer { kind, x, y }
                if self.mode != Mode::Inline && self.menu.is_none() =>
            {
                self.transcript_pointer(kind, x, y)
            }
            TermEvent::MouseWheel(n) if let Some(log) = &mut self.log => {
                log.scroll(
                    isize::from(n) * 3,
                    usize::from(self.size.1.saturating_sub(2)),
                );
                true
            }
            TermEvent::Paste(text) if let Some(menu) = &mut self.menu => {
                menu.paste(&text);
                true
            }
            TermEvent::Paste(text) if self.mode != Mode::Viewer => {
                self.composer.paste(&text);
                true
            }
            TermEvent::Paste(text) => self.paste_search(&text),
            TermEvent::PasteAborted => {
                self.status = Some("Paste discarded".into());
                true
            }
            TermEvent::PasteTooLarge => {
                self.status = Some("Paste exceeded 1 MiB limit and was discarded".into());
                true
            }
            TermEvent::MouseWheel(n)
                if self.mode != Mode::Inline
                    && let Some(menu) = &mut self.menu =>
            {
                menu.picker.scroll_by(isize::from(n));
                true
            }
            TermEvent::MouseWheel(n) if self.mode != Mode::Inline => {
                self.scroll(isize::from(n) * 3);
                true
            }
            TermEvent::Resize(w, h) => {
                if let Some(log) = &mut self.log {
                    log.cancel_drag();
                }
                self.complete.invalidate_paint();
                self.resize(w, h);
                true
            }
            _ => false,
        };
        if changed {
            if self.menu.is_some() || self.mode != mode {
                self.complete.invalidate_paint();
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
        if let Some(menu) = &self.menu {
            return matches!(key, Key::Enter | Key::Ctrl('s'))
                || (menu.kind == super::commands::MenuKind::Changes && *key == Key::Ctrl('r'))
                || menu.edits_scope(key);
        }
        matches!(key, Key::Enter | Key::AltEnter | Key::Tab)
            && self.complete.selected_file().is_some()
    }

    pub(super) fn input(&mut self, input: &mut VecDeque<TermEvent>) -> Result<(), TuiError> {
        for _ in 0..FrameScheduler::INPUT_BATCH {
            let Some(event) = input.pop_front() else {
                break;
            };
            let menu = self.menu.is_some();
            let moved = menu
                && (matches!(
                    event,
                    TermEvent::Key(Key::Up | Key::Down | Key::PageUp | Key::PageDown)
                ) || self.mode != Mode::Inline && matches!(event, TermEvent::MouseWheel(_)));
            self.step(event, None)?;
            // Let the renderer acknowledge locally filtered or navigated rows
            // before consuming a bundled confirmation. Async replacements still
            // invalidate that acknowledgement.
            if self.confirming(input)
                || matches!(input.front(), Some(TermEvent::Key(Key::Tab | Key::Down | Key::Up))) && self.complete.needs_arguments()
                || moved
                || menu != self.menu.is_some()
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
        self.dismiss_feedback();
        if !matches!(key, Key::Char(_) | Key::Ctrl(']') | Key::JumpBack) {
            self.composer.cancel_jump();
        }
        if key != Key::Ctrl('c') {
            self.last_clear = None;
        }
        if self.log_key(key) {
            return true;
        }
        if key == Key::Ctrl('t')
            && self.search.is_none()
            && self
                .menu
                .as_ref()
                .is_none_or(|m| m.kind == super::commands::MenuKind::Settings)
        {
            self.change_setting(Setting::ShowThinking, None);
            return true;
        }
        if self.menu_key(key) {
            return true;
        }
        if self.mode == Mode::Viewer {
            return self.viewer_key(key);
        }
        if key == Key::Escape && self.cancel_skill() {
            return true;
        }
        if self.complete_key(key) {
            return true;
        }
        if key == Key::Escape && self.file_scan().is_some() {
            self.dismiss_complete();
        }
        match key {
            Key::AltChar('c') => self.review_changes(),
            Key::AltChar('e') => self.review_commands(),
            Key::Ctrl('r') => self.search_prompts(),
            Key::Ctrl('l') => self.start_models(""),
            Key::Ctrl('p') | Key::CtrlShift('p') | Key::AltChar('p') => {
                self.actions.push_back(Action::CycleModel {
                    backward: key != Key::Ctrl('p'),
                });
            }
            Key::AltUp => self.dequeue(),
            Key::Ctrl('g') => self.actions.push_back(Action::EditDraft),
            Key::Ctrl('x') => self.copy_answer(),
            Key::ShiftTab => self.cycle_thinking(),
            Key::Escape if self.busy() => self.request_stop(),
            Key::Escape if self.composer.cancel_preview() => {}
            Key::Ctrl('c') => self.clear_or_exit(Instant::now()),
            #[cfg(unix)]
            Key::Ctrl('z') => self.actions.push_back(Action::Suspend),
            Key::Ctrl('-') => {
                if !self.composer.key(key) {
                    return false;
                }
                self.status = None;
            }
            Key::Ctrl('d') if self.composer.text().is_empty() => {
                if !self.busy() {
                    self.actions.push_front(Action::Exit);
                }
            }
            super::history::FIND_KEY if self.mode == Mode::Fullscreen => {
                self.search_from_fullscreen()
            }
            Key::Ctrl('o') => self.set_mode(Mode::Viewer),
            Key::ToggleFullscreen => {
                let mode = if self.mode == Mode::Fullscreen {
                    Mode::Inline
                } else {
                    Mode::Fullscreen
                };
                self.set_mode(mode);
            }
            Key::Enter | Key::AltEnter => self.submit(key),
            key if self.mode == Mode::Fullscreen && self.viewport_key(key) => {}
            Key::PageUp | Key::PageDown => {
                let rows = self.dock_layout().input_len();
                self.composer.page(key == Key::PageDown, rows);
            }
            _ => return self.composer.key(key),
        }
        true
    }

    fn viewer_key(&mut self, key: Key) -> bool {
        if self.search_key(key) || self.viewport_key(key) {
            return true;
        }
        match key {
            Key::Escape | Key::Ctrl('c' | 'o') => self.set_mode(self.previous),
            Key::ToggleFullscreen => self.set_mode(Mode::Fullscreen),
            Key::Char('o') => self.open_log(),
            Key::Char('[' | ']') => self.step_change(key == Key::Char('[')),
            Key::Char('y') => self.copy_item(),
            Key::Char('r') => self.revise_visible(),
            Key::Up | Key::Down => self.scroll(if key == Key::Up { -1 } else { 1 }),
            _ => return false,
        }
        true
    }

    fn viewport_key(&mut self, key: Key) -> bool {
        match key {
            Key::PageUp | Key::PageDown => {
                let h = self.history_height();
                let n = isize::try_from(h.max(1)).unwrap_or(isize::MAX);
                self.scroll(if key == Key::PageUp { -n } else { n });
            }
            Key::CtrlHome | Key::CtrlUp | Key::CtrlDown => {
                self.set_view_geometry();
                let h = self.history_height();
                let items = self.transcript.items();
                if key == Key::CtrlHome {
                    let n = self.live_rows.len();
                    self.viewport.top(items, n, h);
                } else {
                    self.viewport
                        .prompt(items, &self.live_rows, h, key == Key::CtrlUp);
                }
            }
            Key::CtrlEnd => self.viewport.follow(),
            _ => return false,
        }
        true
    }

    fn clear_or_exit(&mut self, now: Instant) {
        if self
            .last_clear
            .replace(now)
            .is_some_and(|then| now.duration_since(then) < Duration::from_millis(500))
        {
            self.actions.push_front(Action::Exit);
        } else if self.composer.text().is_empty() {
            self.status = Some("Press Ctrl-C twice to exit".into());
        } else {
            self.composer.clear();
            self.status = Some("Cleared draft (Ctrl-C again to exit)".into());
        }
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
        if key == Key::Enter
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
            self.submit_shell(key == Key::Enter);
            return;
        }
        let follow_up = key == Key::AltEnter;
        if !self.can_submit_prompt(follow_up) {
            return;
        }
        if skill {
            self.skill_submit.start(self.composer.rev(), follow_up);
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
        if self.operator && !self.passive && !follow_up {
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
