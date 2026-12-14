use ion_core::ItemKind;
use ion_wire::Effort;

use super::{Action, TuiApp};
use crate::{ForkTarget, TreeTarget};
use crate::{Key, Picker, PickerRow};

mod hotkeys;
mod menu;
mod models;
mod scoped;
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
    Scoped,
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
            Kind::Scoped,
            "/scoped-models",
            "Choose and order models for Ctrl+P",
            false,
        ),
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
    Scoped,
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
    scope: Option<scoped::Draft>,
    pub show_path: bool,
    pub warning: Option<String>,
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
        if matches!(cmd.kind, Kind::Fork | Kind::Copy) && !self.history_ready() {
            return;
        }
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
            Kind::Scoped => Action::ScopedModels,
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

    fn history_ready(&mut self) -> bool {
        if self.transcript.rev() < self.replay_through {
            self.status = Some("Session history is loading · Try again".into());
            self.scheduler.immediate();
            return false;
        }
        true
    }

    pub(super) fn copy_answer(&mut self) {
        if !self.history_ready() {
            return;
        }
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
        levels.position(|l| l == level.or(Some(Effort::Off)));
        self.actions
            .push_back(Action::Think(levels.next().unwrap_or(Some(Effort::Off))));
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
            scope: None,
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
        } else if menu.kind == MenuKind::Scoped {
            if let Some(action) = menu.scope_key(key) {
                self.menu = None;
                self.actions.push_back(action);
            }
        } else if key == Key::Ctrl('l') && menu.kind == MenuKind::Model {
            self.menu = None;
            self.actions.push_back(Action::ShowLogin);
        } else if key == Key::Ctrl('s') && menu.kind == MenuKind::Sessions {
            menu.sessions.newest = !menu.sessions.newest;
            menu.filter(None);
        } else if key == Key::Ctrl('n') && menu.kind == MenuKind::Sessions {
            menu.named_only = !menu.named_only;
            menu.query_changed();
        } else if key == Key::Ctrl('p') && menu.kind == MenuKind::Sessions {
            menu.show_path = !menu.show_path;
        } else if key == Key::Tab && menu.kind == MenuKind::Sessions {
            self.menu_token += 1;
            menu.token = self.menu_token;
            menu.all_folders = !menu.all_folders;
            menu.sessions.reset_scope();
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
            let save =
                matches!(menu.kind, MenuKind::Thinking | MenuKind::Model) && key == Key::Ctrl('s');
            let Some(choice) = menu.key(if save { Key::Enter } else { key }) else {
                return true;
            };
            let action = match choice {
                Choice::Model(id) => Action::Model {
                    id,
                    effort: models::resolve(&menu.all_rows, menu.query.trim()).effort,
                    save,
                },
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
