use super::{Choice, Command, Complete, Key, SKILL, Token};
use crate::Composer;
use crate::app::keys::{BACK, COMPLETE, QUEUE, SEND};

pub(super) enum Response {
    Pass,
    Handled,
    Run(&'static Command),
}

impl Complete {
    pub(super) fn dismiss(&mut self, editor: &Composer) {
        self.token = Token::at(editor);
        self.scan = None;
        self.dismissed = true;
        self.choices.clear();
        self.selected = 0;
        self.invalidate_paint();
    }

    // Completion edits the draft, never the session. Only the application
    // can dispatch a command or interpret a key the popup declined.
    pub(super) fn key(&mut self, editor: &mut Composer, key: Key, visible: usize) -> Response {
        if visible == 0 {
            return Response::Pass;
        }
        let visible = self.visible(visible);
        match key {
            BACK => self.dismiss(editor),
            _ if self.choices.is_empty() => return Response::Pass,
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => {
                self.window
                    .reveal(self.selected, self.choices.len(), visible);
                let last = self.choices.len() - 1;
                let i = match key {
                    Key::PageUp => self.selected.saturating_sub(visible),
                    Key::PageDown => (self.selected + visible).min(last),
                    Key::Up if self.selected == 0 => last,
                    Key::Up => self.selected - 1,
                    _ if self.selected == last => 0,
                    _ => self.selected + 1,
                };
                if i != self.selected {
                    self.invalidate_paint();
                    self.selected = i;
                    self.args.moved = true;
                }
                self.window
                    .reveal(self.selected, self.choices.len(), visible);
            }
            COMPLETE | SEND | QUEUE => match self.choices[self.selected] {
                Choice::Argument(i) => {
                    if key == SEND && !self.args.moved {
                        return Response::Pass;
                    }
                    let Some(Token::Argument(command, _)) = self.token else {
                        return Response::Pass;
                    };
                    let mut text = self.args.matches[i].clone();
                    if key == COMPLETE {
                        text.push(' ');
                    }
                    editor.replace(command.len() + 1..editor.text().len(), &text);
                    self.dismiss(editor);
                }
                Choice::Command(cmd) => {
                    if key == SEND {
                        return Response::Run(cmd);
                    } else {
                        let text = if key == COMPLETE || cmd.args {
                            format!("{} ", cmd.name)
                        } else {
                            cmd.name.into()
                        };
                        editor.replace(0..editor.text().len(), &text);
                        if !cmd.args {
                            self.dismiss(editor);
                        }
                    }
                }
                Choice::Skill(i) => {
                    if key != COMPLETE {
                        // Only the typed name may submit. Tab accepts a suggestion.
                        return Response::Pass;
                    }
                    if let Some(skill) = self.skills().get(i) {
                        editor.replace(0..editor.text().len(), &format!("{SKILL}{} ", skill.name));
                    }
                }
                Choice::File(i) => {
                    if let (Some(Token::File { range, .. }), Some(path)) = (
                        &self.token,
                        self.files.as_ref().and_then(|files| files.get(i)),
                    ) && self
                        .choice
                        .visible()
                        .is_some_and(|p| p.range == *range && p.path == *path)
                    {
                        if path.ends_with('/') {
                            let mut text = self.directory_reference(path);
                            // An open quote would make the next completion
                            // consume the rest of this line as part of the path.
                            let close = range.end < editor.text().len() && text.starts_with("@\"");
                            if close {
                                text.push('"');
                            }
                            editor.replace(range.clone(), &text);
                            if close {
                                editor.key(Key::Left);
                            }
                        } else {
                            let mut range = range.clone();
                            let tail = &editor.text()[range.end..];
                            let mut text = self.file_reference(path);
                            if tail.starts_with(' ') && range.end < editor.unfolded_range().end {
                                range.end += 1;
                                text.push(' ');
                            } else if tail.is_empty() {
                                text.push(' ');
                            }
                            editor.replace(range, &text);
                            self.dismiss(editor);
                        }
                    }
                }
            },
            _ => return Response::Pass,
        }
        Response::Handled
    }
}
