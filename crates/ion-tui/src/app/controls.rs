use std::collections::VecDeque;

use ion_runtime::Notice;

use super::{Action, Intent, Mode, TuiApp, TuiError, TuiHost};
use crate::{FrameScheduler, Key, TermEvent};

impl TuiApp {
    pub fn step(&mut self, event: TermEvent, notice: Option<Notice>) -> Result<(), TuiError> {
        self.step_with_host(event, notice, &())
    }

    pub(super) fn step_with_host(
        &mut self,
        event: TermEvent,
        notice: Option<Notice>,
        host: &impl TuiHost,
    ) -> Result<(), TuiError> {
        if let Some(notice) = notice {
            self.notice(notice)?;
        }
        let pasted = matches!(event, TermEvent::Paste(_));
        let changed = match event {
            TermEvent::Key(key) => self.key(key),
            TermEvent::Paste(text) if self.mode != Mode::Viewer => {
                self.composer.insert(&text);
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
            TermEvent::MouseWheel(n) if self.mode != Mode::Inline => {
                self.scroll(isize::from(n) * 3);
                true
            }
            TermEvent::Resize(w, h) => {
                self.resize(w, h);
                true
            }
            _ => false,
        };
        if changed {
            if self.mode != Mode::Viewer && self.menu.is_none() {
                if pasted {
                    self.dismiss_complete();
                } else {
                    self.update_complete(host);
                }
            }
            self.scheduler.immediate();
        }
        Ok(())
    }

    pub(super) fn input(
        &mut self,
        input: &mut VecDeque<TermEvent>,
        host: &impl TuiHost,
    ) -> Result<(), TuiError> {
        for _ in 0..FrameScheduler::INPUT_BATCH {
            let Some(event) = input.pop_front() else {
                break;
            };
            let menu = self.menu.is_some();
            let moved = menu && matches!(event, TermEvent::Key(crate::Key::Up | crate::Key::Down));
            self.step_with_host(event, None, host)?;
            if moved
                || self.actions.back().is_some_and(|action| {
                    matches!(
                        action,
                        Action::Models | Action::Sessions | Action::New | Action::Switch(_)
                    )
                })
            {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn key(&mut self, key: Key) -> bool {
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

    pub(super) fn history_height(&mut self) -> usize {
        let h = usize::from(self.size.1);
        if self.mode == Mode::Viewer {
            h.saturating_sub(usize::from(self.viewer_header_rows()))
        } else {
            let layout = self.composer_layout();
            usize::from(layout.popup.start) - self.status_rows(layout.status_room()).len()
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
