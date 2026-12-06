use ion_wire::Effort;
use unicode_segmentation::UnicodeSegmentation;

use super::{Action, TuiApp};
use crate::{Key, Picker, PickerRow};

const HELP: &str = "/model (Ctrl+P) · /thinking (Shift+Tab) · /compact [instructions]\n/tools [group|ungroup|diffs|minimal] · /new, /clear · /sessions, /resume · /stats · /status [tokens|cache] · /quit, /exit · /help\nCtrl+O history · Ctrl+T thinking visibility · Esc stop · Alt+Enter queue · Ctrl+Z undo · // literal slash";
const LEVELS: [Option<Effort>; 6] = [
    None,
    Some(Effort::Minimal),
    Some(Effort::Low),
    Some(Effort::Medium),
    Some(Effort::High),
    Some(Effort::XHigh),
];

pub(super) fn effort(level: Option<Effort>) -> &'static str {
    level.map_or("off", Effort::label)
}

#[derive(Clone, Copy)]
enum Kind {
    Model,
    Thinking,
    Compact,
    Tools,
    Stats,
    Status,
    New,
    Sessions,
    Resume,
    Help,
    Exit,
}

pub(super) struct Command {
    kind: Kind,
    pub name: &'static str,
    pub description: &'static str,
    pub args: bool,
}

impl Command {
    pub const ALL: &[Self] = &[
        Self::new(Kind::Model, "/model", "Switch active model route", false),
        Self::new(Kind::Thinking, "/thinking", "Set reasoning effort", true),
        Self::new(Kind::Compact, "/compact", "Compact older context", true),
        Self::new(
            Kind::Tools,
            "/tools",
            "Tool display (group|ungroup|diffs|minimal)",
            true,
        ),
        Self::new(Kind::New, "/new", "Start a fresh session", false),
        Self::new(Kind::New, "/clear", "Clear and start fresh", false),
        Self::new(Kind::Sessions, "/sessions", "Browse saved sessions", false),
        Self::new(Kind::Resume, "/resume", "Resume or pick session", false),
        Self::new(
            Kind::Stats,
            "/stats",
            "Show session token, cache, context, and cost stats",
            false,
        ),
        Self::new(
            Kind::Status,
            "/status",
            "Toggle status bar items (tokens, cache)",
            true,
        ),
        Self::new(Kind::Help, "/help", "Show commands and shortcuts", false),
        Self::new(Kind::Exit, "/quit", "Exit Ion", false),
        Self::new(Kind::Exit, "/exit", "Exit Ion", false),
    ];

    const fn new(kind: Kind, name: &'static str, description: &'static str, args: bool) -> Self {
        Self {
            kind,
            name,
            description,
            args,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Choice {
    Model(String),
    Thinking(Option<Effort>),
    Session(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuKind {
    Model,
    Thinking,
    Sessions,
}

pub(super) struct Menu {
    kind: MenuKind,
    pub picker: Picker<Choice>,
    pub query: String,
    all_rows: Vec<PickerRow<Choice>>,
    pub active: Option<Choice>,
    loading: bool,
    token: u64,
}

impl Menu {
    pub fn filterable(&self) -> bool {
        self.kind != MenuKind::Thinking
    }

    pub fn title(&self) -> String {
        let title = match self.kind {
            MenuKind::Model => "Model",
            MenuKind::Thinking => "Thinking",
            MenuKind::Sessions => "Sessions",
        };
        if self.loading {
            format!("{title} (loading)")
        } else if let Some((i, n)) = self.picker.position() {
            format!("{title} ({i}/{n})")
        } else {
            title.into()
        }
    }

    pub fn empty_text(&self) -> &'static str {
        if self.loading {
            "Loading sessions…"
        } else if self.kind == MenuKind::Sessions && self.all_rows.is_empty() {
            "No saved sessions"
        } else {
            "No matches"
        }
    }

    fn filter(&mut self) {
        let query = self.query.to_lowercase();
        let rows: Vec<_> = self
            .all_rows
            .iter()
            .filter(|row| query.is_empty() || row.label.to_lowercase().contains(&query))
            .cloned()
            .collect();
        let id = self.picker.selected().map(|row| &row.id);
        self.picker.select(
            id.filter(|id| rows.iter().any(|row| &row.id == *id))
                .cloned(),
        );
        self.picker.replace(rows);
    }

    pub fn paste(&mut self, text: &str) {
        if !self.filterable() {
            return;
        }
        const MAX: usize = 4096;
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                chars.next_if_eq(&'\n');
            }
            let c = if c.is_whitespace() { ' ' } else { c };
            if c.is_control() {
                continue;
            }
            if self.query.len() + c.len_utf8() > MAX {
                break;
            }
            self.query.push(c);
        }
        self.filter();
    }

    fn key(&mut self, key: Key) -> Option<Choice> {
        if self.filterable() {
            match key {
                Key::Char(c) if !c.is_control() => {
                    self.paste(c.encode_utf8(&mut [0; 4]));
                    return None;
                }
                Key::Backspace => {
                    if let Some((i, _)) = self.query.grapheme_indices(true).next_back() {
                        self.query.truncate(i);
                    }
                }
                Key::Ctrl('u') => self.query.clear(),
                Key::Ctrl('w') => {
                    let text = self.query.trim_end();
                    let n = text
                        .rsplit_once(char::is_whitespace)
                        .map_or(0, |(head, _)| head.trim_end().len());
                    self.query.truncate(n);
                }
                _ => return self.picker.key(key),
            }
            self.filter();
            None
        } else {
            self.picker.key(key)
        }
    }
}

impl Choice {
    pub(super) fn rows(
        rows: Vec<PickerRow<String>>,
        id: fn(String) -> Self,
    ) -> Vec<PickerRow<Self>> {
        rows.into_iter()
            .map(|row| PickerRow {
                id: id(row.id),
                label: row.label,
                available: row.available,
            })
            .collect()
    }
}

impl TuiApp {
    pub(super) fn command(&mut self, text: &str) {
        let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let args = args.trim();
        let Some(cmd) = Command::ALL.iter().find(|cmd| cmd.name == name) else {
            self.status = Some(format!(
                "Unknown command {name:?}. Type /help for commands."
            ));
            return;
        };
        let action = match cmd.kind {
            Kind::Help => {
                self.status = Some(HELP.into());
                return;
            }
            Kind::Exit => {
                self.actions.push_front(Action::Exit);
                return;
            }
            Kind::Compact => Action::Compact((!args.is_empty()).then(|| args.to_owned())),
            Kind::Tools => {
                self.set_tools(args);
                return;
            }
            Kind::Stats => {
                self.status = Some(self.footer.stats(&self.usage));
                return;
            }
            Kind::Status => {
                self.set_status_options(args);
                return;
            }
            Kind::Model => Action::Models,
            Kind::Thinking if args.is_empty() => {
                self.thinking_menu();
                return;
            }
            Kind::Thinking => {
                let Some(level) = LEVELS.into_iter().find(|&level| effort(level) == args) else {
                    self.status =
                        Some("Usage: /thinking [off|minimal|low|medium|high|xhigh]".into());
                    return;
                };
                Action::Think(level)
            }
            Kind::New => Action::New,
            Kind::Resume if self.passive => {
                self.queue_admission(Action::Resume);
                return;
            }
            Kind::Sessions | Kind::Resume => Action::Sessions,
        };
        self.actions.push_back(action);
    }

    fn set_tools(&mut self, args: &str) {
        let mut display = self.tool_display;
        match args {
            "" => {}
            "group" | "grouped" => display.grouped = true,
            "ungroup" | "compact" => display.grouped = false,
            "diffs" | "inline" => display.inline_diffs = true,
            "minimal" => display.inline_diffs = false,
            _ => {
                self.status = Some("Usage: /tools [group|ungroup|diffs|minimal]".into());
                return;
            }
        }
        if !args.is_empty() {
            if !display.grouped {
                self.seal_open_group();
            }
            self.tool_display = display;
            self.actions.push_back(Action::SaveToolDisplay(display));
        }
        let grouping = if display.grouped {
            "grouped"
        } else {
            "ungrouped"
        };
        let detail = if display.inline_diffs {
            "inline diffs"
        } else {
            "minimal"
        };
        self.status = Some(format!(
            "Tools: {grouping}, {detail} (/tools group|ungroup|diffs|minimal)"
        ));
        self.scheduler.immediate();
    }

    fn set_status_options(&mut self, args: &str) {
        const USAGE: &str = "/status tokens [on|off] | cache [on|off]";
        let mut opts = self.status_options;
        if !args.is_empty() {
            let mut words = args.split_whitespace();
            let item = words.next();
            let mode = words.next();
            let flag = match (item, words.next()) {
                (Some("tokens"), None) => Some(&mut opts.show_tokens),
                (Some("cache"), None) => Some(&mut opts.show_cache_hit),
                _ => None,
            };
            match (flag, mode) {
                (Some(flag), None) => *flag = !*flag,
                (Some(flag), Some("on")) => *flag = true,
                (Some(flag), Some("off")) => *flag = false,
                _ => {
                    self.status = Some(format!("Usage: {USAGE}"));
                    return;
                }
            }
            self.status_options = opts;
            self.actions.push_back(Action::SaveStatusOptions(opts));
        }
        let label = |on| if on { "on" } else { "off" };
        let tokens = label(opts.show_tokens);
        let cache = label(opts.show_cache_hit);
        self.status = Some(format!("Status: tokens {tokens}, cache {cache} ({USAGE})"));
    }

    pub(super) fn cycle_thinking(&mut self) {
        let level = self.footer.settings.as_ref().and_then(|s| s.effort);
        let next = LEVELS
            .iter()
            .position(|&l| l == level)
            .map_or(0, |i| (i + 1) % LEVELS.len());
        self.actions.push_back(Action::Think(LEVELS[next]));
    }

    fn thinking_menu(&mut self) {
        let active = self.footer.settings.as_ref().and_then(|s| s.effort);
        let rows = LEVELS
            .into_iter()
            .map(|level| PickerRow {
                id: Choice::Thinking(level),
                label: effort(level).into(),
                available: true,
            })
            .collect();
        self.open_menu(MenuKind::Thinking, rows, Some(Choice::Thinking(active)));
    }

    pub(super) fn open_menu(
        &mut self,
        kind: MenuKind,
        rows: Vec<PickerRow<Choice>>,
        active: Option<Choice>,
    ) {
        self.menu_token += 1;
        let mut picker = Picker::default();
        picker.select(
            active
                .as_ref()
                .filter(|id| rows.iter().any(|row| &row.id == *id))
                .cloned(),
        );
        picker.replace(rows.clone());
        self.menu = Some(Menu {
            kind,
            picker,
            query: String::new(),
            all_rows: rows,
            active,
            loading: kind == MenuKind::Sessions,
            token: self.menu_token,
        });
        self.scheduler.immediate();
    }

    pub(super) fn start_sessions(&mut self) {
        self.status = None;
        self.open_menu(MenuKind::Sessions, Vec::new(), None);
    }

    pub(super) fn sessions_token(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|menu| menu.loading)
            .map(|menu| menu.token)
    }

    pub(super) fn sessions_loaded(
        &mut self,
        token: u64,
        result: Result<Vec<PickerRow<String>>, String>,
    ) {
        let Some(menu) = self
            .menu
            .as_mut()
            .filter(|menu| menu.loading && menu.token == token)
        else {
            return;
        };
        match result {
            Ok(rows) => {
                menu.loading = false;
                menu.all_rows = Choice::rows(rows, Choice::Session);
                menu.filter();
            }
            Err(err) => {
                self.menu = None;
                self.status = Some(format!("Could not load sessions: {err}"));
                self.update_complete();
            }
        }
        self.scheduler.immediate();
    }

    pub(super) fn menu_key(&mut self, key: Key) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        if matches!(key, Key::Escape | Key::Ctrl('c')) {
            self.menu = None;
        } else if let Some(choice) = menu.key(key) {
            let action = match choice {
                Choice::Model(id) => Action::Model(id),
                Choice::Thinking(level) => Action::Think(level),
                Choice::Session(id) => Action::Switch(id),
            };
            self.menu = None;
            self.actions.push_back(action);
        }
        true
    }
}
