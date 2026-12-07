use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use ion_runtime::Notice;

use super::{Action, Mode, TuiApp, TuiError, commands::Setting};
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
            self.check_literal_draft();
            if self.menu.is_some() || self.mode != mode {
                self.complete.invalidate_paint();
            }
            if pasted || self.literal_draft.as_deref() == Some(self.composer.text()) {
                self.dismiss_complete();
            } else {
                self.update_complete();
            }
            self.scheduler.immediate();
        }
        Ok(())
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
            if moved
                || (!menu && self.menu.is_some())
                || matches!(self.actions.front(), Some(Action::Exit | Action::Interrupt))
                || matches!(
                    self.actions.back(),
                    Some(
                        Action::New
                            | Action::Switch(_)
                            | Action::EditDraft
                            | Action::ShowLogin
                            | Action::ShowLogout
                            | Action::Login(_)
                            | Action::Logout(_)
                            | Action::Think(_)
                            | Action::SaveUiPrefs(_)
                            | Action::CycleModel { .. }
                    )
                )
            {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn key(&mut self, key: Key) -> bool {
        if key != Key::Ctrl('c') {
            self.last_clear = None;
        }
        if self.log_key(key) {
            return true;
        }
        if key == Key::Ctrl('t') {
            self.toggle_setting(Setting::ShowThinking);
            return true;
        }
        if self.menu_key(key) {
            return true;
        }
        if self.mode == Mode::Viewer {
            if self.search_key(key) {
                return true;
            }
        } else if self.complete_key(key) {
            return true;
        }
        if key == Key::Escape && self.file_scan().is_some() {
            self.dismiss_complete();
        }
        match key {
            Key::Ctrl('l') if self.mode != Mode::Viewer => self.start_models(""),
            Key::Ctrl('p') | Key::CtrlShift('p') | Key::AltChar('p')
                if self.mode != Mode::Viewer =>
            {
                self.actions.push_back(Action::CycleModel {
                    backward: key != Key::Ctrl('p'),
                });
            }
            Key::AltUp if self.mode != Mode::Viewer => self.dequeue(),
            Key::Ctrl('g') if self.mode != Mode::Viewer => {
                self.actions.push_back(Action::EditDraft)
            }
            Key::ShiftTab if self.mode != Mode::Viewer => self.cycle_thinking(),
            Key::Escape | Key::Ctrl('c') if self.mode == Mode::Viewer => {
                self.set_mode(self.previous);
            }
            Key::Escape if self.busy() => self.request_stop(),
            Key::Ctrl('c') => self.clear_or_exit(Instant::now()),
            Key::Ctrl('-' | 'z') if self.mode != Mode::Viewer => {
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
            Key::Ctrl('o') if self.mode == Mode::Viewer => self.set_mode(self.previous),
            Key::Ctrl('o') => self.set_mode(Mode::Viewer),
            Key::ToggleFullscreen => {
                let mode = if self.mode == Mode::Fullscreen {
                    Mode::Inline
                } else {
                    Mode::Fullscreen
                };
                self.set_mode(mode);
            }
            Key::Enter | Key::AltEnter if self.mode != Mode::Viewer => {
                self.submit(key);
            }
            Key::PageUp | Key::PageDown if self.mode != Mode::Inline => {
                let h = self.history_height();
                let n = isize::try_from(h.max(1)).unwrap_or(isize::MAX);
                self.scroll(if key == Key::PageUp { -n } else { n });
            }
            Key::Char('o') if self.mode == Mode::Viewer => self.open_log(),
            Key::Up | Key::Down if self.mode == Mode::Viewer => {
                self.scroll(if key == Key::Up { -1 } else { 1 });
            }
            Key::CtrlHome if self.mode != Mode::Inline => self.scroll(isize::MIN),
            Key::CtrlEnd if self.mode != Mode::Inline => self.viewport.follow(),
            _ if self.mode != Mode::Viewer => return self.composer.key(key),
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
        self.viewport.scroll_items(
            self.transcript.items(),
            self.live_rows.slices().iter().map(|rows| rows.len()).sum(),
            h,
            by,
        );
    }

    pub(super) fn history_height(&mut self) -> usize {
        self.dock_layout().live.len()
    }

    fn submit(&mut self, key: Key) {
        if self.composer.text().trim().is_empty() {
            return;
        }
        let text = self.composer.text();
        let literal = self.literal_draft.as_deref() == Some(text) || self.composer.literal_bang();
        let start = text.len() - text.trim_start().len();
        let escaped = !literal && text[start..].starts_with("//");
        if !literal && !escaped && text[start..].starts_with('/') {
            let text = self.composer.take();
            self.status = None;
            self.run_command(&text[start..]);
            return;
        }
        if self.shell_draft().is_some() {
            self.submit_shell(key == Key::Enter);
            return;
        }
        if self.operator && !self.passive && key == Key::Enter {
            self.status = Some("Shell command running · Alt-Enter to queue · Esc to stop".into());
            return;
        }
        if self
            .footer
            .settings
            .as_ref()
            .is_some_and(|s| !s.model_available)
        {
            self.status = Some("No model configured; run /login and /model".into());
            return;
        }
        if self.passive && self.starting == super::turns::Admission::Idle {
            self.status = Some("Turn paused; run /recover or /new".into());
            return;
        }
        let mut text = self.composer.take();
        self.status = None;
        self.literal_draft = None;
        if escaped {
            text.remove(start);
        }
        self.queue_prompt(text, key == Key::AltEnter);
    }

    pub(super) fn hold_prompt(&mut self, text: &str) {
        self.composer.paste(text);
        self.composer.protect_bang();
        self.literal_draft = Some(self.composer.text().into());
    }

    pub(super) fn check_literal_draft(&mut self) {
        if self.literal_draft.as_deref() != Some(self.composer.text()) {
            self.literal_draft = None;
        }
    }
}
