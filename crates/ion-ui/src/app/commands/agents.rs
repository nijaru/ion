use super::{Choice, MenuScreen, TuiApp, decision::RequestView};
use crate::{AgentChange, Destination, Key, PickerRow, TuiHost};
use ion_agent::AgentErrorKind;
use ion_harness::config::ANTIGRAVITY;

fn row(id: Choice, label: impl Into<String>) -> PickerRow<Choice> {
    PickerRow {
        id,
        label: label.into(),
        available: true,
    }
}

pub(in crate::app) struct Handoff {
    pub(super) target: Destination,
    pub(super) excerpt: String,
    pub(in crate::app) view: Option<RequestView>,
    failure: Option<AgentErrorKind>,
    ephemeral: bool,
}

impl Handoff {
    pub(super) fn title(&self) -> String {
        let label = match self.failure {
            Some(AgentErrorKind::SessionNotFound) => "Saved session not found",
            Some(AgentErrorKind::ResumeUnsupported) => "Resume unsupported",
            _ if self.target.owner.is_some() => "Switch to ACP",
            _ => "Switch to Ion",
        };
        if self
            .target
            .id
            .starts_with(ion_harness::routes::UNCONFIGURED_PROVIDER)
        {
            return format!("{label} · no native model configured");
        }
        format!("{label} · {}", self.target.id)
    }

    pub(in crate::app) fn detail(&self, room: u16) -> &'static str {
        let (full, compact) = if self.ephemeral {
            (
                "Same workspace · replaces this memory-only conversation",
                "Replaces unsaved chat",
            )
        } else {
            (
                "New conversation · same workspace · nothing sent until you prompt",
                "New conversation",
            )
        };
        if crate::display::width(full, room) <= usize::from(room) {
            full
        } else {
            compact
        }
    }

    pub(super) fn preview(&mut self, key: Key, width: u16) {
        if key == Key::Tab {
            self.view = self
                .view
                .is_none()
                .then(|| RequestView::excerpt(&self.excerpt, width));
        } else if let Some(view) = &mut self.view {
            view.page(key == Key::PageDown);
        }
    }
}

impl TuiApp {
    pub(in crate::app) fn agents(&mut self, host: &impl TuiHost) -> Result<(), String> {
        let peers = host.agent_options()?;
        let choice = |id: &str| Choice::Agent(id.into(), peers.get(id).cloned());
        let mut rows = vec![row(choice("ion"), "Ion · built-in")];
        for id in peers.keys() {
            rows.push(row(choice(id), format!("{id} · ACP")));
        }
        if !peers.contains_key(ANTIGRAVITY)
            && let Some(expected) = host.antigravity_candidate()
        {
            rows.push(row(
                Choice::ConfigureAgent(
                    ANTIGRAVITY.into(),
                    AgentChange::EnableAntigravity,
                    expected,
                ),
                "Antigravity (Set up)",
            ));
        }
        let active = self.session.snapshot.peer().unwrap_or("ion");
        self.push_menu(MenuScreen::Agents, rows, Some(choice(active)));
        Ok(())
    }

    pub(super) fn manage_agent(&mut self, id: String, peer: crate::AgentOption) {
        let expected = peer.configuration;
        let rows = vec![
            row(Choice::Agent(id.clone(), Some(peer)), "Switch agent"),
            row(Choice::Browse(id.clone()), "Browse models"),
            row(
                Choice::ConfigureAgent(id.clone(), AgentChange::Refresh, expected),
                "Refresh models",
            ),
            row(
                Choice::ConfigureAgent(id.clone(), AgentChange::Disable, expected),
                "Disable agent",
            ),
        ];
        self.push_menu(MenuScreen::ManageAgent(id), rows, None);
    }

    pub(in crate::app) async fn agent_failure(
        &mut self,
        session: &ion_agent::Session,
        reason: AgentErrorKind,
    ) {
        let Some(settings) = &mut self.session.snapshot.settings else {
            return;
        };
        let peer = &settings.model.provider.0;
        match reason {
            AgentErrorKind::AuthRequired => {
                self.session.warning = Some(format!("Sign in with {peer} first"))
            }
            AgentErrorKind::SessionNotFound | AgentErrorKind::ResumeUnsupported => {
                let target = Destination {
                    connection: None,
                    id: format!("{peer}/{}", settings.model.model.0),
                    owner: settings.peer_id.clone(),
                    options: crate::ModelOptions {
                        effort: crate::EffortChoice::Exact(settings.effort),
                        ..Default::default()
                    },
                };
                match session.handoff_excerpt().await {
                    Ok(Some(excerpt)) => self.offer_handoff(target, excerpt, Some(reason)),
                    Ok(None) => {}
                    Err(err) => self.session.warning = Some(err.to_string()),
                }
            }
            AgentErrorKind::UnsupportedEffort(level) => {
                // A change made while the peer was configuring belongs to the next turn.
                if settings.effort != Some(level) {
                    return;
                }
                self.session.warning = Some(match session.set_effort(None).await {
                    Ok(()) => {
                        settings.effort = None;
                        format!(
                            "Peer rejected thinking level {}; reset to provider default",
                            level.label()
                        )
                    }
                    Err(err) => format!("Could not reset rejected thinking level: {err}"),
                });
            }
            AgentErrorKind::Other => {}
        }
    }

    pub(in crate::app) fn offer_handoff(
        &mut self,
        target: Destination,
        excerpt: String,
        failure: Option<AgentErrorKind>,
    ) {
        let mut rows = Vec::new();
        if failure.is_some() {
            rows.push(row(Choice::History, "View history"));
        }
        let size = excerpt.len().div_ceil(1024);
        rows.push(row(
            Choice::Continue,
            format!("Continue with recent context (~{size} KiB)"),
        ));
        rows.push(row(Choice::StartEmpty, "Start empty"));
        self.ui.status = None;
        self.open_menu(
            MenuScreen::Handoff(Handoff {
                target,
                excerpt,
                failure,
                view: None,
                ephemeral: self.session.snapshot.ephemeral,
            }),
            rows,
            None,
        );
        // The Enter that opened this picker can repeat across terminal reads.
        // Require navigation before authorizing a transfer of context.
        if let Some(menu) = &mut self.session.menu {
            menu.picker.clear_selection();
        }
    }
}
