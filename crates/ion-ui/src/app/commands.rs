use ion_ai::Effort;

use super::{Action, TuiApp, turns::Phase};
use crate::{Key, Picker, PickerRow};

mod agents;
mod changes;
pub(super) mod decision;
mod dispatch;
mod executions;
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

fn marks_default(meta: crate::ModelMeta, level: Option<Effort>) -> bool {
    meta.default_effort.is_some() && meta.effective_default() == level
}

fn configurable_thinking(meta: crate::ModelMeta) -> bool {
    meta.efforts.levels().any(|e| e != Effort::Off)
}

pub(super) fn thinking_choices(
    meta: crate::ModelMeta,
) -> impl Iterator<Item = Option<Effort>> + Clone {
    std::iter::once(None).chain(meta.efforts.levels().map(Some))
}

pub(super) fn effort_label(level: Option<Effort>, meta: crate::ModelMeta) -> String {
    if level.is_none()
        && let Some(saved) = meta.default_effort
    {
        if meta.effective_default().is_none() {
            return format!("default  (saved {} unavailable)", saved.label());
        }
        "provider default".into()
    } else if marks_default(meta, level) {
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
    Agent,
    Model,
    Scoped,
    Speed,
    Thinking,
    Settings,
    Providers,
    Login,
    Logout,
    Resume,
    Changes,
    Commands,
    Fork,
    Tree,
    Clone,
    Recover,
    New,
    Compact,
    Skills,
    Templates,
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
            Kind::Agent,
            "/agent",
            "Switch to Ion or manage external ACP agents",
            true,
        ),
        Self::new(
            Kind::Thinking,
            "/thinking",
            "Choose thinking effort or set a model default",
            true,
        ),
        Self::new(
            Kind::Speed,
            "/speed",
            "Choose speed or set a model default",
            false,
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
            "Reload configuration, instructions, skills, templates and MCP",
            false,
        ),
        Self::new(Kind::Copy, "/copy", "Copy the last reply (Ctrl+X)", false),
        Self::new(
            Kind::Skills,
            SKILL,
            "Choose a skill (Tab to complete)",
            false,
        ),
        Self::new(
            Kind::Templates,
            "/prompts",
            "Choose a prompt template to edit",
            false,
        ),
        Self::new(Kind::Help, "/help", "Show commands and shortcuts", false),
        Self::new(
            Kind::ClearHistory,
            "/clear-history",
            "Clear workspace input history",
            false,
        ),
        Self::new(Kind::Exit, "/quit", "Stop work and exit", false),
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
    Agents,
    Agent(String, Option<crate::AgentOption>),
    ConfigureAgent(String, crate::AgentChange, [u8; 32]),
    Continue,
    StartEmpty,
    History,
    Model(String),
    ModelProvider(Option<String>),
    Pick(models::Pick),
    Thinking(Option<Effort>),
    Speed(bool),
    Session(crate::SessionTarget),
    Stay,
    Discard(std::sync::Arc<crate::Navigation>),
    Reply,
    Decline,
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
    ReportedChange(ion_session::ItemId),
    PublishedChange {
        id: ion_session::ItemId,
        before: Option<ion_session::ItemId>,
        after: Option<ion_session::ItemId>,
        context: String,
    },
    Command(ion_session::ItemId),
    Job(uuid::Uuid),
    SendLine(uuid::Uuid),
    CloseInput(uuid::Uuid),
    Collect(uuid::Uuid),
    StopJob(uuid::Uuid),
    Recall(std::sync::Arc<prompts::Recall>),
    Template(String),
    Setting(Setting),
    SearchRoute(ion_harness::config::SearchRoute),
}

pub(super) enum MenuScreen {
    Agents,
    ManageAgent(String),
    Handoff(agents::Handoff),
    Models(models::ModelBrowser),
    ModelProvider,
    Speed,
    Scoped(scoped::ScopedBrowser),
    SearchProviders(Vec<ion_harness::config::SearchRoute>),
    Thinking,
    Settings,
    Providers,
    Manage(String),
    Login,
    Logout,
    Sessions(sessions::SessionBrowser),
    Discard(&'static str),
    Question(decision::RequestScreen),
    Review(decision::RequestScreen),
    Fork,
    Tree {
        loading: bool,
    },
    Prompts,
    Templates,
    Changes,
    Commands,
    Job {
        id: uuid::Uuid,
        detail: Option<String>,
    },
    ControlInput,
    Help,
    SessionInfo,
}

pub(super) struct Menu {
    pub screen: MenuScreen,
    pub parent: Option<Box<Menu>>,
    pub picker: Picker<Choice>,
    navigated: bool,
    pub query: String,
    pub(in crate::app) all_rows: Vec<PickerRow<Choice>>,
    pub active: Option<Choice>,
    pub warning: Option<String>,
    token: u64,
}

impl Choice {
    // Long commands may differ only beyond the visible prefix.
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
                if let Self::Job(id) = row.id {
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

pub(super) fn template_label(template: &ion_harness::templates::Template) -> String {
    let mut label = format!("/{}", template.name);
    if let Some(hint) = &template.argument_hint {
        label.push(' ');
        label.push_str(hint);
    }
    label
}

impl TuiApp {
    pub(super) fn submit_command(&mut self, follow_up: bool) {
        let text = self.ui.composer.text().trim_start();
        let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        if let Some(cmd) = Command::ALL.iter().find(|cmd| cmd.name == name) {
            let args = args.trim();
            if !cmd.args && !args.is_empty() {
                self.ui.status = Some(format!(
                    "{name} takes no arguments · Use // to send as text"
                ));
                return;
            }
            self.run_command(cmd, args.to_owned());
        } else if let Some(template) = self.session.complete.template(name) {
            match template.expand(args) {
                Ok(text) if self.can_submit_prompt(follow_up) => {
                    self.queue_expansion(text, self.delivery(follow_up));
                }
                Ok(_) => {}
                Err(err) => self.ui.status = Some(err.into()),
            }
        } else {
            self.ui.status = Some(format!(
                "Unknown command {name:?}. Type /help for commands."
            ));
        }
    }

    pub(super) fn refresh_template_picker(&mut self) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        if !matches!(menu.screen, MenuScreen::Templates) {
            return;
        }
        let prompts = &self.session.complete.prompts;
        menu.warning.clone_from(&prompts.warning);
        menu.all_rows = prompts
            .templates
            .iter()
            .map(|template| PickerRow {
                id: Choice::Template(template.name.clone()),
                label: format!("{} · {}", template_label(template), template.description),
                available: true,
            })
            .collect();
        // Invalidate the old confirmation even if a name exists in both workspaces.
        menu.filter(None);
        self.session.scheduler.immediate();
    }

    fn run_command(&mut self, cmd: &Command, args: String) {
        if matches!(
            cmd.kind,
            Kind::Fork | Kind::Copy | Kind::Changes | Kind::Commands
        ) && !self.history_ready()
        {
            return;
        }
        self.ui.composer.take();
        let command = if args.is_empty() {
            cmd.name.to_owned()
        } else {
            format!("{} {args}", cmd.name)
        };
        self.ui.status = None;
        match cmd.kind {
            Kind::Login | Kind::Logout | Kind::Providers => {
                // Provider selectors stay local. Credential entry is never a draft.
                let _ = self.ui.composer.remember(command);
            }
            Kind::Exit | Kind::ClearHistory => {}
            _ => self.remember_input(command, false),
        }
        let action = match cmd.kind {
            Kind::Commands => {
                self.review_commands();
                return;
            }
            Kind::Changes => {
                self.review_changes();
                return;
            }
            Kind::Help => {
                self.open_menu(MenuScreen::Help, hotkeys::rows(), None);
                return;
            }
            Kind::Templates => {
                self.open_menu(MenuScreen::Templates, Vec::new(), None);
                self.refresh_template_picker();
                return;
            }
            Kind::Skills => {
                self.ui.composer.insert(SKILL);
                return;
            }
            Kind::ClearHistory => {
                self.clear_input_history();
                return;
            }
            Kind::Exit => {
                self.session.actions.push_front(Action::Exit);
                return;
            }
            Kind::Compact => {
                if let Some(peer) = self.session.snapshot.peer() {
                    self.ui.status = Some(format!("{peer} manages its own context"));
                    return;
                }
                // Manual compaction owns the stop key and any input queued
                // behind it. Never take those away from an existing task.
                let phase = self.phase();
                if phase != Phase::Idle {
                    let reason = match phase {
                        Phase::Running => super::host::TURN_ACTIVE,
                        Phase::Paused => super::host::TURN_PAUSED,
                        Phase::Compacting => "Compaction already running",
                        _ => "Compact when the session is idle",
                    };
                    self.ui.status = Some(reason.into());
                    return;
                }
                self.session.warning = None;
                self.session.manual_compact =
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
            Kind::Reload => Action::Reload,
            Kind::Copy => {
                self.copy_answer();
                return;
            }
            Kind::Model if args.is_empty() => {
                self.start_models("");
                return;
            }
            Kind::Model => Action::FindModel(args),
            Kind::Speed => return self.speed_menu(),
            Kind::Thinking if args.is_empty() => return self.thinking_menu(),
            Kind::Thinking if !self.can_think() => return,
            Kind::Thinking => {
                // The peer may advertise different choices after model selection.
                // Keep menus advisory, but forward explicit levels for live validation.
                let meta = self.session.snapshot.meta;
                let levels = thinking_choices(meta);
                let matches = |&level: &Option<Effort>| effort(level).eq_ignore_ascii_case(&args);
                let Some(level) = levels.clone().find(matches).or_else(|| {
                    self.session.snapshot.peer()?;
                    Effort::levels().map(Some).find(matches)
                }) else {
                    let available = levels.map(effort).collect::<Vec<_>>().join(", ");
                    self.ui.status = Some(format!(
                        "Thinking level unsupported · Available: {available}"
                    ));
                    return;
                };
                Action::Think(level.or(meta.effective_default()))
            }
            Kind::Agent if args.is_empty() => Action::Agents,
            Kind::Agent => Action::Agent(args, None),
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
                if self.session.passive {
                    self.session.warning = None;
                    self.queue_recovery();
                } else {
                    self.ui.status = Some("No paused turn to recover".into());
                }
                return;
            }
            Kind::Resume => {
                if let Some(reason) = &self.session.snapshot.resume_disabled {
                    self.ui.status = Some(reason.clone());
                } else {
                    self.start_sessions();
                }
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
                if self.busy() {
                    self.ui.status = Some("Stop the current turn before cloning".into());
                    return;
                }
                Action::Navigate(crate::Navigation::CloneSession)
            }
        };
        self.session.actions.push_back(action);
    }

    fn switch_to(&mut self, target: Option<crate::SessionTarget>) {
        // The startup picker has no conversation; its prompt belongs to the destination.
        if self.session.snapshot.ephemeral
            && !matches!(self.ui.inline_start, super::inline::Start::Picker)
            && (!self.session.transcript.items().is_empty()
                || self.session.replay_through.0 != 0
                || self.ui.composer.has_draft()
                || self.ui.composer.has_cuts()
                || self.session.pending.len() != 0)
            && self.session.active.is_none()
        {
            self.save_switch_draft();
            self.confirm_discard(
                "Discard memory-only conversation?",
                crate::Navigation::Open(target),
            );
        } else {
            self.session
                .actions
                .push_back(Action::Navigate(crate::Navigation::Open(target)));
        }
    }

    pub(super) fn confirm_discard(&mut self, title: &'static str, target: crate::Navigation) {
        self.open_menu(
            MenuScreen::Discard(title),
            vec![
                PickerRow {
                    id: Choice::Stay,
                    label: "Keep this conversation".into(),
                    available: true,
                },
                PickerRow {
                    id: Choice::Discard(target.into()),
                    label: "Discard and switch".into(),
                    available: true,
                },
            ],
            None,
        );
    }

    fn history_ready(&mut self) -> bool {
        if self.session.transcript.rev() < self.session.replay_through {
            self.ui.status = Some("Session history is loading · Try again".into());
            self.session.scheduler.immediate();
            return false;
        }
        true
    }

    pub(super) fn copy_answer(&mut self) {
        if !self.history_ready() {
            return;
        }
        self.session.scheduler.immediate();
        let mut text = String::new();
        if let Some(msg) = self.session.transcript.last_reply() {
            for part in msg.parts.iter().filter_map(ion_ai::ContentPart::text) {
                if text.len() + part.len() > crate::screen::CLIPBOARD_LIMIT {
                    self.ui.status = Some("Assistant text exceeds 64 KiB clipboard limit".into());
                    return;
                }
                text.push_str(part);
            }
        }
        if text.trim().is_empty() {
            self.ui.status = Some("No committed assistant text to copy".into());
        } else {
            self.session.copy = Some(text);
            self.ui.status = Some("Clipboard copy requested".into());
        }
    }

    fn can_think(&mut self) -> bool {
        if self
            .session
            .snapshot
            .settings
            .as_ref()
            .is_some_and(|s| ion_harness::routes::is_unconfigured(&s.model))
        {
            self.ui.status = Some("Select a model with /model before changing thinking".into());
            return false;
        }
        true
    }

    pub(super) fn set_model_meta(&mut self, meta: crate::ModelMeta) {
        let old = std::mem::replace(&mut self.session.snapshot.meta, meta);
        if old.efforts != meta.efforts {
            self.session.complete.invalidate_thinking();
        }
        if (old.efforts != meta.efforts || old.default_effort != meta.default_effort)
            && let Some(menu) = &mut self.session.menu
        {
            menu.refresh_effort(meta);
        }
        self.session.scheduler.immediate();
    }

    pub(super) fn thinking_menu(&mut self) {
        if !self.can_think() {
            return;
        }
        let active = self
            .session
            .snapshot
            .settings
            .as_ref()
            .and_then(|s| s.effort);
        if !configurable_thinking(self.session.snapshot.meta) {
            let message = if self.session.snapshot.peer().is_some() {
                "No confirmed thinking levels for this ACP model"
            } else {
                "This model has no configurable thinking levels"
            };
            self.ui.status = Some(message.into());
            return;
        }
        let rows = thinking_rows(self.session.snapshot.meta);
        self.open_menu(MenuScreen::Thinking, rows, Some(Choice::Thinking(active)));
    }
}

fn thinking_rows(meta: crate::ModelMeta) -> Vec<PickerRow<Choice>> {
    thinking_choices(meta)
        .map(|level| PickerRow {
            id: Choice::Thinking(level),
            label: effort_label(level, meta),
            available: true,
        })
        .collect()
}
