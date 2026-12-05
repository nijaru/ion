use std::{
    borrow::Cow,
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    Frame, Key,
    list::{ListRow, Window, paint_list},
};

use super::{Mode, TuiApp, commands::Command};

const ROWS: usize = 6;

#[derive(Clone, Eq, PartialEq)]
enum Token {
    Slash(String),
    File { range: Range<usize>, query: String },
}

impl Token {
    fn at(text: &str, caret: usize) -> Option<Self> {
        if text.starts_with('/') && !text.starts_with("//") && !text.contains(char::is_whitespace) {
            return Some(Self::Slash(text.into()));
        }
        let line = text[..caret].rfind('\n').map_or(0, |i| i + 1);
        let mut chars = text[line..]
            .char_indices()
            .map(|(i, c)| (line + i, c))
            .peekable();
        let mut boundary = true;
        while let Some((i, c)) = chars.next() {
            if i >= caret {
                break;
            }
            if c != '@' || !boundary {
                boundary = c.is_whitespace() || matches!(c, '(' | '[' | '{' | '\'' | '"');
                continue;
            }

            let quoted = chars.next_if(|&(_, c)| c == '"').is_some();
            let mut end = i + 1 + usize::from(quoted);
            let mut query = String::new();
            while let Some((j, c)) =
                chars.next_if(|&(_, c)| c != '\n' && (quoted || !c.is_whitespace()))
            {
                end = j + c.len_utf8();
                if quoted && c == '"' {
                    break;
                }
                let (j, c) = if quoted && c == '\\' {
                    chars
                        .next_if(|&(_, c)| matches!(c, '\\' | '"'))
                        .unwrap_or((j, c))
                } else {
                    (j, c)
                };
                end = j + c.len_utf8();
                if j < caret {
                    query.push(c);
                }
            }
            if caret <= end {
                return Some(Self::File {
                    range: i..end,
                    query,
                });
            }
            boundary = false;
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Choice {
    Command(&'static Command),
    File(usize),
}

#[derive(Default)]
pub(super) struct Complete {
    token: Option<Token>,
    cwd: Option<PathBuf>,
    files: Option<Vec<String>>,
    scan: Option<u64>,
    scan_id: u64,
    dismissed: bool,
    choices: Vec<Choice>,
    selected: usize,
    window: Window,
}

impl Complete {
    pub(super) fn len(&self) -> usize {
        self.choices
            .len()
            .min(ROWS)
            .max(usize::from(self.empty_text().is_some()))
    }

    fn is_loading(&self) -> bool {
        self.scan.is_some() && self.files.is_none()
    }

    fn empty_text(&self) -> Option<&'static str> {
        if self.is_loading() {
            Some("Searching files…")
        } else if !self.dismissed
            && self.choices.is_empty()
            && self.files.is_some()
            && matches!(self.token, Some(Token::File { .. }))
        {
            Some("No matching files")
        } else {
            None
        }
    }

    pub(super) fn paint(&mut self, frame: &mut Frame, area: Range<u16>) {
        let range = self
            .window
            .reveal(self.selected, self.choices.len(), area.len());
        let entries: Vec<_> = self.choices[range.clone()]
            .iter()
            .map(|choice| match choice {
                Choice::Command(cmd) => (Cow::Borrowed(cmd.name), Some(cmd.description), false),
                Choice::File(i) => {
                    let path = &self.files.as_deref().unwrap_or_default()[*i];
                    (Cow::Owned(format!("@{path}")), None, true)
                }
            })
            .collect();
        let rows: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(i, (label, detail, elide_left))| ListRow {
                label,
                detail: *detail,
                selected: range.start + i == self.selected,
                available: true,
                active: false,
                elide_left: *elide_left,
            })
            .collect();
        paint_list(frame, area, 0, &rows, self.empty_text());
    }

    fn selected_file(&self) -> Option<&str> {
        match self.choices.get(self.selected)? {
            Choice::File(i) => self.files.as_ref()?.get(*i).map(String::as_str),
            Choice::Command(_) => None,
        }
    }

    fn rebuild(&mut self, selected: Option<&str>) {
        self.selected = 0;
        self.choices = match &self.token {
            Some(Token::Slash(prefix)) => Command::ALL
                .iter()
                .filter(|cmd| cmd.name.starts_with(prefix))
                .map(Choice::Command)
                .collect(),
            Some(Token::File { query, .. }) => {
                let Some(files) = &self.files else {
                    self.choices.clear();
                    return;
                };
                let query = query.to_lowercase();
                let mut hits: Vec<_> = files
                    .iter()
                    .enumerate()
                    .filter_map(|(i, path)| Some((score(path, &query)?, path, i)))
                    .collect();
                hits.sort_unstable();
                if let Some(path) = selected {
                    self.selected = hits.iter().position(|&(_, p, _)| p == path).unwrap_or(0);
                }
                hits.into_iter().map(|(_, _, i)| Choice::File(i)).collect()
            }
            None => Vec::new(),
        };
    }
}

impl TuiApp {
    pub(super) fn dismiss_complete(&mut self) {
        let c = &mut self.complete;
        c.token = Token::at(self.composer.text(), self.composer.caret());
        c.scan = None;
        c.dismissed = true;
        c.choices.clear();
        c.selected = 0;
        self.scheduler.immediate();
    }

    pub(super) fn update_complete(&mut self) {
        if self.mode == Mode::Viewer || self.menu.is_some() {
            return;
        }
        let token = Token::at(self.composer.text(), self.composer.caret());
        let cwd = self.footer.settings.as_ref().map(|s| s.cwd.as_path());
        let c = &mut self.complete;
        let moved = c.cwd.as_deref() != cwd;
        if moved {
            c.cwd = cwd.map(Path::to_path_buf);
            c.files = None;
            c.scan = None;
        }
        if c.token == token && (!moved || c.dismissed) {
            if moved {
                c.choices.clear();
            }
            return;
        }
        match &token {
            Some(Token::File { range, .. }) => {
                let same = matches!(&c.token, Some(Token::File { range: old, .. }) if old.start == range.start);
                if cwd.is_some() && (moved || c.dismissed || !same) {
                    c.scan_id += 1;
                    c.scan = Some(c.scan_id);
                }
            }
            _ => c.scan = None,
        }
        c.dismissed = false;
        c.token = token;
        c.rebuild(None);
    }

    pub(super) fn file_scan(&self) -> Option<(u64, &Path)> {
        let cwd = self.footer.settings.as_ref()?.cwd.as_path();
        (self.complete.cwd.as_deref() == Some(cwd)).then_some((self.complete.scan?, cwd))
    }

    pub(super) fn files_loaded(&mut self, id: u64, files: Vec<String>) {
        if self.file_scan().is_some_and(|(scan, _)| scan == id) {
            let c = &mut self.complete;
            let selected = c.selected_file().map(str::to_owned);
            c.scan = None;
            c.files = Some(files);
            c.rebuild(selected.as_deref());
            self.scheduler.immediate();
        }
    }

    pub(super) fn complete_key(&mut self, key: Key) -> bool {
        if !matches!(
            key,
            Key::Escape | Key::Up | Key::Down | Key::Tab | Key::Enter
        ) || self.complete.choices.is_empty()
        {
            return false;
        }
        let visible = self.dock_layout().popup_len();
        if visible == 0 {
            return false;
        }
        let c = &mut self.complete;
        match key {
            Key::Escape => self.dismiss_complete(),
            Key::Up | Key::Down => {
                c.window.reveal(c.selected, c.choices.len(), visible);
                c.selected = if key == Key::Up {
                    c.selected.saturating_sub(1)
                } else {
                    (c.selected + 1).min(c.choices.len() - 1)
                };
                c.window.reveal(c.selected, c.choices.len(), visible);
            }
            Key::Tab | Key::Enter => match c.choices[c.selected] {
                Choice::Command(cmd) => {
                    if key == Key::Enter {
                        self.composer.take();
                        self.status = None;
                        self.command(cmd.name);
                    } else {
                        let text = if cmd.args {
                            format!("{} ", cmd.name)
                        } else {
                            cmd.name.into()
                        };
                        self.composer
                            .replace_atomic(0..self.composer.text().len(), &text);
                    }
                }
                Choice::File(i) => {
                    if let (Some(Token::File { range, .. }), Some(path)) =
                        (&c.token, c.files.as_ref().and_then(|files| files.get(i)))
                    {
                        let mut range = range.clone();
                        range.end +=
                            usize::from(self.composer.text()[range.end..].starts_with(' '));
                        self.composer.replace_atomic(range, &reference(path));
                    }
                }
            },
            _ => return false,
        }
        true
    }
}

fn reference(path: &str) -> String {
    if !path.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'')) {
        return format!("@{path} ");
    }
    let mut text = String::from("@\"");
    for c in path.chars() {
        if matches!(c, '"' | '\\') {
            text.push('\\');
        }
        text.push(c);
    }
    text.push_str("\" ");
    text
}

fn score(path: &str, query: &str) -> Option<(u8, usize, usize)> {
    let path = path.to_lowercase();
    let base = path.rsplit('/').next()?;
    if base.starts_with(query) {
        return Some((0, base.len(), path.len()));
    }
    if path.starts_with(query) {
        return Some((1, 0, path.len()));
    }
    if let Some(at) = path.find(query) {
        return Some((2, at, path.len()));
    }
    let mut chars = path.chars();
    let mut gap = 0;
    for c in query.chars() {
        gap += chars.position(|p| p == c)?;
    }
    Some((3, gap, path.len()))
}

#[cfg(test)]
mod tests;
