use crate::app::keys::*;
use ion_ai::Effort;

use super::{Action, TuiApp};
use crate::{Key, Picker, PickerRow};

mod agents;
mod changes;
mod executions;
pub(super) mod inbox;
mod jobs;
pub(super) use executions::bash_result;
mod hotkeys;
mod menu;
pub(super) mod models;
mod navigation;
mod prompts;
mod providers;
mod scoped;
mod sessions;
pub(in crate::app) use sessions::PAGE as SESSION_PAGE;
mod settings;
pub(super) use settings::{Preference, Setting};

pub(super) const SKILL: &str = "/skill:";

pub(super) fn effort_label(level: Option<Effort>, meta: crate::ModelMeta) -> String {
    if level.is_none()
        && let Some(saved) = meta.default_effort
    {
        if meta.effective_default().is_none() {
            return format!("default  (saved {} unavailable)", saved.label());
        }
        "provider default".into()
    } else if meta.marks_default(level) {
        format!("{}  default", effort(level))
    } else {
        effort(level).into()
    }
}

pub(in crate::app) fn effort(level: Option<Effort>) -> &'static str {
    level.map_or("default", Effort::label)
}

#[derive(Clone, Copy)]
enum Kind {
    Model,
    Scoped,
    Thinking,
    Settings,
    Providers,
    Login,
    Logout,
    Resume,
    Inbox,
    Changes,
    Commands,
    Agents,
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
    ClearHistory,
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
        Self::new(Kind::Model, "/model", "Choose a model (Ctrl+L)", true),
        Self::new(
            Kind::Thinking,
            "/thinking",
            "Set reasoning effort (Shift+Tab)",
            true,
        ),
        Self::new(Kind::Settings, "/settings", "Change preferences", false),
        Self::new(Kind::Resume, "/resume", "Browse saved sessions", false),
        Self::new(Kind::New, "/new", "Start a fresh session", false),
        Self::new(
            Kind::Providers,
            "/providers",
            "Manage providers, credentials and models",
            false,
        ),
        Self::new(
            Kind::Scoped,
            "/selected-models",
            "Choose and order models for Ctrl+L and Ctrl+P",
            false,
        ),
        Self::new(
            Kind::Login,
            "/login",
            "Sign in to a provider or save an API key",
            true,
        ),
        Self::new(Kind::Logout, "/logout", "Remove stored credentials", true),
        Self::new(
            Kind::Agents,
            "/agents",
            "Check, correct or stop a worker in this session",
            false,
        ),
        Self::new(
            Kind::Inbox,
            "/inbox",
            "Review pending requests (Alt+R)",
            false,
        ),
        Self::new(
            Kind::Fork,
            "/fork",
            "Fork from an earlier user message",
            false,
        ),
        Self::new(
            Kind::Changes,
            "/changes",
            "Review edits and writes (Alt+C)",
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
        Self::new(Kind::Compact, "/compact", "Compact older context", true),
        Self::new(
            Kind::Commands,
            "/commands",
            "Manage shell commands and inspect output (Alt+E)",
            false,
        ),
        Self::new(
            Kind::SessionInfo,
            "/session",
            "Show session details, model and usage",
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
        Self::new(Kind::Copy, "/copy", "Copy the last reply (Ctrl+X)", false),
        Self::new(
            Kind::Skills,
            SKILL,
            "Choose a skill (Tab to complete)",
            false,
        ),
        Self::new(Kind::Help, "/help", "Show commands and shortcuts", false),
        Self::new(
            Kind::ClearHistory,
            "/clear-history",
            "Clear workspace input history",
            false,
        ),
        Self::new(Kind::Exit, "/quit", "Stop all sessions and exit", false),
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
    ModelProvider(Option<String>),
    Pick(models::Pick),
    Thinking(Option<Effort>),
    Session(crate::SessionTarget),
    Stay,
    Discard(Option<crate::SessionTarget>),
    Request(uuid::Uuid),
    Reply,
    Decline,
    Dismiss,
    Deny,
    Allow,
    Navigate(std::sync::Arc<navigation::Target>),
    MoreSessions,
    Provider(crate::ProviderInfo),
    AddProvider,
    Browse(String),
    Connect(String),
    Login(String),
    Logout(String),
    Shortcut(usize),
    Change(ion_session::ItemId),
    Command(ion_session::ItemId),
    Job(uuid::Uuid),
    SendLine(uuid::Uuid),
    CloseInput(uuid::Uuid),
    Collect(uuid::Uuid),
    StopJob(uuid::Uuid),
    Agent(uuid::Uuid),
    SteerAgent(uuid::Uuid),
    StopAgent(uuid::Uuid),
    Recall(ion_tui::composer::HistoryEntry),
    Setting(Setting),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuKind {
    Model,
    ModelProvider,
    Speed,
    Scoped,
    Thinking,
    Settings,
    Providers,
    Manage,
    Login,
    Logout,
    Sessions,
    Discard,
    Inbox,
    Note(uuid::Uuid),
    Question(uuid::Uuid),
    Review(uuid::Uuid),
    Fork,
    Tree,
    Prompts,
    Changes,
    Commands,
    Job(uuid::Uuid),
    Agents,
    Agent,
    ControlInput,
    Help,
    SessionInfo,
}

pub(super) struct Menu {
    pub kind: MenuKind,
    pub parent: Option<Box<Menu>>,
    pub picker: Picker<Choice>,
    pub query: String,
    pub(in crate::app) all_rows: Vec<PickerRow<Choice>>,
    pub active: Option<Choice>,
    pub default_model: Option<Choice>,
    pub models: super::model_list::Models,
    loading: bool,
    token: u64,
    all_folders: bool,
    named_only: bool,
    sessions: sessions::Window,
    scope: Option<scoped::Draft>,
    pub scoped_rows: Option<Vec<PickerRow<Choice>>>,
    pub(super) show_all_models: bool,
    restore_models: bool,
    pub(super) browse_len: usize,
    pub show_path: bool,
    pub warning: Option<String>,
    pub detail: Option<String>,
    pub request: inbox::RequestView,
}

impl Choice {
    // Long commands and worker prompts may differ only beyond the visible
    // prefix. Disambiguate lookalikes without asking people to type IDs.
    fn distinguish(rows: &mut [PickerRow<Self>]) {
        if rows.len() < 2 {
            return;
        }
        let mut groups = std::collections::HashMap::new();
        for row in rows {
            let prefix = crate::display::clip(&row.label, 24);
            groups.entry(prefix).or_insert_with(Vec::new).push(row);
        }
        for group in groups.into_values().filter(|g| g.len() > 1) {
            for row in group {
                if let Self::Agent(id) | Self::Job(id) = row.id {
                    row.label
                        .insert_str(0, &format!("{:06x} · ", id.as_u128() & 0xffffff));
                }
            }
        }
    }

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
        if matches!(
            cmd.kind,
            Kind::Fork | Kind::Copy | Kind::Changes | Kind::Commands
        ) && !self.history_ready()
        {
            return;
        }
        self.composer.take();
        let command = if args.is_empty() {
            cmd.name.to_owned()
        } else {
            format!("{} {args}", cmd.name)
        };
        self.status = None;
        match cmd.kind {
            Kind::Login | Kind::Logout | Kind::Providers => {
                // Provider selectors stay local. Credential entry is never a draft.
                let _ = self.composer.remember(command);
            }
            Kind::Exit | Kind::ClearHistory => {}
            _ => self.remember_input(command, false),
        }
        let action = match cmd.kind {
            Kind::Inbox => {
                self.show_inbox();
                return;
            }
            Kind::Agents => Action::Agents,
            Kind::Commands => {
                self.review_commands();
                return;
            }
            Kind::Changes => {
                self.review_changes();
                return;
            }
            Kind::Help => {
                self.open_menu(MenuKind::Help, hotkeys::rows(), None);
                return;
            }
            Kind::Skills => {
                self.composer.insert(SKILL);
                return;
            }
            Kind::ClearHistory => {
                self.clear_input_history();
                return;
            }
            Kind::Exit => {
                self.actions.push_front(Action::Exit);
                return;
            }
            Kind::Compact => {
                if self.compacting || self.manual_compact != super::turns::ManualCompact::Idle {
                    self.status = Some("Compaction already running".into());
                    return;
                }
                self.manual_compact =
                    super::turns::ManualCompact::Queued((!args.is_empty()).then_some(args));
                return;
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
            Kind::Thinking if args.is_empty() => return self.thinking_menu(),
            Kind::Thinking if !self.can_think() => return,
            Kind::Thinking => {
                let levels = self.session.meta.thinking_choices();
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
                Action::Think(level.or(self.session.meta.effective_default()))
            }
            Kind::Providers => Action::Providers(None),
            Kind::Login if args.is_empty() => Action::ShowLogin,
            Kind::Login => Action::Login {
                provider: args,
                browse: false,
            },
            Kind::Logout if args.is_empty() => Action::ShowLogout,
            Kind::Logout => Action::Logout(args),
            Kind::New => return self.switch_to(None),
            Kind::Recover => {
                if self.passive {
                    self.queue_recovery();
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

    fn switch_to(&mut self, target: Option<crate::SessionTarget>) {
        // The startup picker has no conversation; its prompt belongs to the destination.
        if self.session.ephemeral
            && !matches!(self.inline_start, super::inline::Start::Picker)
            && (!self.transcript.items().is_empty()
                || self.replay_through.0 != 0
                || self.composer.has_draft()
                || self.pending.len() != 0)
            && self.active.is_none()
        {
            self.save_switch_draft();
            self.open_menu(
                MenuKind::Discard,
                vec![
                    PickerRow {
                        id: Choice::Stay,
                        label: "Keep this conversation".into(),
                        available: true,
                    },
                    PickerRow {
                        id: Choice::Discard(target),
                        label: "Discard and switch".into(),
                        available: true,
                    },
                ],
                None,
            );
        } else {
            self.actions
                .push_back(target.map_or(Action::New, Action::Switch));
        }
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
            for part in msg.parts.iter().filter_map(ion_ai::ContentPart::text) {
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
            .session
            .settings
            .as_ref()
            .is_some_and(|s| ion_harness::routes::is_unconfigured(&s.model))
        {
            self.status = Some("Select a model with /model before changing thinking".into());
            return false;
        }
        true
    }

    pub(super) fn thinking_menu(&mut self) {
        if !self.can_think() {
            return;
        }
        let active = self.session.settings.as_ref().and_then(|s| s.effort);
        let rows = self
            .session
            .meta
            .thinking_choices()
            .map(|level| PickerRow {
                id: Choice::Thinking(level),
                label: effort_label(level, self.session.meta),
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
        if kind == MenuKind::Fork {
            picker.reset_last(rows.clone());
        } else {
            picker.reset(rows.clone(), active.as_ref());
        }
        let mut models = super::model_list::Models::default();
        if matches!(kind, MenuKind::Model | MenuKind::Scoped) {
            models.measure_rows(&rows);
        }
        let parent = self
            .menu
            .take()
            .filter(|menu| {
                matches!(
                    (menu.kind, kind),
                    (
                        MenuKind::Inbox,
                        MenuKind::Question(_) | MenuKind::Review(_) | MenuKind::Note(_)
                    ) | (MenuKind::Commands, MenuKind::Job(_))
                        | (MenuKind::Agents, MenuKind::Agent)
                        | (MenuKind::Agent | MenuKind::Job(_), MenuKind::ControlInput)
                        | (MenuKind::Model, MenuKind::Scoped)
                        | (MenuKind::Model, MenuKind::Providers)
                        | (MenuKind::Providers, MenuKind::Manage)
                        | (MenuKind::Manage, MenuKind::Model)
                )
            })
            .map(|mut menu| {
                menu.picker.invalidate_paint();
                Box::new(menu)
            });
        self.menu = Some(Menu {
            kind,
            parent,
            picker,
            query: String::new(),
            all_rows: rows,
            active,
            default_model: None,
            models,
            loading: matches!(kind, MenuKind::Sessions | MenuKind::Model | MenuKind::Tree),
            token: self.menu_token,
            all_folders: false,
            named_only: false,
            sessions: sessions::Window::default(),
            scope: None,
            scoped_rows: None,
            show_all_models: false,
            restore_models: false,
            browse_len: 0,
            show_path: false,
            warning: None,
            detail: None,
            request: Default::default(),
        });
        self.scheduler.immediate();
    }

    pub(super) fn menu_key(&mut self, key: Key) -> bool {
        if matches!(key, Key::PageUp | Key::PageDown) {
            self.prepare_picker_page();
        }
        if self.request_key(key) {
            return true;
        }
        let Some(menu) = &mut self.menu else {
            return false;
        };
        if matches!(
            menu.kind,
            MenuKind::Settings | MenuKind::Model | MenuKind::Scoped
        ) {
            self.status = None;
            menu.warning = None;
        }
        if !menu.query.is_empty()
            && matches!(
                (menu.kind, key),
                (MenuKind::Settings, BACK) | (MenuKind::Scoped, CANCEL)
            )
        {
            menu.query.clear();
            menu.query_changed();
        } else if matches!(key, BACK | CANCEL) {
            self.menu = menu.parent.take().map(|mut m| {
                m.picker.invalidate_paint();
                *m
            });
            if let Some(parent) = self.menu.as_mut().filter(|m| m.kind == MenuKind::Model) {
                // Rebuild from the cache on return. Only restart an interrupted discovery.
                parent.restore_models = !parent.loading;
            }
        } else if menu.kind == MenuKind::Scoped {
            if let Some(action) = menu.scope_key(key, &mut self.model_scope) {
                self.actions.push_back(action);
            }
        } else if key == EDIT_LIST && menu.kind == MenuKind::Model {
            self.actions.push_back(Action::ScopedModels);
        } else if key == PROVIDERS && menu.kind == MenuKind::Model {
            // Browsing a provider already has a provider list above it. Reuse
            // that list rather than nesting another copy of the same flow.
            if let Some(mut manage) = menu.parent.take() {
                self.menu = manage.parent.take().map(|mut m| {
                    m.picker.invalidate_paint();
                    *m
                });
                return true;
            }
            let preferred = if menu.query.is_empty()
                && self
                    .session
                    .settings
                    .as_ref()
                    .is_some_and(|s| !s.model_available)
            {
                None
            } else {
                menu.provider_id()
            };
            self.actions.push_back(Action::Providers(preferred));
        } else if key == SORT && menu.kind == MenuKind::Sessions {
            menu.sessions.newest = !menu.sessions.newest;
            menu.filter(None);
        } else if key == NAMED && menu.kind == MenuKind::Sessions {
            menu.named_only = !menu.named_only;
            menu.query_changed();
        } else if key == PATH && menu.kind == MenuKind::Sessions {
            menu.show_path = !menu.show_path;
        } else if menu.kind == MenuKind::Model && matches!(key, PROVIDER | SCOPE | Key::ShiftTab) {
            self.choose_model_provider();
        } else if key == ALL && menu.kind == MenuKind::Model {
            menu.toggle_model_scope();
        } else if key == SCOPE && menu.kind == MenuKind::Sessions {
            self.menu_token += 1;
            menu.token = self.menu_token;
            menu.all_folders = !menu.all_folders;
            menu.sessions.reset_scope();
            menu.loading = true;
            menu.all_rows.clear();
            menu.filter(None);
        } else {
            if matches!(menu.kind, MenuKind::Help | MenuKind::SessionInfo) {
                menu.key(key);
                return true;
            }
            let Some(choice) = menu.key(key) else {
                return true;
            };
            let save = key == SAVE;
            let action = match choice {
                Choice::ModelProvider(provider) => {
                    if let Some(mut parent) = menu.parent.take() {
                        if parent.models.filter != provider {
                            parent.models.filter = provider;
                            parent.query_changed();
                        }
                        self.menu = Some(*parent);
                    }
                    return true;
                }
                Choice::Model(id) => {
                    let level = models::resolve(&menu.all_rows, &menu.query).effort;
                    self.pick_model(id, level, save);
                    return true;
                }
                Choice::Pick(mut pick) => {
                    pick.save |= save;
                    self.finish_pick(pick);
                    return true;
                }
                Choice::Thinking(level) if matches!(key, SAVE | Key::Backspace) => {
                    let saved = self.session.meta.marks_default(level);
                    match level {
                        Some(_) if save && !saved => {
                            self.actions.push_back(Action::SaveThinking(level))
                        }
                        _ if !save && saved => self.actions.push_back(Action::SaveThinking(None)),
                        _ => {}
                    }
                    return true;
                }
                Choice::Thinking(level) => Action::Think(level),
                Choice::Session(id) => {
                    self.menu = None;
                    self.switch_to(Some(id));
                    return true;
                }
                Choice::Stay => {
                    self.menu = None;
                    return true;
                }
                Choice::Discard(target) => target.map_or(Action::New, Action::Switch),
                Choice::Request(id) => {
                    self.show_request(id);
                    return true;
                }
                Choice::Reply
                | Choice::Decline
                | Choice::Dismiss
                | Choice::Deny
                | Choice::Allow => return true,
                Choice::Navigate(target) => std::sync::Arc::unwrap_or_clone(target).select(),
                Choice::MoreSessions => {
                    menu.more_sessions();
                    return true;
                }
                Choice::Provider(provider) => {
                    self.manage_provider(provider);
                    return true;
                }
                Choice::Browse(id) => {
                    self.start_models(&format!("{id}/"));
                    return true;
                }
                Choice::Connect(id) => Action::Login {
                    provider: id,
                    browse: true,
                },
                Choice::AddProvider => Action::AddProvider,
                Choice::Login(id) => Action::Login {
                    provider: id,
                    browse: false,
                },
                Choice::Logout(id) => Action::Logout(id),
                Choice::Job(id) => {
                    self.open_menu(MenuKind::Job(id), vec![], None);
                    return true;
                }
                Choice::SendLine(_) | Choice::SteerAgent(_)
                    if menu.kind != MenuKind::ControlInput =>
                {
                    // Keep the typed target on the confirmation row, separate from
                    // the prompt and its recall, even if the roster changes.
                    let target = menu.target_label().unwrap_or("Unavailable");
                    let stdin = matches!(choice, Choice::SendLine(_));
                    let label = if stdin {
                        target.to_owned()
                    } else {
                        format!("Steer agent · {target}")
                    };
                    let row = PickerRow {
                        id: choice,
                        label,
                        available: true,
                    };
                    self.status = None;
                    self.open_menu(MenuKind::ControlInput, vec![row], None);
                    if stdin && let Some(menu) = &mut self.menu {
                        menu.detail = Some("Recorded locally · not for secrets".into());
                    }
                    return true;
                }
                Choice::SendLine(id) => Action::Interact {
                    id,
                    input: Some(format!("{}\n", menu.query)),
                },
                Choice::CloseInput(id) => Action::Interact {
                    id,
                    input: Some(String::new()),
                },
                Choice::Collect(id) => Action::Interact { id, input: None },
                Choice::StopJob(id) => Action::StopJob(id),
                Choice::Agent(run) => {
                    self.agent_actions(run);
                    return true;
                }
                Choice::SteerAgent(run) => Action::SteerAgent {
                    run,
                    text: menu.query.trim().into(),
                },
                Choice::StopAgent(run) => Action::StopAgent(run),
                Choice::Command(id) => {
                    self.menu = None;
                    self.set_mode(crate::Mode::Viewer);
                    let header = self.transcript.operator_source(id).unwrap_or(id);
                    self.viewport.focus_item(header);
                    self.open_selected_log(id);
                    return true;
                }
                Choice::Change(id) => {
                    self.open_change(id, key == REVISE);
                    return true;
                }
                Choice::Recall(entry) => {
                    self.menu = None;
                    if !self.composer.recall_entry(entry) {
                        self.status = Some(
                            "Send or undo the edited recall (Ctrl+-) before choosing another"
                                .into(),
                        );
                    }
                    self.dismiss_complete();
                    return true;
                }
                Choice::Shortcut(_) => return true,
                Choice::Setting(setting) => {
                    let requested = match key {
                        OFF => Some(false),
                        ON => Some(true),
                        _ => None,
                    };
                    self.change_setting(setting, requested);
                    return true;
                }
            };
            // Keep the line in its own editor until admission, never the prompt.
            if !action.sends_line() {
                self.menu = None;
            }
            self.actions.push_back(action);
        }
        true
    }
}
