use super::{Choice, Menu, MenuScreen};
use crate::{PickerRow, ProviderAccess, ProviderInfo, TuiApp, TuiHost};

impl ProviderInfo {
    fn configured(&self) -> bool {
        match self.access {
            ProviderAccess::Subscription { usable, .. } => usable,
            ProviderAccess::Key { present, .. } => present || self.saved,
            ProviderAccess::NoKey | ProviderAccess::Mixed | ProviderAccess::Agent => true,
            ProviderAccess::Error(_) | ProviderAccess::Unrouted => false,
        }
    }

    fn status(&self) -> &str {
        match &self.access {
            ProviderAccess::Subscription { status, .. } | ProviderAccess::Error(status) => status,
            ProviderAccess::Key { present: true, .. } if self.saved => "Environment + saved",
            ProviderAccess::Key { present: true, .. } => "Environment",
            ProviderAccess::Key { .. } if self.saved => "Saved",
            ProviderAccess::Key { .. } => "Not set",
            ProviderAccess::Agent if self.id == ion_harness::config::ANTIGRAVITY => {
                "CLI auth via agy"
            }
            ProviderAccess::Agent => "CLI auth",
            ProviderAccess::NoKey => "No key",
            ProviderAccess::Mixed => "Varies by model",
            ProviderAccess::Unrouted => "Saved · No model configured",
        }
    }

    fn method(&self) -> &str {
        match self.access {
            ProviderAccess::Agent => "ACP peer",
            ProviderAccess::Subscription { .. } => "OAuth",
            ProviderAccess::Key { .. } | ProviderAccess::Unrouted => "API key",
            ProviderAccess::NoKey | ProviderAccess::Mixed => "Custom",
            ProviderAccess::Error(_) => "Error",
        }
    }
}

fn row(id: Choice, label: impl Into<String>) -> PickerRow<Choice> {
    PickerRow {
        id,
        label: label.into(),
        available: true,
    }
}

impl Menu {
    pub(in crate::app) fn paint_providers(
        &mut self,
        frame: &mut crate::Frame,
        list: std::ops::Range<u16>,
        ready: bool,
    ) {
        use crate::{
            display::{clip, clip_middle, content_width, margin},
            view::style::{BRAND, DIM, SELECT},
        };
        let w = frame.size().0;
        let x = margin(w);
        let room = content_width(w).saturating_sub(4);
        let name = self
            .all_rows
            .iter()
            .filter_map(|r| match &r.id {
                Choice::Provider(p) => Some(p.id.len().min(24) as u16),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            .min((room / 2).max(10));
        let empty = self.empty_text();
        self.picker.paint_with(
            frame,
            x,
            list,
            Some(empty),
            ready,
            |frame, area, rows, selected| {
                for (i, (y, r)) in area.zip(rows).enumerate() {
                    let style = if Some(i) == selected {
                        frame.put_str(x, y, "›", BRAND);
                        SELECT
                    } else {
                        crate::Style::default()
                    };
                    if self.active.as_ref() == Some(&r.id) {
                        frame.put_str(x + 2, y, "✓", BRAND);
                    }
                    let Choice::Provider(p) = &r.id else {
                        frame.put_str(x + 4, y, &clip(&r.label, room), style);
                        continue;
                    };
                    frame.put_str(x + 4, y, &clip_middle(&p.id, name.min(room)), style);
                    let mut col = name + 2;
                    if room.saturating_sub(col) >= 24 {
                        frame.put_str(x + 4 + col, y, p.method(), DIM);
                        col += 9;
                    }
                    if room > col {
                        frame.put_str(x + 4 + col, y, &clip(p.status(), room - col), DIM);
                    }
                }
            },
        );
    }

    pub(super) fn provider_id(&self) -> Option<String> {
        match &self.picker.selected()?.id {
            Choice::Model(id) => id.split_once('/').map(|(p, _)| p.to_owned()),
            Choice::Browse(id) | Choice::Connect(id) | Choice::Logout(id) => Some(id.clone()),
            _ => None,
        }
    }
}

impl TuiApp {
    pub(in crate::app) fn providers(&mut self, host: &impl TuiHost, preferred: Option<String>) {
        self.session.scheduler.immediate();
        let mut providers = match host.providers() {
            Ok(rows) if rows.is_empty() => {
                self.session.actions.push_back(super::Action::ShowLogin);
                return;
            }
            Ok(rows) => rows,
            Err(err) => {
                self.action_failed(err);
                return;
            }
        };
        let current = self
            .session
            .snapshot
            .settings
            .as_ref()
            .map(|s| s.model.provider.0.as_str());
        providers.sort_by(|a, b| (!a.configured(), &a.id).cmp(&(!b.configured(), &b.id)));
        let mut active = None;
        let mut selected = None;
        let mut rows = Vec::new();
        for p in providers {
            let label = format!("{} {} {}", p.id, p.method(), p.status());
            if current == Some(&p.id) {
                active = Some(Choice::Provider(p.clone()));
            }
            if preferred.as_ref() == Some(&p.id) {
                selected = Some(Choice::Provider(p.clone()));
            }
            rows.push(row(Choice::Provider(p), label));
        }
        rows.push(row(Choice::AddProvider, "+ Add custom provider"));
        rows.push(row(Choice::Agents, "/agent · Manage external ACP agents"));
        self.ui.status = None;
        self.push_menu(MenuScreen::Providers, rows, active);
        if selected.is_some()
            && let Some(menu) = &mut self.session.menu
        {
            menu.filter(selected);
        }
    }

    pub(in crate::app) fn provider_added(&mut self, host: &impl TuiHost, id: String) {
        self.providers(host, Some(id.clone()));
        // Saving a connection isn't permission to contact it or submit a held draft.
        // On first run, offer the next explicit action and keep Providers behind Esc.
        if self.current_model().is_none()
            && let Some(menu) = &self.session.menu
            && let Some(Choice::Provider(p)) = menu.picker.selected().map(|r| &r.id)
            && p.id == id
        {
            self.manage_provider(p.clone());
        }
    }

    pub(super) fn manage_provider(&mut self, p: ProviderInfo) {
        let oauth = matches!(p.access, ProviderAccess::Subscription { .. });
        let connect = match (oauth, p.saved) {
            (true, true) => "Sign in again",
            (true, false) => "Sign in with browser",
            (false, true) => "Replace saved API key",
            (false, false) => "Save API key",
        };
        let mut rows = Vec::new();
        if !matches!(p.access, ProviderAccess::Unrouted) {
            rows.push(row(
                Choice::Browse(p.id.clone()),
                if p.access == ProviderAccess::Agent {
                    "Browse models"
                } else if self.current_model().is_none() {
                    "Choose a model"
                } else {
                    "Browse and refresh models"
                },
            ));
            if p.access != ProviderAccess::Agent {
                rows.push(row(Choice::Connect(p.id.clone()), connect));
            }
            if !p.configured() {
                rows.swap(0, 1);
            }
        }
        if p.saved {
            rows.push(row(
                Choice::Logout(p.id.clone()),
                if oauth {
                    "Sign out"
                } else {
                    "Remove saved API key"
                },
            ));
        }
        let detail = match &p.access {
            ProviderAccess::Key {
                env: Some(env),
                present: true,
            } => format!("{env} overrides saved keys"),
            ProviderAccess::Key { env: Some(env), .. } if !env.is_empty() => {
                format!("{env} unset · {}", p.status())
            }
            ProviderAccess::Key { env: None, .. } => {
                format!("Key source varies by model · {}", p.status())
            }
            ProviderAccess::NoKey => "No key configured · Save one if required".into(),
            _ => p.status().to_owned(),
        };
        self.push_menu(MenuScreen::Manage(detail), rows, None);
    }
}
