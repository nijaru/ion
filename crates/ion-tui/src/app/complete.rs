use std::ops::Range;

use crate::{
    Color, Frame, Key, Style,
    view::style::{BOLD, DIM},
};

use super::{TuiApp, TuiHost, commands::Command};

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
        let before = &text[..caret];
        let word = before.rsplit(char::is_whitespace).next()?;
        let query = word.strip_prefix('@')?;
        let end = text[caret..]
            .find(char::is_whitespace)
            .map_or(text.len(), |n| caret + n);
        Some(Self::File {
            range: caret - word.len()..end,
            query: query.into(),
        })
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
    files: Option<Vec<String>>,
    choices: Vec<Choice>,
    selected: usize,
}

impl Complete {
    pub fn len(&self) -> usize {
        self.choices.len().min(ROWS)
    }

    pub fn paint(&self, frame: &mut Frame, rows: Range<u16>) {
        let start = (self.selected + 1).saturating_sub(rows.len());
        let w = frame.size().0;
        for (y, (i, choice)) in rows.zip(self.choices.iter().enumerate().skip(start)) {
            let selected = i == self.selected;
            let style = if selected {
                Style {
                    fg: Some(Color::Cyan),
                    ..BOLD
                }
            } else {
                Style::default()
            };
            frame.put_str(0, y, if selected { "› " } else { "  " }, style);
            match choice {
                Choice::Command(cmd) => {
                    frame.put_str(2, y, cmd.name, style);
                    frame.put_str(13, y, cmd.description, DIM);
                }
                Choice::File(i) => {
                    if let Some(path) = self.files.as_ref().and_then(|files| files.get(*i)) {
                        frame.put_str_width(2, y, &format!("@{path}"), style, w.saturating_sub(2));
                    }
                }
            }
        }
    }
}

impl TuiApp {
    pub(super) fn dismiss_complete(&mut self) {
        self.complete.token = Token::at(self.composer.text(), self.composer.caret());
        self.complete.choices.clear();
        self.complete.selected = 0;
    }

    pub(super) fn update_complete(&mut self, host: &impl TuiHost) {
        let token = Token::at(self.composer.text(), self.composer.caret());
        let c = &mut self.complete;
        if c.token == token {
            return;
        }
        c.choices = match &token {
            Some(Token::Slash(prefix)) => Command::ALL
                .iter()
                .filter(|cmd| cmd.name.starts_with(prefix))
                .map(Choice::Command)
                .collect(),
            Some(Token::File { query, .. }) => {
                let files = c.files.get_or_insert_with(|| host.workspace_files());
                let query = query.to_lowercase();
                let mut hits: Vec<_> = files
                    .iter()
                    .enumerate()
                    .filter_map(|(i, path)| Some((score(path, &query)?, path, i)))
                    .collect();
                hits.sort_unstable();
                hits.into_iter()
                    .take(ROWS)
                    .map(|(_, _, i)| Choice::File(i))
                    .collect()
            }
            None => Vec::new(),
        };
        c.token = token;
        c.selected = 0;
    }

    pub(super) fn complete_key(&mut self, key: Key) -> bool {
        if !matches!(
            key,
            Key::Escape | Key::Up | Key::Down | Key::Tab | Key::Enter
        ) || self.complete.choices.is_empty()
            || self.composer_layout().popup.is_empty()
        {
            return false;
        }
        let c = &mut self.complete;
        match key {
            Key::Escape => c.choices.clear(),
            Key::Up => c.selected = c.selected.saturating_sub(1),
            Key::Down => c.selected = (c.selected + 1).min(c.choices.len() - 1),
            Key::Tab | Key::Enter => match c.choices[c.selected] {
                Choice::Command(cmd) => {
                    self.composer.take();
                    if key == Key::Enter {
                        self.status = None;
                        self.command(cmd.name);
                    } else {
                        self.composer.insert(cmd.name);
                        if cmd.args {
                            self.composer.insert(" ");
                        }
                    }
                }
                Choice::File(i) => {
                    if let (Some(Token::File { range, .. }), Some(path)) =
                        (&c.token, c.files.as_ref().and_then(|files| files.get(i)))
                    {
                        let mut range = range.clone();
                        range.end +=
                            usize::from(self.composer.text()[range.end..].starts_with(' '));
                        self.composer.replace(range, &format!("@{path} "));
                    }
                }
            },
            _ => return false,
        }
        true
    }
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
