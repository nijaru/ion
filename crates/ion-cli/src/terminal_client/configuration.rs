//! Terminal configuration choices; Host remains the admission and binding owner.
use std::collections::BTreeMap;

use anyhow::{Context, Result};
use ion_ai::{ModelRef, ProviderErrorKind, Reasoning};
use ion_app::{CredentialStatus, Host, SessionControl};
use ion_core::AgentError;

use super::picker::PickerItem;
use super::{EditorDraft, Frontend, Picker, PickerValue};
use crate::{tool_output::OutputDetail, transcript_render::ThinkingVisibility};

#[derive(Clone, Copy)]
pub(super) enum Setting {
    Output(OutputDetail),
    Thinking(ThinkingVisibility),
}

fn reasoning_levels(agent: &ion_core::Agent) -> Result<Vec<Reasoning>> {
    let mut levels = Vec::new();
    for reasoning in std::iter::once(Reasoning::ProviderDefault).chain(Reasoning::NAMED_LEVELS) {
        match agent.validate_reasoning(reasoning) {
            Ok(()) => levels.push(reasoning),
            Err(AgentError::Provider(error)) if error.kind == ProviderErrorKind::Unsupported => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(levels)
}

pub(super) fn next_reasoning(
    agent: &ion_core::Agent,
    current: Reasoning,
) -> Result<Option<Reasoning>> {
    let levels = reasoning_levels(agent)?;
    let next = levels
        .iter()
        .position(|level| *level == current)
        .and_then(|index| levels.get(index + 1))
        .or_else(|| levels.first());
    Ok(next.copied().filter(|level| *level != current))
}

pub(super) fn cycle_reasoning(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
) -> Result<()> {
    anyhow::ensure!(
        !runtime.is_busy(),
        "Change generation effort after the operation"
    );
    anyhow::ensure!(
        !ui.session_io.blocks_input(),
        "Wait for Session refresh before changing generation effort"
    );
    let current = ui
        .reasoning_preference
        .context("Generation effort is not loaded")?;
    if let Some(next) = next_reasoning(runtime.agent(), current)? {
        super::session_io::start_binding(
            runtime,
            ui,
            ion_app::BindingChange::SelectReasoning(next),
            None,
        )?;
    } else {
        ui.status = "This route has no other generation effort".into();
    }
    Ok(())
}

impl Picker {
    pub fn reasoning_for(
        agent: &ion_core::Agent,
        current: Reasoning,
        default: Option<Reasoning>,
    ) -> Result<Self> {
        let mut levels = reasoning_levels(agent)?;
        // Preserve valid explicit budgets. A stale preference must not prevent
        // opening the same picker that can replace it.
        match agent.validate_reasoning(current) {
            Ok(()) if !levels.contains(&current) => levels.push(current),
            Ok(()) => {}
            Err(AgentError::Provider(error)) if error.kind == ProviderErrorKind::Unsupported => {}
            Err(error) => return Err(error.into()),
        }
        anyhow::ensure!(
            !levels.is_empty(),
            "This route supports no selectable generation effort"
        );
        let selected = levels
            .iter()
            .position(|level| *level == current)
            .unwrap_or(0);
        let items = levels
            .into_iter()
            .map(|reasoning| PickerItem {
                label: format!(
                    "{reasoning}{}{}",
                    if reasoning == current {
                        " (current)"
                    } else {
                        ""
                    },
                    if Some(reasoning) == default {
                        " (saved default)"
                    } else {
                        ""
                    },
                ),
                detail: Some(if reasoning == Reasoning::ProviderDefault {
                    "Use this route's default generation policy".into()
                } else {
                    "Accepted by this route's adapter; provider mappings may differ".into()
                }),
                value: PickerValue::Reasoning(reasoning),
            })
            .collect();
        Ok(Self {
            title: "Generation effort",
            query: String::new(),
            selected,
            items,
        })
    }

    pub fn providers(services: &Host) -> Result<Self> {
        // A provider can have routes with different environment overrides. Report
        // observed sources, not a false provider-wide authentication verdict.
        let mut providers = BTreeMap::<String, (bool, bool)>::new();
        for choice in services.models().choices(services.credentials())? {
            let sources = providers.entry(choice.selected.provider).or_default();
            sources.0 |= matches!(choice.credential, CredentialStatus::Environment(_));
            sources.1 |= choice.credential == CredentialStatus::Saved;
        }
        let mut items: Vec<_> = providers.into_iter().map(|(provider, (environment, saved))| PickerItem {
            label: format!("{provider}  {}", match (environment, saved) {
                (true, true) => "environment / saved key in use",
                (true, false) => "environment key in use",
                (false, true) => "saved key in use",
                (false, false) => "no key observed",
            }),
            detail: Some("Save or replace a local API key. Environment keys take precedence; this does not authenticate an account.".into()),
            value: PickerValue::Login(provider),
        }).collect();
        items.push(PickerItem {
            label: "ChatGPT plan".into(),
            detail: Some(
                "Sign in with a ChatGPT account in your browser. OpenAI API keys are separate."
                    .into(),
            ),
            value: PickerValue::Plan(super::plan::PlanRequest::LoginAccounts),
        });
        Ok(Self {
            title: "Log in",
            query: String::new(),
            selected: 0,
            items,
        })
    }
}

impl Frontend {
    pub(super) fn open_settings(&mut self, completion: ion_core::CompletionDelivery) {
        let (query, selected) = self.pickers.active().map_or_else(
            || (String::new(), 0),
            |picker| (picker.query.clone(), picker.selected),
        );
        let next_completion = match completion {
            ion_core::CompletionDelivery::Inbox => ion_core::CompletionDelivery::Continue,
            ion_core::CompletionDelivery::Continue => ion_core::CompletionDelivery::Wake,
            ion_core::CompletionDelivery::Wake => ion_core::CompletionDelivery::Inbox,
        };
        self.pickers.open(Picker {
            title: "Settings",
            query,
            selected,
            items: vec![
                PickerItem {
                    label: format!("Tool output: {}", self.output_detail.label()),
                    detail: Some("Set how much tool output appears in chat".into()),
                    value: PickerValue::Setting(Setting::Output(self.next_tool_output())),
                },
                PickerItem {
                    label: format!("Thinking: {}", self.thinking_visibility.label()),
                    detail: Some("Presentation only, independent of generation effort. Recorded source remains available.".into()),
                    value: PickerValue::Setting(self.next_thinking()),
                },
                PickerItem {
                    label: format!("Managed-work completion: {completion}"),
                    detail: Some("Receiving Host policy: inbox waits for natural requests; continue extends active Turns; wake also starts idle Turns. Changes revoke prior grants.".into()),
                    value: PickerValue::CompletionDelivery(next_completion),
                },
                PickerItem {
                    label: format!("Theme: {}", self.themes.name()),
                    detail: Some("Preview a terminal theme; Enter saves the user preference".into()),
                    value: PickerValue::Themes,
                },
            ],
        });
    }

    pub(super) fn set_tui_mode(&mut self, mode: super::TuiMode) -> Result<Option<String>> {
        let warning = match &self.config_root {
            Some(root) => ion_app::user_settings::UserSettings::save_tui_mode(root, mode)?,
            None => None,
        };
        self.mode = mode;
        self.view.follow_end();
        Ok(warning)
    }

    fn next_tool_output(&self) -> OutputDetail {
        match self.output_detail {
            OutputDetail::Compact => OutputDetail::Expanded,
            OutputDetail::Expanded => OutputDetail::Compact,
        }
    }

    fn next_thinking(&self) -> Setting {
        Setting::Thinking(match self.thinking_visibility {
            ThinkingVisibility::Visible => ThinkingVisibility::Hidden,
            ThinkingVisibility::Hidden => ThinkingVisibility::Visible,
        })
    }

    pub(super) fn toggle_tool_output(&mut self) {
        self.set_tool_output(self.next_tool_output());
    }

    fn set_tool_output(&mut self, value: OutputDetail) {
        self.output_detail = value;
        self.status = format!("Tool output: {}", value.label());
        if self.mode == super::TuiMode::Inline && !self.dedicated_pane {
            self.status.push_str(" · native history unchanged");
        }
    }

    pub(super) fn toggle_thinking(&mut self) {
        if let Err(error) = self.apply_setting(self.next_thinking()) {
            self.status = format!("{error:#}");
        }
    }

    pub(super) fn apply_setting(&mut self, setting: Setting) -> Result<()> {
        let shared_inline = self.mode == super::TuiMode::Inline && !self.dedicated_pane;
        match setting {
            Setting::Output(value) => self.set_tool_output(value),
            Setting::Thinking(value) => {
                let warning = match &self.config_root {
                    Some(root) => {
                        ion_app::user_settings::UserSettings::save_thinking_visibility(root, value)?
                    }
                    None => None,
                };
                self.thinking_visibility = value;
                self.status = match warning {
                    Some(warning) => format!(
                        "Thinking: {} · {warning}; crash durability uncertain",
                        value.label()
                    ),
                    None => {
                        let mut status = format!("Thinking: {} · presentation only", value.label());
                        if shared_inline {
                            status.push_str("; native history unchanged");
                        }
                        status
                    }
                };
            }
        }
        Ok(())
    }

    pub(super) fn output_settings(
        &mut self,
        args: &str,
        completion: ion_core::CompletionDelivery,
    ) -> Result<()> {
        let setting = match args {
            "" => {
                self.open_settings(completion);
                return Ok(());
            }
            "theme" => {
                self.open_theme_picker()?;
                return Ok(());
            }
            "compact" => Setting::Output(OutputDetail::Compact),
            "expanded" => Setting::Output(OutputDetail::Expanded),
            "thinking show" => Setting::Thinking(ThinkingVisibility::Visible),
            "thinking hide" => Setting::Thinking(ThinkingVisibility::Hidden),
            _ => anyhow::bail!(
                "use /settings theme, /settings compact|expanded, /settings thinking show|hide or /settings completion inbox|continue|wake"
            ),
        };
        self.apply_setting(setting)
    }
}

pub(super) fn remove_saved_key(
    runtime: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
    services: std::sync::Arc<Host>,
    provider: String,
) -> Result<()> {
    anyhow::ensure!(
        !runtime.is_busy(),
        "This action is available after the operation"
    );
    let io = runtime.session().io()?;
    ui.session_io
        .start_file_write(runtime.session(), async move {
            io.run(move |_| {
                Ok(services
                    .credentials()
                    .remove(&provider)
                    .map(|()| super::session_io::ReadOutput::CredentialRemoved(provider)))
            })
            .await?
        })
}

pub(super) enum ModelRequest {
    Pattern(String),
    Identity(ModelRef),
    Default(ModelRef),
    Cycle(ion_app::ModelCycleDirection),
}

pub(super) fn select_model(
    runtime: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
    services: std::sync::Arc<Host>,
    request: ModelRequest,
) -> Result<()> {
    anyhow::ensure!(
        !runtime.is_busy(),
        "This action is available after the operation"
    );
    let current = runtime.agent().model().clone();
    let io = runtime.session().io()?;
    ui.session_io
        .start_binding_read(runtime.session(), async move {
            io.run(move |_| {
                Ok((|| -> Result<_> {
                    let save_default = matches!(request, ModelRequest::Default(_));
                    let selection = match request {
                        ModelRequest::Pattern(pattern) => Some(services.models().resolve_pattern(
                            &pattern,
                            None,
                            services.credentials(),
                        )?),
                        ModelRequest::Identity(identity) | ModelRequest::Default(identity) => {
                            Some(services.models().resolve_identity(&identity)?)
                        }
                        ModelRequest::Cycle(direction) => direction.candidate(
                            services.models().cycle_choices(services.credentials())?,
                            &current,
                        ),
                    };
                    let Some(selection) = selection else {
                        return Ok(super::session_io::ReadOutput::Notice(
                            "No other locally ready model".into(),
                        ));
                    };
                    let missing = selection.credential_missing(services.credentials())?;
                    Ok(super::session_io::ReadOutput::ModelAccess {
                        selection,
                        missing,
                        save_default,
                    })
                })())
            })
            .await?
        })
}

pub(super) fn model_access_ready(
    runtime: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
    services: std::sync::Arc<Host>,
    selection: ion_app::Selection,
    save_default: bool,
) -> Result<()> {
    let io = runtime.session().io()?;
    ui.session_io
        .start_binding_read(runtime.session(), async move {
            io.run(move |_| {
                Ok((|| -> Result<_> {
                    selection.require_access(services.credentials())?;
                    Ok(super::session_io::ReadOutput::SelectModel {
                        identity: selection.identity(),
                        default_store: save_default.then_some(services),
                    })
                })())
            })
            .await?
        })
}
