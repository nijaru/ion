use ion_wire::Effort;

use super::{Action, TuiApp};
use crate::{Key, Picker, PickerRow};

const HELP: &str = "/model (Ctrl+P) · /thinking (Shift+Tab) · /compact [instructions]\n/new, /clear · /sessions, /resume · /quit, /exit · /help\nCtrl+O history · Ctrl+T thinking visibility · Esc stop · Alt+Enter queue · // literal slash";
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
        let action = match name {
            "/help" => {
                self.status = Some(HELP.into());
                return;
            }
            "/quit" | "/exit" => {
                self.actions.push_front(Action::Exit);
                return;
            }
            "/compact" => Action::Compact((!args.is_empty()).then(|| args.to_owned())),
            "/model" => Action::Models,
            "/thinking" if args.is_empty() => {
                self.thinking_menu();
                return;
            }
            "/thinking" => {
                let Some(level) = LEVELS.into_iter().find(|&level| effort(level) == args) else {
                    self.status =
                        Some("Usage: /thinking [off|minimal|low|medium|high|xhigh]".into());
                    return;
                };
                Action::Think(level)
            }
            "/new" | "/clear" => Action::New,
            "/resume" if self.passive => Action::Resume,
            "/sessions" | "/resume" => Action::Sessions,
            _ => {
                self.status = Some(format!(
                    "Unknown command {name:?}. Type /help for commands."
                ));
                return;
            }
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
