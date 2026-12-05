use super::{Action, Intent, Mode, TuiApp};
use crate::Key;

impl TuiApp {
    pub(super) fn key(&mut self, key: Key) -> bool {
        match key {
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
            _ if self.mode != Mode::Viewer => return self.composer.key(key),
            _ => return false,
        }
        true
    }

    pub(super) fn scroll(&mut self, by: isize) {
        self.viewport.set_geometry(self.size.0, true);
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
            h
        } else {
            h.saturating_sub(1 + self.composer.visible_rows(h.div_ceil(2)))
        }
    }

    fn submit(&mut self, key: Key) {
        if self.composer.text().trim().is_empty() {
            return;
        }
        let text = self.composer.take();
        self.status = None;
        if text.trim() == "/resume" {
            self.actions.push_back(Action::Resume);
            return;
        }
        if (self.active.is_none() && !self.compacting && !self.stopping) || self.passive {
            match text.trim() {
                "/quit" | "/exit" => {
                    self.actions.push_back(Action::Exit);
                    return;
                }
                "/clear" => return,
                _ => {}
            }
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
