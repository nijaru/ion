use ion_core::ItemKind;
use ion_wire::Effort;
use unicode_segmentation::UnicodeSegmentation;

use super::{Action, TuiApp};
use crate::{ForkTarget, TreeTarget};
use crate::{Key, Picker, PickerRow};

mod hotkeys;
mod models;
mod sessions;
pub(in crate::app) use sessions::PAGE as SESSION_PAGE;
mod settings;
pub(super) use settings::Setting;

pub(super) const SKILL: &str = "/skill:";

pub(super) fn effort(level: Option<Effort>) -> &'static str {
    level.map_or("off", Effort::label)
}

#[derive(Clone, Copy)]
enum Kind {
    Model,
    Thinking,
    Settings,
    Login,
    Logout,
    Resume,
    Fork,
    Tree,
    Clone,
    Recover,
    New,
    Compact,
    Skills,
    SessionInfo,
    Name,
    Reload,
    Copy,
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
        Self::new(Kind::Model, "/model", "Find and switch model routes", true),
        Self::new(Kind::Thinking, "/thinking", "Set reasoning effort", true),
        Self::new(Kind::Settings, "/settings", "Change preferences", false),
        Self::new(
            Kind::Login,
            "/login",
            "Sign in to a provider or save an API key",
            true,
        ),
        Self::new(Kind::Logout, "/logout", "Remove stored credentials", true),
        Self::new(Kind::Resume, "/resume", "Browse saved sessions", false),
        Self::new(
            Kind::Fork,
            "/fork",
            "Fork from an earlier user message",
            false,
        ),
        Self::new(Kind::Tree, "/tree", "Navigate session branches", false),
        Self::new(
            Kind::Clone,
            "/clone",
            "Duplicate the current session",
            false,
        ),
        Self::new(
            Kind::Recover,
            "/recover",
            "Recover the interrupted turn",
            false,
        ),
        Self::new(Kind::New, "/new", "Start a fresh session", false),
        Self::new(Kind::Compact, "/compact", "Compact older context", true),
        Self::new(
            Kind::SessionInfo,
            "/session",
            "Show session identity, model, usage, and recovery state",
            false,
        ),
        Self::new(
            Kind::Name,
            "/name",
            "Show, set, or clear the session name",
            true,
        ),
        Self::new(
            Kind::Reload,
            "/reload",
            "Reload configuration, instructions, skills, and MCP",
            false,
        ),
        Self::new(Kind::Copy, "/copy", "Copy latest assistant text", false),
        Self::new(
            Kind::Skills,
            SKILL,
            "Choose a skill (Tab to complete)",
            false,
        ),
        Self::new(Kind::Help, "/help", "Show commands and shortcuts", false),
        Self::new(Kind::Help, "/hotkeys", "Show keyboard shortcuts", false),
        Self::new(Kind::Exit, "/quit", "Exit Ion", false),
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
    Session(crate::SessionTarget),
    Fork(ForkTarget),
    Tree(TreeTarget),
    MoreSessions,
    Login(String),
    Logout(String),
    Shortcut(usize),
    Setting(Setting),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuKind {
    Model,
    Thinking,
    Settings,
    Login,
    Logout,
    Sessions,
    Fork,
    Tree,
    Help,
    SessionInfo,
}

pub(super) struct Menu {
    pub kind: MenuKind,
    pub picker: Picker<Choice>,
    pub query: String,
    all_rows: Vec<PickerRow<Choice>>,
    pub active: Option<Choice>,
    loading: bool,
    token: u64,
    all_folders: bool,
    named_only: bool,
    sessions: sessions::Window,
    pub show_path: bool,
    pub warning: Option<String>,
}

impl Menu {
    pub fn filterable(&self) -> bool {
        self.kind != MenuKind::Thinking
    }

    pub fn title(&self) -> String {
        let title = match self.kind {
            MenuKind::Model => "Model",
            MenuKind::Thinking => "Thinking",
            MenuKind::Settings => "Settings",
            MenuKind::Login => "Sign in to a provider",
            MenuKind::Help => "Keyboard shortcuts",
            MenuKind::SessionInfo => "Session information",
            MenuKind::Logout => "Remove stored credentials",
            MenuKind::Sessions if self.named_only && self.all_folders => "Sessions · all · named",
            MenuKind::Sessions if self.named_only => "Sessions · folder · named",
            MenuKind::Sessions if self.all_folders => "Sessions · all",
            MenuKind::Sessions => "Sessions · folder",
            MenuKind::Fork => "Fork session",
            MenuKind::Tree => "Session tree",
        };
        if self.loading {
            format!("{title} (loading)")
        } else if let Some((i, n)) = self.picker.position() {
            if self.kind == MenuKind::Sessions && self.sessions.has_more_row() {
                let shown = n - 1;
                if i > shown {
                    format!("{title} ({shown} shown)")
                } else {
                    format!("{title} ({i}/{shown} shown)")
                }
            } else {
                format!("{title} ({i}/{n})")
            }
        } else {
            title.into()
        }
    }

    pub fn description(&self) -> Option<&'static str> {
        let row = self.picker.selected()?;
        match row.id {
            Choice::Model(_) if !row.available => {
                Some("Unavailable: check /login or route configuration")
            }
            Choice::Setting(setting) => Some(setting.description()),
            _ => None,
        }
    }

    pub fn empty_text(&self) -> &'static str {
        if self.loading {
            if self.kind == MenuKind::Model {
                "Discovering models…"
            } else if self.kind == MenuKind::Tree {
                "Loading session tree…"
            } else if !self.all_rows.is_empty() && !self.query.trim().is_empty() {
                "Searching older sessions…"
            } else {
                "Loading sessions…"
            }
        } else if self.named_only && self.query.trim().is_empty() {
            "No named sessions · Ctrl+N to show all"
        } else if self.kind == MenuKind::Sessions && self.all_rows.is_empty() {
            "No saved sessions"
        } else {
            "No matches"
        }
    }

    fn filter(&mut self, preferred: Option<Choice>) {
        if self.kind == MenuKind::Sessions {
            self.sessions.reset_query();
            self.update_sessions(0, preferred);
            return;
        }
        let query = self.query.to_lowercase();
        let rows: Vec<_> = if self.kind == MenuKind::Model && !query.is_empty() {
            models::rank(&self.all_rows, &query)
        } else {
            self.all_rows
                .iter()
                .filter(|row| query.is_empty() || row.label.to_lowercase().contains(&query))
                .cloned()
                .collect()
        };
        self.picker
            .select(preferred.filter(|id| rows.iter().any(|row| &row.id == id)));
        self.picker.replace(rows);
    }

    fn query_changed(&mut self) {
        let preferred = match self.kind {
            MenuKind::Model if self.query.trim().is_empty() => self.active.clone(),
            MenuKind::Model => None,
            MenuKind::Sessions | MenuKind::Login | MenuKind::Logout
                if !self.query.trim().is_empty() =>
            {
                None
            }
            _ => self.picker.selected().map(|row| row.id.clone()),
        };
        self.filter(preferred);
    }

    pub fn paste(&mut self, text: &str) {
        if !self.filterable() {
            return;
        }
        const MAX: usize = 4096;
        let before = self.query.len();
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
        if self.query.len() != before {
            self.query_changed();
        }
    }

    fn key(&mut self, key: Key) -> Option<Choice> {
        // Settings are local and their rows never change asynchronously.
        if self.kind == MenuKind::Settings
            && (matches!(key, Key::Enter | Key::Left | Key::Right)
                || key == Key::Char(' ') && self.query.is_empty())
        {
            return self.picker.selected().map(|row| row.id.clone());
        }
        if self.filterable() {
            let before = self.query.len();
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
            if self.query.len() != before {
                self.query_changed();
            }
            None
        } else {
            self.picker.key(key)
        }
    }
}

impl Choice {
    pub(super) fn rows<T>(rows: Vec<PickerRow<T>>, id: fn(T) -> Self) -> Vec<PickerRow<Self>> {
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
    pub(super) fn submit_command(&mut self) {
        let text = self.composer.text().trim_start();
        let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let Some(cmd) = Command::ALL.iter().find(|cmd| cmd.name == name) else {
            self.status = Some(format!(
                "Unknown command {name:?}. Type /help for commands."
            ));
            self.composer.take();
            return;
        };
        let args = args.trim();
        if !cmd.args && !args.is_empty() {
            self.status = Some(format!(
                "{name} takes no arguments · Use // to send as text"
            ));
            return;
        }
        self.run_command(cmd, args.to_owned());
    }

    pub(super) fn run_command(&mut self, cmd: &Command, args: String) {
        self.composer.take();
        self.status = None;
        let action = match cmd.kind {
            Kind::Help => {
                self.open_menu(MenuKind::Help, hotkeys::rows(), None);
                return;
            }
            Kind::Skills => {
                self.composer.insert(SKILL);
                return;
            }
            Kind::Exit => {
                self.actions.push_front(Action::Exit);
                return;
            }
            Kind::Compact => {
                if self.compacting || self.manual_compact != super::turns::Admission::Idle {
                    self.status = Some("Compaction already running".into());
                    return;
                }
                self.manual_compact = super::turns::Admission::Queued;
                Action::Compact((!args.is_empty()).then_some(args))
            }
            Kind::Settings => {
                self.settings_menu();
                return;
            }
            Kind::SessionInfo => Action::SessionInfo,
            Kind::Name => Action::SessionName(args),
            Kind::Reload => {
                if self.busy() {
                    self.status = Some("Reload when the session is idle".into());
                    return;
                }
                Action::Reload
            }
            Kind::Copy => {
                self.copy_answer();
                return;
            }
            Kind::Model if args.is_empty() => {
                self.start_models("");
                return;
            }
            Kind::Model => Action::FindModel(args),
            Kind::Thinking if !self.can_think() => return,
            Kind::Thinking if args.is_empty() => {
                self.thinking_menu();
                return;
            }
            Kind::Thinking => {
                let levels = self.footer.meta.levels();
                let Some(level) = levels
                    .clone()
                    .find(|&l| effort(l).eq_ignore_ascii_case(&args))
                else {
                    let available = levels.map(effort).collect::<Vec<_>>().join(", ");
                    self.status = Some(format!(
                        "Thinking level unsupported · Available: {available}"
                    ));
                    return;
                };
                Action::Think(level)
            }
            Kind::Login if args.is_empty() => Action::ShowLogin,
            Kind::Login => Action::Login(args),
            Kind::Logout if args.is_empty() => Action::ShowLogout,
            Kind::Logout => Action::Logout(args),
            Kind::New => Action::New,
            Kind::Recover => {
                if self.passive {
                    self.queue_admission(Action::Resume);
                } else {
                    self.status = Some("No paused turn to recover".into());
                }
                return;
            }
            Kind::Resume => {
                self.start_sessions();
                return;
            }
            Kind::Fork => {
                self.fork_menu();
                return;
            }
            Kind::Tree => {
                self.start_tree();
                return;
            }
            Kind::Clone => {
                if self.active.is_some() {
                    self.status = Some("Stop the current turn before cloning".into());
                    return;
                }
                Action::CloneSession
            }
        };
        self.actions.push_back(action);
    }

    pub(super) fn copy_answer(&mut self) {
        self.scheduler.immediate();
        let mut text = String::new();
        if let Some(msg) = self.transcript.last_reply() {
            for part in msg.parts.iter().filter_map(ion_wire::ContentPart::text) {
                if text.len() + part.len() > crate::screen::CLIPBOARD_LIMIT {
                    self.status = Some("Assistant text exceeds 64 KiB clipboard limit".into());
                    return;
                }
                text.push_str(part);
            }
        }
        if text.trim().is_empty() {
            self.status = Some("No committed assistant text to copy".into());
        } else {
            self.copy = Some(text);
            self.status = Some("Clipboard copy requested".into());
        }
    }

    fn can_think(&mut self) -> bool {
        if self
            .footer
            .settings
            .as_ref()
            .is_some_and(|s| super::host::is_unconfigured(&s.model))
        {
            self.status = Some("Select a model with /model before changing thinking".into());
            return false;
        }
        true
    }

    pub(super) fn cycle_thinking(&mut self) {
        if !self.can_think() {
            return;
        }
        let level = self.footer.settings.as_ref().and_then(|s| s.effort);
        let mut levels = self.footer.meta.levels();
        levels.position(|l| l == level);
        self.actions
            .push_back(Action::Think(levels.next().flatten()));
    }

    fn fork_menu(&mut self) {
        if self.active.is_some() {
            self.status = Some("Stop the current turn before forking".into());
            return;
        }
        let rows: Vec<PickerRow<Choice>> = self
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| {
                let ItemKind::User(msg) = &item.kind else {
                    return None;
                };
                let text = msg.text();
                if text.is_empty() {
                    return None;
                }
                let label: String = text.lines().next().unwrap_or("").chars().take(80).collect();
                Some(PickerRow {
                    id: Choice::Fork(ForkTarget {
                        seq: item.id.seq,
                        text,
                    }),
                    label,
                    available: true,
                })
            })
            .collect();
        if rows.is_empty() {
            self.status = Some("No user messages to fork from".into());
            return;
        }
        let active = rows.first().map(|row| row.id.clone());
        self.open_menu(MenuKind::Fork, rows, active);
    }

    fn start_tree(&mut self) {
        if self.active.is_some() {
            self.status = Some("Stop the current turn before navigating the tree".into());
            return;
        }
        self.status = None;
        self.open_menu(MenuKind::Tree, Vec::new(), None);
    }

    pub(in crate::app) fn tree_request(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|m| m.kind == MenuKind::Tree && m.loading)
            .map(|m| m.token)
    }

    pub(in crate::app) fn tree_loaded(
        &mut self,
        token: u64,
        result: Result<Vec<PickerRow<TreeTarget>>, String>,
    ) {
        let Some(menu) = self
            .menu
            .as_mut()
            .filter(|m| m.kind == MenuKind::Tree && m.loading && m.token == token)
        else {
            return;
        };
        match result {
            Ok(rows) => {
                menu.all_rows = Choice::rows(rows, Choice::Tree);
                menu.loading = false;
                menu.filter(None);
            }
            Err(err) => {
                self.menu = None;
                self.status = Some(format!("Could not load the session tree: {err}"));
                self.update_complete();
            }
        }
        self.scheduler.immediate();
    }

    fn thinking_menu(&mut self) {
        let active = self.footer.settings.as_ref().and_then(|s| s.effort);
        let rows = self
            .footer
            .meta
            .levels()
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
            loading: matches!(kind, MenuKind::Sessions | MenuKind::Model | MenuKind::Tree),
            token: self.menu_token,
            all_folders: false,
            named_only: false,
            sessions: sessions::Window::default(),
            show_path: false,
            warning: None,
        });
        self.scheduler.immediate();
    }

    pub(super) fn menu_key(&mut self, key: Key) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        if key == Key::Escape && menu.kind == MenuKind::Settings && !menu.query.is_empty() {
            menu.query.clear();
            menu.query_changed();
        } else if matches!(key, Key::Escape | Key::Ctrl('c')) {
            self.menu = None;
        } else if key == Key::Ctrl('n') && menu.kind == MenuKind::Sessions {
            menu.named_only = !menu.named_only;
            menu.query_changed();
        } else if key == Key::Ctrl('p') && menu.kind == MenuKind::Sessions {
            menu.show_path = !menu.show_path;
        } else if key == Key::Tab && menu.kind == MenuKind::Sessions {
            self.menu_token += 1;
            menu.token = self.menu_token;
            menu.all_folders = !menu.all_folders;
            menu.sessions = sessions::Window::default();
            menu.loading = true;
            menu.all_rows.clear();
            menu.filter(None);
        } else {
            if matches!(menu.kind, MenuKind::Help | MenuKind::SessionInfo) {
                match key {
                    Key::Home => menu.picker.scroll_by(-isize::MAX),
                    Key::End => menu.picker.scroll_by(isize::MAX),
                    _ => {
                        menu.key(key);
                    }
                }
                return true;
            }
            let save = menu.kind == MenuKind::Thinking && key == Key::Ctrl('s');
            let Some(choice) = menu.key(if save { Key::Enter } else { key }) else {
                return true;
            };
            let action = match choice {
                Choice::Model(id) => Action::Model(id),
                Choice::Thinking(level) if save => Action::SaveThinking(level),
                Choice::Thinking(level) => Action::Think(level),
                Choice::Session(id) => Action::Switch(id),
                Choice::Fork(target) => Action::Fork(target),
                Choice::Tree(target) => Action::Tree(target),
                Choice::MoreSessions => {
                    menu.more_sessions();
                    return true;
                }
                Choice::Login(id) => Action::Login(id),
                Choice::Logout(id) => Action::Logout(id),
                Choice::Shortcut(_) => return true,
                Choice::Setting(setting) => {
                    self.toggle_setting(setting);
                    return true;
                }
            };
            self.menu = None;
            self.actions.push_back(action);
        }
        true
    }
}
