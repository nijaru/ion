use ion_agent::SessionClient;

use super::{Action, Choice, MenuKind, PickerRow, TuiApp};

fn agents(session: &SessionClient) -> Vec<PickerRow<Choice>> {
    session
        .delegations()
        .into_iter()
        .map(|agent| {
            let run = agent.id().to_string();
            let state = if agent.stopping() {
                "stopping"
            } else if agent.background() {
                "background"
            } else {
                "foreground"
            };
            let label = super::prompts::preview(String::new(), agent.label().unwrap_or("Agent"), 0);
            let model = agent.model();
            PickerRow {
                label: format!(
                    "{}  {label} · {state} · {}/{}",
                    &run[run.len() - 8..],
                    model.provider.0,
                    model.model.0
                ),
                id: Choice::Agent(agent.id()),
                available: !agent.stopping(),
            }
        })
        .collect()
}

impl TuiApp {
    pub(in crate::app) fn show_agents(&mut self, session: &SessionClient) {
        self.open_menu(MenuKind::Agents, agents(session), None);
    }

    // Keep the roster fresh, but never retarget an open control menu.
    // The terminal resolves that menu's exact run again at dispatch.
    pub(in crate::app) fn refresh_agents(&mut self, session: &SessionClient) {
        let count = session.delegation_count();
        if self.activity.agents != count {
            self.activity.agents = count;
            self.scheduler.immediate();
        }
        if let Some(run) = self.selected_agent() {
            let target = session.delegation(*run);
            if target.is_none_or(|agent| agent.stopping())
                && let Some(menu) = &mut self.menu
            {
                menu.detail = Some("Agent no longer accepting controls · Esc to return".into());
                menu.all_rows.clear();
                menu.filter(None);
                self.scheduler.immediate();
            }
            return;
        }
        let Some(menu) = self.menu.as_mut().filter(|m| m.kind == MenuKind::Agents) else {
            return;
        };
        let rows = agents(session);
        if rows != menu.all_rows {
            let selected = menu.picker.selected().map(|row| row.id.clone());
            menu.all_rows = rows;
            menu.filter(selected);
            self.scheduler.immediate();
        }
    }

    pub(in crate::app) fn selected_agent(&self) -> Option<&uuid::Uuid> {
        let menu = self
            .menu
            .as_ref()
            .filter(|menu| menu.kind == MenuKind::Agent)?;
        match &menu.picker.selected()?.id {
            Choice::SteerAgent(run) | Choice::StopAgent(run) => Some(run),
            _ => None,
        }
    }

    pub(in crate::app) fn agent_activity(&mut self, run: &uuid::Uuid, activity: &str) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        let detail = super::prompts::preview(format!("Run {run} · "), activity, 0);
        if menu.detail.as_ref() != Some(&detail) {
            menu.detail = Some(detail);
            self.scheduler.immediate();
        }
    }

    pub(super) fn agent_actions(&mut self, run: uuid::Uuid) {
        let rows = vec![
            PickerRow {
                id: Choice::SteerAgent(run),
                label: "Steer with a correction".into(),
                available: true,
            },
            PickerRow {
                id: Choice::StopAgent(run),
                label: "Request stop".into(),
                available: true,
            },
        ];
        self.open_menu(MenuKind::Agent, rows, None);
        if let Some(menu) = &mut self.menu {
            menu.detail = Some(format!("Run {run}"));
        }
    }

    pub(super) fn agent_command(&mut self, args: &str) {
        let (verb, args) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let args = args.trim_start();
        let (id, text) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let text = text.trim();
        let action = match (verb, id.parse()) {
            ("stop", Ok(run)) if text.is_empty() => Action::StopAgent(run),
            ("steer", Ok(run)) if !text.is_empty() && text.len() <= 100 * 1024 => {
                Action::SteerAgent {
                    run,
                    text: text.into(),
                }
            }
            _ => {
                self.status =
                    Some("Use /agents, /agents steer RUN MESSAGE or /agents stop RUN".into());
                return;
            }
        };
        self.composer.take();
        self.status = None;
        self.actions.push_back(action);
    }
}
