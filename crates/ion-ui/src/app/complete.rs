use crate::app::keys::{BACK, COMPLETE, QUEUE, SEND};
use std::{
    borrow::Cow,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    Frame, Key, ShadowDiff,
    list::{ListRow, Window, paint_list},
};

use super::{
    TuiApp,
    commands::{Command, SKILL},
};

mod arguments;
mod input;

const ROWS: usize = 5;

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
    fn at(editor: &crate::Composer) -> Option<Self> {
        let text = editor.text();
        let caret = editor.caret();
        let visible = editor.unfolded_range();
        let cmd = text.trim_start();
        if visible == (0..text.len()) && cmd.starts_with('/') && !cmd.starts_with("//") {
            if caret == text.len()
                && let Some((name, query)) = cmd.split_once(' ')
                && !query.contains(['\n', '\r'])
                && let Some(cmd) = Command::ALL.iter().find(|cmd| cmd.name == name)
                && matches!(
                    cmd.name,
                    "/model" | "/agent" | "/thinking" | "/login" | "/logout"
                )
            {
                return Some(Self::Argument(cmd.name, query.trim_start().into()));
            }
            if !cmd.contains(char::is_whitespace) {
                return Some(match cmd.strip_prefix(SKILL) {
                    Some(name) => Self::Skill(name.into()),
                    None => Self::Slash(cmd.into()),
                });
            }
        }
        // Quoting cannot cross a folded paste. Keep raw offsets so accepting
        // a suggestion only replaces the visible reference, never the paste.
        let line = text[visible.start..caret]
            .rfind('\n')
            .map_or(visible.start, |i| visible.start + i + 1);
        let mut chars = text[line..visible.end]
            .char_indices()
            .map(|(i, c)| (line + i, c))
            .peekable();
        let mut boundary = text[..line]
            .chars()
            .next_back()
            .is_none_or(|c| terminates(c) || c == '=');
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
            // Punctuation may occur inside a filename, but in @one,@two it
            // belongs to neither reference. Leave the second @ for the outer scan.
            boundary = false;
            while let Some((j, c)) = chars.next_if(|&(_, c)| {
                c != '\n'
                    && (quoted
                        || !c.is_whitespace()
                            && !matches!(c, '\'' | '"' | '`' | '<' | '>')
                            && !(boundary && c == '@'))
            }) {
                boundary = !quoted && terminates(c);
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
                // A location following the caret belongs to the reference,
                // not the filename being replaced. Leave typed colons alone.
                for _ in 0..2 {
                    let Some((path, number)) = text[i + 1..end].rsplit_once(':') else {
                        break;
                    };
                    if i + 1 + path.len() < caret
                        || number.is_empty()
                        || !number.bytes().all(|b| b.is_ascii_digit())
                    {
                        break;
                    }
                    end = i + 1 + path.len();
                }
            }
            if caret <= end {
                return Some(Self::File {
                    range: i..end,
                    query,
                });
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Choice {
    Command(&'static Command),
    Template(usize),
    Argument(usize),
    File(usize),
    Skill(usize),
}

struct Painted {
    range: Range<usize>,
    path: String,
}

pub(super) struct Page {
    window: Window,
    file: Option<Painted>,
}

#[derive(Default)]
pub(super) struct Complete {
    token: Option<Token>,
    args: arguments::Arguments,
    skills: Option<Result<Vec<super::SkillCommand>, String>>,
    pub(super) prompts: ion_harness::templates::Discovery,
    cwd: Option<PathBuf>,
    cwd_gen: u64,
    files: Option<ion_harness::FileMatches>,
    scan: Option<u64>,
    scan_id: u64,
    dismissed: bool,
    choices: Vec<Choice>,
    selected: usize,
    window: Window,
    choice: ion_tui::screen::Presentation<Painted>,
}

impl Complete {
    pub(super) fn len(&self) -> usize {
        self.choices
            .len()
            .min(ROWS + 1)
            .max(usize::from(self.empty_text().is_some()))
    }

    pub(super) fn template(&self, command: &str) -> Option<&ion_harness::templates::Template> {
        let name = command.strip_prefix('/')?;
        self.prompts.templates.iter().find(|t| t.name == name)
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

    fn paths(&self) -> &[String] {
        self.files.as_ref().map_or(&[], |files| &files.paths)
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
            && let Some(files) = &self.files
            && matches!(self.token, Some(Token::File { .. }))
        {
            Some(if files.limited {
                "Search incomplete. Try @dir/ or check ignore rules."
            } else {
                "No matching files"
            })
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

    pub(super) fn paint(&self, frame: &mut Frame, mut area: Range<u16>) -> Page {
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
        let mut window = self.window;
        let range = window.reveal(self.selected, self.choices.len(), area.len());
        if matches!(self.token, Some(Token::Argument("/model", _))) && !range.is_empty() {
            for (y, i) in area.zip(range) {
                self.args.models.paint(
                    frame,
                    y,
                    super::model_list::Entry {
                        id: &self.args.matches[i],
                        mark: "",
                        status: "",
                        current: false,
                        selected: i == self.selected,
                        available: true,
                    },
                );
            }
            return Page { window, file: None };
        }
        let entries: Vec<_> = self.choices[range.clone()]
            .iter()
            .map(|choice| match choice {
                Choice::Argument(i) => (Cow::Borrowed(self.args.matches[*i].as_str()), None, true),
                Choice::Command(cmd) => (Cow::Borrowed(cmd.name), Some(cmd.description), false),
                Choice::Template(i) => {
                    let template = &self.prompts.templates[*i];
                    (
                        Cow::Owned(super::commands::template_label(template)),
                        Some(template.description.as_str()),
                        false,
                    )
                }
                Choice::Skill(i) => {
                    let skill = &self.skills()[*i];
                    (Cow::Owned(format!("{SKILL}{}", skill.name)), None, false)
                }
                Choice::File(i) => {
                    let path = &self.paths()[*i];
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
        let file = if frame.size().0 > 2
            && range.contains(&self.selected)
            && let Some(Token::File { range, .. }) = &self.token
            && let Some(path) = self.selected_file()
        {
            Some(Painted {
                range: range.clone(),
                path: path.into(),
            })
        } else {
            None
        };
        Page { window, file }
    }

    pub(super) fn commit(&mut self, frame: &mut Frame, page: Page) {
        self.window = page.window;
        if let Some(file) = page.file {
            self.choice.stage(frame, file);
        } else {
            self.invalidate_paint();
        }
    }

    pub(super) fn acknowledge<W: Write>(&mut self, out: &ShadowDiff<W>) {
        self.choice.acknowledge(out);
    }

    pub(super) fn file_visible(&self) -> bool {
        self.choice.visible().is_some()
    }

    pub(super) fn confirmation_id(&mut self) -> u64 {
        self.choice.confirmation_id()
    }

    pub(super) fn invalidate_paint(&mut self) {
        self.choice.invalidate();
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

    pub(super) fn file_open(&self) -> bool {
        matches!(self.token, Some(Token::File { .. })) && self.len() > 0
    }

    pub(super) fn template_prefix_open(&self) -> bool {
        matches!(self.choices.get(self.selected), Some(Choice::Template(_)))
            && matches!(&self.token, Some(Token::Slash(name)) if self.template(name).is_none())
    }

    pub(super) fn selected_file(&self) -> Option<&str> {
        match self.choices.get(self.selected)? {
            Choice::File(i) => self.paths().get(*i).map(String::as_str),
            Choice::Command(_) | Choice::Template(_) | Choice::Skill(_) | Choice::Argument(_) => {
                None
            }
        }
    }

    fn rebuild(&mut self, selected: Option<&str>) {
        self.selected = 0;
        self.choices = match &self.token {
            Some(Token::Skill(name)) => ranked_names(
                name,
                self.skills()
                    .iter()
                    .enumerate()
                    .map(|(i, skill)| (skill.name.as_str(), Choice::Skill(i))),
            ),
            Some(Token::Argument(command, query)) => self.args.filter(command, query),
            Some(Token::Slash(query)) => ranked_names(
                &query[1..],
                Command::ALL
                    .iter()
                    .map(|cmd| (&cmd.name[1..], Choice::Command(cmd)))
                    .chain(
                        self.prompts
                            .templates
                            .iter()
                            .enumerate()
                            .map(|(i, t)| (t.name.as_str(), Choice::Template(i))),
                    ),
            ),
            Some(Token::File { query, .. }) => {
                let query = query.strip_prefix("./").unwrap_or(query);
                let (base, leaf) = query.split_at(query.rfind('/').map_or(0, |i| i + 1));
                let leaf = leaf.to_lowercase();
                let mut hits: Vec<_> = self
                    .paths()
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
                let position =
                    selected.and_then(|path| hits.iter().position(|&(_, p, _)| p == path));
                let choices = hits.into_iter().map(|(_, _, i)| Choice::File(i)).collect();
                self.selected = position.unwrap_or(0);
                choices
            }
            None => Vec::new(),
        };
        // Only an async refresh of this same token supplies `selected`. A
        // directory rescan can finish between painting a file and pressing
        // Tab. Keep that acknowledgement, never one for a replacement.
        if selected.is_none() || selected != self.selected_file() {
            self.invalidate_paint();
        }
    }
}

impl TuiApp {
    pub(super) fn dismiss_complete(&mut self) {
        self.session.complete.dismiss(&self.ui.composer);
        self.session.scheduler.immediate();
    }

    pub(super) fn invalidate_resources(&mut self) {
        self.session.complete.cwd = None;
        self.update_complete();
    }

    pub(super) fn set_templates(&mut self, mut found: ion_harness::templates::Discovery) {
        found
            .templates
            .retain(|t| !Command::ALL.iter().any(|cmd| cmd.name[1..] == t.name));
        let c = &mut self.session.complete;
        c.prompts = found;
        if !c.dismissed && matches!(c.token, Some(Token::Slash(_))) {
            c.rebuild(None);
        }
        self.refresh_template_picker();
    }

    pub(super) fn update_complete(&mut self) {
        let cwd = self
            .session
            .snapshot
            .settings
            .as_ref()
            .map(|s| s.cwd.as_path());
        let c = &mut self.session.complete;
        if c.cwd.as_deref() != cwd {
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
            self.session.pending.skill.clear();
            self.set_templates(Default::default());
        }
        if self.surface() != super::Surface::Draft {
            return;
        }
        if self.session.attachment.is_some()
            || self.ui.composer.previewing()
            || self.ui.composer.literal()
            || self.shell_draft().is_some()
        {
            self.dismiss_complete();
            return;
        }
        let token = Token::at(&self.ui.composer);
        let c = &mut self.session.complete;
        if c.token == token {
            return;
        }
        match &token {
            Some(Token::File { range, query }) => {
                // The host filters every query before its result cap, so leaf edits
                // must refresh the snapshot even when the typed prefix has no slash.
                // Keep the previous snapshot visible until the refreshed scan lands.
                let same = matches!(&c.token, Some(Token::File { range: old, query: prev })
                    if old.start == range.start && prev == query);
                if c.cwd.is_some() && (c.dismissed || !same) {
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
        if self.session.complete.cwd_gen != id {
            return;
        }
        self.session.complete.skills = Some(rows.map(|mut rows| {
            rows.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            rows
        }));
        if !self.session.complete.dismissed
            && matches!(self.session.complete.token, Some(Token::Skill(_)))
        {
            self.session.complete.rebuild(None);
        }
        self.session.scheduler.immediate();
    }

    pub(super) fn file_scan(&self) -> Option<(u64, &Path, &str)> {
        let c = &self.session.complete;
        let Token::File { query, .. } = c.token.as_ref()? else {
            return None;
        };
        let cwd = self.session.snapshot.settings.as_ref()?.cwd.as_path();
        (c.cwd.as_deref() == Some(cwd)).then_some((c.scan?, cwd, query))
    }

    pub(super) fn file_scan_loaded(&mut self, id: u64, files: ion_harness::FileMatches) {
        if self.file_scan().is_some_and(|(scan, ..)| scan == id) {
            let c = &mut self.session.complete;
            let selected = c.selected_file().map(str::to_owned);
            c.scan = None;
            c.files = Some(files);
            c.rebuild(selected.as_deref());
            self.session.scheduler.immediate();
        }
    }

    pub(super) fn complete_key(&mut self, key: Key) -> bool {
        if !matches!(
            key,
            BACK | Key::Up | Key::Down | Key::PageUp | Key::PageDown | COMPLETE | SEND | QUEUE
        ) || self.session.complete.len() == 0
        {
            return false;
        }
        let visible = self.draft_layout().popup_len();
        self.session
            .complete
            .key(&mut self.ui.composer, key, visible)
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

// Rank the bare name, not the shared slash. Keep declaration order for
// equal prefixes and prefer initials like `sm` over a gap inside `resume`.
fn ranked_names<'a>(query: &str, names: impl Iterator<Item = (&'a str, Choice)>) -> Vec<Choice> {
    let typed = query;
    let query = query.to_lowercase();
    let mut hits: Vec<_> = names
        .filter_map(|(name, choice)| {
            // Tab must not rewrite an exact template into a different command.
            let exact = name == typed;
            let name = name.to_lowercase();
            let rank = if name == query {
                (0, usize::from(!exact))
            } else if name.starts_with(&query) {
                (1, 0)
            } else if name
                .split(['-', '_'])
                .filter_map(|word| word.chars().next())
                .eq(query.chars())
            {
                (2, 0)
            } else if let Some(at) = name.find(&query) {
                (3, at)
            } else {
                (4, gap(&name, &query)?)
            };
            Some((rank, choice))
        })
        .collect();
    hits.sort_by_key(|&(rank, _)| rank);
    hits.into_iter().map(|(_, choice)| choice).collect()
}

fn gap(text: &str, query: &str) -> Option<usize> {
    let mut chars = text.chars();
    query
        .chars()
        .try_fold(0, |n, c| Some(n + chars.position(|p| p == c)?))
}

fn score(path: &str, query: &str) -> Option<(u8, usize, usize)> {
    let len = path.len();
    let path = path.trim_end_matches('/').to_lowercase();
    let depth = path.matches('/').count();
    if query.is_empty() {
        return Some((0, depth, len));
    }
    let base = path.rsplit('/').next()?;
    if base == query {
        return Some((0, depth, len));
    }
    if base.rsplit_once('.').is_some_and(|(stem, _)| stem == query) {
        return Some((1, depth, len));
    }
    if base.starts_with(query) {
        return Some((2, depth, len));
    }
    if path.starts_with(query) {
        return Some((3, depth, len));
    }
    if let Some(at) = base.find(query) {
        return Some((4, depth, at));
    }
    if let Some(at) = path.find(query) {
        return Some((5, depth, at));
    }
    if let Some(n) = gap(base, query) {
        return Some((6, n, depth));
    }
    Some((7, gap(&path, query)?, depth))
}

#[cfg(test)]
mod tests;
