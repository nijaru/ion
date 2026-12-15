use std::{
    borrow::Cow,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    Frame, Key, ShadowDiff,
    list::{ListRow, Window, paint_list},
};

use super::{
    Mode, TuiApp,
    commands::{Command, SKILL},
};

mod arguments;

const ROWS: usize = 5;
// Completion and modal pickers share the frame's acknowledgment slot.
static NEXT_PAINT: AtomicU64 = AtomicU64::new(1 << 63);

fn terminates(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '`' | ',' | ';' | ':' | '\'' | '"'
        )
}

#[derive(Clone, Eq, PartialEq)]
enum Token {
    Slash(String),
    Argument(&'static str, String),
    Skill(String),
    File { range: Range<usize>, query: String },
}

impl Token {
    fn at(text: &str, caret: usize) -> Option<Self> {
        if caret == text.len()
            && let Some((name, query)) = text.split_once(' ')
            && !query.contains(['\n', '\r'])
            && let Some(cmd) = Command::ALL.iter().find(|cmd| cmd.name == name)
            && matches!(cmd.name, "/model" | "/thinking" | "/login" | "/logout")
        {
            return Some(Self::Argument(cmd.name, query.trim_start().into()));
        }
        if text.starts_with('/') && !text.starts_with("//") && !text.contains(char::is_whitespace) {
            return Some(match text.strip_prefix(SKILL) {
                Some(name) => Self::Skill(name.into()),
                None => Self::Slash(text.into()),
            });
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
                boundary = terminates(c) || c == '=';
                continue;
            }

            let quoted = chars.next_if(|&(_, c)| c == '"').is_some();
            let mut end = i + 1 + usize::from(quoted);
            let mut query = String::new();
            while let Some((j, c)) = chars.next_if(|&(_, c)| {
                c != '\n'
                    && (quoted || !c.is_whitespace() && !matches!(c, '\'' | '"' | '`' | '<' | '>'))
            }) {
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
            if !quoted {
                end = i + 1 + text[i + 1..end].trim_end_matches(terminates).len();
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
    Argument(usize),
    File(usize),
    Skill(usize),
}

struct Painted {
    range: Range<usize>,
    path: String,
}

#[derive(Default)]
pub(super) struct Complete {
    token: Option<Token>,
    args: arguments::Arguments,
    skills: Option<Result<Vec<super::SkillCommand>, String>>,
    cwd: Option<PathBuf>,
    cwd_gen: u64,
    files: Option<Vec<String>>,
    file_query: String,
    scan: Option<u64>,
    scan_id: u64,
    dismissed: bool,
    choices: Vec<Choice>,
    selected: usize,
    window: Window,
    pending: Option<(u64, Painted)>,
    painted: Option<Painted>,
}

impl Complete {
    pub(super) fn len(&self) -> usize {
        self.choices
            .len()
            .min(ROWS + 1)
            .max(usize::from(self.empty_text().is_some()))
    }

    pub(super) fn skill_scan(&self, submit: bool) -> Option<(u64, &Path)> {
        (self.skills.is_none()
            && (submit || !self.dismissed && matches!(self.token, Some(Token::Skill(_)))))
        .then_some((self.cwd_gen, self.cwd.as_deref()?))
    }

    pub(super) fn skill(&self, name: &str) -> Option<Result<Option<super::SkillCommand>, &str>> {
        Some(match self.skills.as_ref()? {
            Ok(rows) => Ok(rows.iter().find(|s| s.name == name).cloned()),
            Err(err) => Err(err),
        })
    }

    fn skills(&self) -> &[super::SkillCommand] {
        self.skills
            .as_ref()
            .and_then(|res| res.as_deref().ok())
            .unwrap_or_default()
    }

    fn is_loading(&self) -> bool {
        self.scan.is_some() && (self.files.is_none() || self.choices.is_empty())
    }

    fn empty_text(&self) -> Option<&'static str> {
        if self.is_loading() {
            Some("Searching files…")
        } else if !self.dismissed
            && self.choices.is_empty()
            && matches!(self.token, Some(Token::Skill(_)))
        {
            Some(match &self.skills {
                None => "Loading skills…",
                Some(Ok(_)) => "No matching skills",
                Some(Err(_)) => "Skill list unavailable",
            })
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

    fn visible(&self, height: usize) -> usize {
        if height >= 3 && self.choices.len() > height || height > ROWS {
            height - 1
        } else {
            height
        }
    }

    pub(super) fn paint(&mut self, frame: &mut Frame, mut area: Range<u16>) {
        if self.visible(area.len()) < area.len() {
            area.end -= 1;
            let count = format!("{}/{}", self.selected + 1, self.choices.len());
            frame.put_str(
                crate::display::margin(frame.size().0) + 2,
                area.end,
                &count,
                crate::view::style::DIM,
            );
        }
        let range = self
            .window
            .reveal(self.selected, self.choices.len(), area.len());
        if matches!(self.token, Some(Token::Argument("/model", _))) && !range.is_empty() {
            for (y, i) in area.zip(range) {
                self.args.models.paint(
                    frame,
                    y,
                    super::model_list::Entry {
                        id: &self.args.matches[i],
                        mark: "",
                        note: "",
                        current: false,
                        selected: i == self.selected,
                        available: true,
                    },
                );
            }
            return;
        }
        let entries: Vec<_> = self.choices[range.clone()]
            .iter()
            .map(|choice| match choice {
                Choice::Argument(i) => (Cow::Borrowed(self.args.matches[*i].as_str()), None, true),
                Choice::Command(cmd) => (Cow::Borrowed(cmd.name), Some(cmd.description), false),
                Choice::Skill(i) => {
                    let skill = &self.skills()[*i];
                    (Cow::Owned(format!("{SKILL}{}", skill.name)), None, false)
                }
                Choice::File(i) => {
                    let path = &self.files.as_deref().unwrap_or_default()[*i];
                    (Cow::Owned(self.file_reference(path)), None, true)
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
        paint_list(
            frame,
            area,
            crate::display::margin(frame.size().0),
            &rows,
            self.empty_text(),
        );
        if frame.size().0 > 2
            && range.contains(&self.selected)
            && let Some(Token::File { range, .. }) = &self.token
            && let Some(path) = self.selected_file()
        {
            let id = NEXT_PAINT.fetch_add(1, Ordering::Relaxed);
            frame.picker = Some(id);
            self.pending = Some((
                id,
                Painted {
                    range: range.clone(),
                    path: path.into(),
                },
            ));
        } else {
            self.invalidate_paint();
        }
    }

    pub(super) fn acknowledge<W: Write>(&mut self, out: &ShadowDiff<W>) {
        if self
            .pending
            .as_ref()
            .is_some_and(|(id, _)| out.shadow().and_then(|frame| frame.picker) == Some(*id))
        {
            self.painted = self.pending.take().map(|(_, painted)| painted);
        }
    }

    pub(super) fn invalidate_paint(&mut self) {
        self.pending = None;
        self.painted = None;
    }

    fn file_reference(&self, path: &str) -> String {
        reference(&self.reference_path(path))
    }

    fn directory_reference(&self, path: &str) -> String {
        let path = self.reference_path(path);
        let quote = path.contains(terminates);
        let mut text = String::from("@");
        if quote {
            text.push('"');
        }
        for c in path.chars() {
            if quote && matches!(c, '"' | '\\') {
                text.push('\\');
            }
            text.push(c);
        }
        text
    }

    fn reference_path(&self, path: &str) -> String {
        let relative =
            matches!(&self.token, Some(Token::File { query, .. }) if query.starts_with("./"));
        // Keep literal @ names distinct from mention syntax in the submitted prompt.
        if relative || path.starts_with('@') || path == "~" || path.starts_with("~/") {
            format!("./{path}")
        } else {
            path.into()
        }
    }

    pub(super) fn selected_file(&self) -> Option<&str> {
        match self.choices.get(self.selected)? {
            Choice::File(i) => self.files.as_ref()?.get(*i).map(String::as_str),
            Choice::Command(_) | Choice::Skill(_) | Choice::Argument(_) => None,
        }
    }

    fn rebuild(&mut self, selected: Option<&str>) {
        self.invalidate_paint();
        self.selected = 0;
        self.choices = match &self.token {
            Some(Token::Skill(name)) => self
                .skills()
                .iter()
                .enumerate()
                .filter(|(_, skill)| skill.name.starts_with(name))
                .map(|(i, _)| Choice::Skill(i))
                .collect(),
            Some(Token::Argument(command, query)) => self.args.filter(command, query),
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
                let query = query.strip_prefix("./").unwrap_or(query);
                let (base, leaf) = query.split_at(query.rfind('/').map_or(0, |i| i + 1));
                let leaf = leaf.to_lowercase();
                let mut hits: Vec<_> = files
                    .iter()
                    .enumerate()
                    .filter_map(|(i, path)| {
                        let relative = path.strip_prefix(base)?;
                        if relative.is_empty() {
                            return None;
                        }
                        Some((score(relative, &leaf)?, path, i))
                    })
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
        c.invalidate_paint();
        self.scheduler.immediate();
    }

    pub(super) fn invalidate_resources(&mut self) {
        self.complete.cwd = None;
        self.update_complete();
    }

    pub(super) fn update_complete(&mut self) {
        let cwd = self.session.settings.as_ref().map(|s| s.cwd.as_path());
        let c = &mut self.complete;
        let moved = c.cwd.as_deref() != cwd;
        if moved {
            c.cwd = cwd.map(Path::to_path_buf);
            c.cwd_gen += 1;
            c.files = None;
            c.args = arguments::Arguments::default();
            c.scan = None;
            c.skills = None;
            c.choices.clear();
            c.invalidate_paint();
            if !c.dismissed {
                c.token = None;
            }
            self.skill_submit.clear();
        }
        if self.mode == Mode::Viewer || self.menu.is_some() {
            return;
        }
        if self.composer.literal() || self.shell_draft().is_some() {
            self.dismiss_complete();
            return;
        }
        let token = Token::at(self.composer.text(), self.composer.caret());
        let c = &mut self.complete;
        if c.token == token {
            return;
        }
        match &token {
            Some(Token::File { range, query }) => {
                // The host filters every query before its result cap, so leaf edits
                // must refresh the snapshot even when the typed prefix has no slash.
                // Keep the previous snapshot visible until the refreshed scan lands.
                let changed = c.file_query != *query;
                if changed {
                    c.file_query = query.clone();
                }
                let same = matches!(&c.token, Some(Token::File { range: old, .. }) if old.start == range.start);
                if cwd.is_some() && (moved || changed || c.dismissed || !same) {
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

    pub(super) fn skills_loaded(
        &mut self,
        id: u64,
        rows: Result<Vec<super::SkillCommand>, String>,
    ) {
        if self.complete.cwd_gen != id {
            return;
        }
        self.complete.skills = Some(rows.map(|mut rows| {
            rows.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            rows
        }));
        if !self.complete.dismissed && matches!(self.complete.token, Some(Token::Skill(_))) {
            self.complete.rebuild(None);
        }
        self.scheduler.immediate();
    }

    pub(super) fn file_query(&self) -> &str {
        &self.complete.file_query
    }

    pub(super) fn file_scan(&self) -> Option<(u64, &Path)> {
        let cwd = self.session.settings.as_ref()?.cwd.as_path();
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
            Key::Escape
                | Key::Up
                | Key::Down
                | Key::PageUp
                | Key::PageDown
                | Key::Tab
                | Key::Enter
                | Key::AltEnter
        ) || self.complete.len() == 0
        {
            return false;
        }
        let visible = self.dock_layout().popup_len();
        if visible == 0 {
            return false;
        }
        let c = &mut self.complete;
        let visible = c.visible(visible);
        match key {
            Key::Escape => self.dismiss_complete(),
            _ if c.choices.is_empty() => return false,
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => {
                c.window.reveal(c.selected, c.choices.len(), visible);
                let last = c.choices.len() - 1;
                let i = match key {
                    Key::PageUp => c.selected.saturating_sub(visible),
                    Key::PageDown => (c.selected + visible).min(last),
                    Key::Up if c.selected == 0 => last,
                    Key::Up => c.selected - 1,
                    _ if c.selected == last => 0,
                    _ => c.selected + 1,
                };
                if i != c.selected {
                    c.invalidate_paint();
                    c.selected = i;
                    c.args.moved = true;
                }
                c.window.reveal(c.selected, c.choices.len(), visible);
            }
            Key::Tab | Key::Enter | Key::AltEnter => match c.choices[c.selected] {
                Choice::Argument(i) => {
                    if key == Key::Enter && !c.args.moved {
                        return false;
                    }
                    let Some(Token::Argument(command, _)) = c.token else {
                        return false;
                    };
                    self.composer.replace(
                        command.len() + 1..self.composer.text().len(),
                        &c.args.matches[i],
                    );
                    self.dismiss_complete();
                }
                Choice::Command(cmd) => {
                    if key == Key::Enter {
                        self.run_command(cmd, String::new());
                    } else {
                        let text = if cmd.args {
                            format!("{} ", cmd.name)
                        } else {
                            cmd.name.into()
                        };
                        self.composer.replace(0..self.composer.text().len(), &text);
                        if !cmd.args {
                            self.dismiss_complete();
                        }
                    }
                }
                Choice::Skill(i) => {
                    if key != Key::Tab {
                        // Only the typed name may submit. Tab accepts a suggestion.
                        return false;
                    }
                    if let Some(skill) = c.skills().get(i) {
                        self.composer.replace(
                            0..self.composer.text().len(),
                            &format!("{SKILL}{} ", skill.name),
                        );
                    }
                }
                Choice::File(i) => {
                    if let (Some(Token::File { range, .. }), Some(path)) =
                        (&c.token, c.files.as_ref().and_then(|files| files.get(i)))
                        && c.painted
                            .as_ref()
                            .is_some_and(|p| p.range == *range && p.path == *path)
                    {
                        if path.ends_with('/') {
                            let text = c.directory_reference(path);
                            self.composer.replace(range.clone(), &text);
                        } else {
                            let mut range = range.clone();
                            let tail = &self.composer.text()[range.end..];
                            let mut text = c.file_reference(path);
                            if tail.starts_with(' ') {
                                range.end += 1;
                                text.push(' ');
                            } else if tail.is_empty() {
                                text.push(' ');
                            }
                            self.composer.replace(range, &text);
                            self.dismiss_complete();
                        }
                    }
                }
            },
            _ => return false,
        }
        true
    }
}

fn reference(path: &str) -> String {
    // A completed path at the start of a draft must not become a shell or slash command.
    if !path.starts_with(['!', '/']) && !path.contains(terminates) {
        return path.to_owned();
    }
    let mut text = String::from("\"");
    for c in path.chars() {
        if matches!(c, '"' | '\\') {
            text.push('\\');
        }
        text.push(c);
    }
    text.push('"');
    text
}

fn score(path: &str, query: &str) -> Option<(u8, usize, usize)> {
    let len = path.len();
    let path = path.trim_end_matches('/').to_lowercase();
    if query.is_empty() {
        return Some((0, path.matches('/').count(), len));
    }
    let base = path.rsplit('/').next()?;
    if base.starts_with(query) {
        return Some((0, base.len(), len));
    }
    if path.starts_with(query) {
        return Some((1, 0, len));
    }
    if let Some(at) = path.find(query) {
        return Some((2, at, len));
    }
    let mut chars = path.chars();
    let mut gap = 0;
    for c in query.chars() {
        gap += chars.position(|p| p == c)?;
    }
    Some((3, gap, len))
}

#[cfg(test)]
mod tests;
