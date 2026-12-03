use ion_ai::ModelRef;
use ion_app::ModelChoices;
use unicode_width::UnicodeWidthStr;

use super::{ModelScope, Picker, PickerItem, PickerValue, Pickers};
use crate::display_text::{fit_line, fit_line_with_status};

impl Pickers {
    pub(in crate::terminal_client) fn offer_plan_models(&mut self, current: ModelRef) {
        self.append_item(PickerItem {
            label: "ChatGPT plan".into(),
            detail: Some("Choose an account, then a model billed through its ChatGPT plan".into()),
            value: PickerValue::Plan(super::super::plan::PlanRequest::ModelAccounts(current)),
        });
    }

    #[cfg(test)]
    pub fn open_models(
        &mut self,
        services: &ion_app::Host,
        current: Option<&ModelRef>,
        title: &'static str,
    ) -> anyhow::Result<()> {
        let choices = services
            .models()
            .selection_choices(services.credentials())?;
        self.apply_models(choices, current, title);
        Ok(())
    }

    pub(in crate::terminal_client) fn apply_models(
        &mut self,
        choices: ModelChoices,
        current: Option<&ModelRef>,
        title: &'static str,
    ) {
        let items: Vec<_> = choices
            .all
            .into_iter()
            .map(|choice| {
                let identity = choice.selected.identity();
                let current = if current == Some(&identity) {
                    " (current)"
                } else {
                    ""
                };
                let default = if choices.default.as_ref() == Some(&identity) {
                    " (default)"
                } else {
                    ""
                };
                PickerItem {
                    label: format!("{}/{}{current}{default}", identity.provider, identity.model),
                    detail: Some(crate::model_auth::choice_label(&choice)),
                    value: PickerValue::Model {
                        route: identity,
                        ready: choice.is_ready(),
                    },
                }
            })
            .collect();
        let selected = items.iter().position(
            |item| matches!(&item.value, PickerValue::Model { route, .. } if Some(route) == current),
        );
        let mut picker = Picker {
            title,
            query: String::new(),
            selected: 0,
            items,
        };
        let matching = picker.matches(false, choices.preferred.as_deref());
        picker.selected = selected
            .and_then(|selected| matching.iter().position(|index| *index == selected))
            .unwrap_or(0);
        self.open(picker);
        self.models = choices.preferred.map(|identities| ModelScope {
            identities,
            scoped: true,
        });
    }
}

/// Preserve the source label when a model ID or display name is long. If
/// both cannot fit, reserve the selected row for the model and show its
/// full source on the detail line above the list.
pub(super) fn fit_item(item: &PickerItem, width: usize) -> (String, bool) {
    if let Some(badge) = item.detail.as_deref()
        && let Some(model_width) = width_for_model(badge, width)
    {
        let (label, omitted) = fit_line_with_status(&item.label, model_width);
        let badge = fit_line(badge, width - model_width - 3);
        return (format!("{label} · {badge}"), omitted);
    }
    fit_line_with_status(&item.label, width)
}

pub(super) fn selected_detail(item: &PickerItem, width: usize) -> Option<&str> {
    item.detail.as_deref().filter(|badge| {
        width_for_model(badge, width)
            .is_none_or(|room| UnicodeWidthStr::width(item.label.as_str()) > room)
    })
}

fn width_for_model(badge: &str, width: usize) -> Option<usize> {
    width
        .checked_sub(UnicodeWidthStr::width(badge) + 3)
        .filter(|room| *room >= 8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation_style::Theme;
    use ion_app::{CredentialStatus, ModelChoice, ModelStore};

    #[test]
    fn model_picker_bounds_visible_rows_and_mutes_unavailable_routes() {
        let route = ModelRef {
            provider: "openai".into(),
            model: "gpt-6.2-sol".into(),
        };
        let template = ModelStore::new(std::path::PathBuf::new())
            .resolve_identity(&route)
            .unwrap();
        let all = (0..24)
            .map(|i| {
                let mut selected = template.clone();
                selected.model = format!("model-{i:02}");
                ModelChoice {
                    selected,
                    label: "Fixture model",
                    credential: if i == 2 {
                        CredentialStatus::Environment("OPENAI_API_KEY".into())
                    } else {
                        CredentialStatus::Missing
                    },
                }
            })
            .collect();
        let mut picker = Pickers::default();
        let theme = Theme::fixed(true);
        picker.apply_models(
            ModelChoices {
                all,
                preferred: None,
                default: None,
            },
            None,
            "Choose model",
        );
        let rows = picker.painted_rows(90, 30, &theme);
        let matches = |text: &str| {
            rows.iter()
                .find(|row| row.to_string().contains(text))
                .unwrap()
        };
        assert_eq!(
            rows.iter()
                .filter(|row| row.to_string().contains("openai/model-"))
                .count(),
            10
        );
        assert_eq!(
            matches("model-00").style,
            theme.style(crate::presentation_style::Role::Selected)
        );
        assert_eq!(
            matches("model-01").style,
            theme.style(crate::presentation_style::Role::Secondary)
        );
        assert_eq!(
            matches("model-02").style,
            theme.style(crate::presentation_style::Role::Text)
        );
        // First paint may happen without any answer to terminal color queries.
        let fallback = picker.painted_rows(90, 30, &Theme::default());
        let unavailable = fallback
            .iter()
            .find(|row| row.to_string().contains("model-01"))
            .unwrap();
        assert!(
            unavailable
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
    }

    #[test]
    fn auth_survives_a_narrow_picker_without_displacing_the_selection() {
        let identity = ModelRef {
            provider: "openai".into(),
            model: "gpt-6.2-sol".into(),
        };
        let selected = ModelStore::new(std::path::PathBuf::new())
            .resolve_identity(&identity)
            .unwrap();
        let mut picker = Pickers::default();
        picker.apply_models(
            ModelChoices {
                all: vec![ModelChoice {
                    selected,
                    label: "GPT-6.2 Sol",
                    credential: CredentialStatus::Environment("OPENAI_API_KEY".into()),
                }],
                preferred: None,
                default: None,
            },
            Some(&identity),
            "Choose model",
        );
        for width in [96, 40, 28] {
            let rows = picker.painted_rows(width, 4, &Theme::default());
            assert!(
                rows.iter()
                    .any(|row| row.to_string().contains("env: OPENAI_API_KEY"))
            );
            assert!(
                rows.iter()
                    .any(|row| row.to_string().starts_with("› openai/"))
            );
            assert!(rows.iter().all(|row| row.width() <= width));
        }
        picker.insert("GPT-6.2 Sol");
        assert!(
            picker
                .painted_rows(96, 4, &Theme::default())
                .iter()
                .any(|row| {
                    row.to_string()
                        .contains("openai/gpt-6.2-sol (current) · env: OPENAI_API_KEY")
                })
        );
    }
}
