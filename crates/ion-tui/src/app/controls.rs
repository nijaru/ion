use super::{Action, Intent, Mode, TuiApp};
use crate::Key;

impl TuiApp {
    pub(super) fn key(&mut self, key: Key) -> bool {
        if self.menu_key(key) {
            return true;
        }
        match key {
            Key::Ctrl('t') => self.thinking = !self.thinking,
            Key::Ctrl('p') if self.mode != Mode::Viewer => self.command("/model"),
            Key::ShiftTab if self.mode != Mode::Viewer => self.cycle_thinking(),
            Key::Escape if self.mode == Mode::Viewer => self.set_mode(self.previous),
            Key::Ctrl('c') | Key::Escape if self.stopping => {}
            Key::Ctrl('c') | Key::Escape if self.active.is_some() || self.compacting => {
                self.stopping = true;
                self.actions.push_back(Action::Interrupt);
            }
            Key::Ctrl('c') if !self.composer.text().is_empty() => {
                self.composer.take();
                self.status = Some("Cleared draft (Ctrl-C again to exit)".into());
            }
            Key::Ctrl('c') => self.actions.push_back(Action::Exit),
            Key::Ctrl('d') if self.composer.text().is_empty() => {
                self.actions.push_back(Action::Exit)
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
            Key::Up | Key::Down if self.mode == Mode::Viewer => {
                self.scroll(if key == Key::Up { -1 } else { 1 });
            }
            Key::End if self.mode == Mode::Viewer => self.viewport.follow(),
            Key::CtrlEnd if self.mode != Mode::Inline => self.viewport.follow(),
            _ if self.mode != Mode::Viewer => return self.composer.key(key),
            _ => return false,
        }
        true
    }

    pub(super) fn scroll(&mut self, by: isize) {
        self.viewport.set_geometry(self.size.0, true, self.thinking);
        let h = self.history_height();
        self.viewport.scroll(
            self.transcript.items(),
            self.live_rows.slices().iter().map(|rows| rows.len()).sum(),
            h,
            by,
        );
    }

    fn history_height(&mut self) -> usize {
        let h = usize::from(self.size.1);
        if self.mode == Mode::Viewer {
            h.saturating_sub(usize::from(self.viewer_header_rows()))
        } else {
            let rest = (h as u16).saturating_sub(self.input_rows() + self.composer_chrome());
            usize::from(rest) - self.status_rows(rest).len()
        }
    }

    fn submit(&mut self, key: Key) {
        if self.composer.text().trim().is_empty() {
            return;
        }
        let mut text = self.composer.take();
        self.status = None;
        let start = text.len() - text.trim_start().len();
        if text[start..].starts_with("//") {
            text.remove(start);
        } else if text[start..].starts_with('/') {
            self.command(&text[start..]);
            return;
        }
        if self.stopping || self.compacting || (self.active.is_some() && key == Key::AltEnter) {
            self.follow_ups.push_back(text);
            return;
        }
        let intent = match self.active {
            Some(turn) => Intent::Steer(turn),
            None => Intent::Start,
        };
        self.actions.push_back(Action::Submit { intent, text });
    }
}
