use super::{Choice, Command, Complete, Key, SKILL, Token};
use crate::Composer;
use crate::app::keys::{BACK, COMPLETE, QUEUE, SEND};

fn replace_command(editor: &mut Composer, skip: usize, value: &str) {
    let end = editor.text().len();
    let start = end - editor.text().trim_start().len();
    editor.replace(start + skip..end, value);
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
    pub(super) fn key(&mut self, editor: &mut Composer, key: Key, visible: usize) -> bool {
        // An explicit file reference owns submission even while scanning, with
        // no hits, or when a resize leaves no room to paint a suggestion.
        if matches!(key, SEND | QUEUE) && (visible == 0 || self.choices.is_empty()) {
            return self.file_open();
        }
        if visible == 0 {
            return false;
        }
        // Only the command actually in the editor may execute. Enter on a
        // prefix edits the draft, even when there's only one suggestion.
        if matches!(key, SEND | QUEUE)
            && let Some(Token::Slash(name)) = &self.token
            && (self.template(name).is_some()
                || key == SEND && Command::ALL.iter().any(|cmd| cmd.name == name))
        {
            return false;
        }
        let visible = self.visible(visible);
        match key {
            BACK => self.dismiss(editor),
            _ if self.choices.is_empty() => return false,
            _ if let Some(i) =
                ion_tui::list::navigate(key, Some(self.selected), self.choices.len(), visible) =>
            {
                self.window
                    .reveal(self.selected, self.choices.len(), visible);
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
                        return false;
                    }
                    let Some(Token::Argument(command, _)) = self.token else {
                        return false;
                    };
                    let mut text = self.args.matches[i].clone();
                    if key == COMPLETE {
                        text.push(' ');
                    }
                    replace_command(editor, command.len() + 1, &text);
                    self.dismiss(editor);
                }
                Choice::Command(cmd) if cmd.name == SKILL => replace_command(editor, 0, SKILL),
                Choice::Command(cmd) => {
                    let text = if key == COMPLETE || cmd.args {
                        format!("{} ", cmd.name)
                    } else {
                        cmd.name.into()
                    };
                    replace_command(editor, 0, &text);
                    if !cmd.args {
                        self.dismiss(editor);
                    }
                }
                Choice::Template(i) => {
                    let name = &self.prompts.templates[i].name;
                    replace_command(editor, 0, &format!("/{name} "));
                }
                Choice::Skill(i) => {
                    if key != COMPLETE {
                        // Only the typed name may submit. Tab accepts a suggestion.
                        return false;
                    }
                    if let Some(skill) = self.skills().get(i) {
                        replace_command(editor, 0, &format!("{SKILL}{} ", skill.name));
                    }
                }
                Choice::File(i) => {
                    if let (Some(Token::File { range, .. }), Some(path)) =
                        (&self.token, self.paths().get(i))
                        && self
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
            _ => return false,
        }
        true
    }
}
