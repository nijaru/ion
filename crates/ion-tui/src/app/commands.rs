use ion_wire::Effort;

use super::{Action, TuiApp};
use crate::{Key, Picker, PickerRow};

const HELP: &str = "/model (Ctrl+P) · /thinking (Shift+Tab) · /compact [instructions]\n/new, /clear · /sessions, /resume · /quit, /exit · /help\nCtrl+O history · Ctrl+T thinking visibility · Esc stop · Alt+Enter queue · Ctrl+Z undo · // literal slash";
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
        Self::new(Kind::New, "/new", "Start a fresh session", false),
        Self::new(Kind::New, "/clear", "Clear and start fresh", false),
        Self::new(Kind::Sessions, "/sessions", "Browse saved sessions", false),
        Self::new(Kind::Resume, "/resume", "Resume or pick session", false),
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

pub(super) struct Menu {
    pub title: &'static str,
    pub picker: Picker<Choice>,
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
        self.open_menu("Thinking", rows, Some(Choice::Thinking(active)));
    }

    pub(super) fn open_menu(
        &mut self,
        title: &'static str,
        rows: Vec<PickerRow<Choice>>,
        active: Option<Choice>,
    ) {
        let mut picker = Picker::default();
        picker.select(active.filter(|id| rows.iter().any(|row| &row.id == id)));
        picker.replace(rows);
        self.menu = Some(Menu { title, picker });
        self.scheduler.immediate();
    }

    pub(super) fn menu_key(&mut self, key: Key) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        if matches!(key, Key::Escape | Key::Ctrl('c')) {
            self.menu = None;
        } else if let Some(choice) = menu.picker.key(key) {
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
