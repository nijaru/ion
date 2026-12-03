//! Translate editor actions into typed Host admission; commands remain terminal UI.
use anyhow::{Context, Result};
use ion_app::{Delivery, Host, SessionControl, UserInput};
use ion_terminal::{Screen, TerminalSession};

use super::{Builtin, EditorDraft, Frontend, PickerValue, navigation::apply_fork};

/// Physical editor/attachment leases run their own input pump; this target is
/// derived only while the conversation client owns the physical terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputTarget {
    Details,
    History,
    Picker,
    Question,
    Composer,
}

impl Frontend {
    pub(super) fn input_target(&self) -> InputTarget {
        if super::tasks::from_details(self) {
            InputTarget::Picker
        } else if self.details.is_some() {
            InputTarget::Details
        } else if self.history_view.is_some() {
            InputTarget::History
        } else if self.pickers.active().is_some() {
            InputTarget::Picker
        } else if self.question.is_some() {
            InputTarget::Question
        } else {
            InputTarget::Composer
        }
    }

    pub(super) fn invalidate_interaction_paint(&mut self) {
        self.editor.completion.invalidate_visibility();
        self.pickers.invalidate_visibility();
        if let Some(question) = &mut self.question {
            question.invalidate_visibility();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EditorIntent {
    Submit,
    Queue,
}

pub(super) fn editor_delivery(
    runtime: &SessionControl<EditorDraft>,
    intent: EditorIntent,
) -> Delivery {
    let state = runtime.state();
    if intent == EditorIntent::Submit
        && let Some(operation) = runtime.steering_operation()
    {
        Delivery::Steer(operation)
    } else if state.busy {
        Delivery::FollowUp
    } else {
        Delivery::Start
    }
}

/// Alt-Enter is ordinary submission while idle, including local command syntax.
/// The Host's explicit FollowUp contract remains unchanged for SDK/RPC callers.
pub(super) fn resolve_editor_action(
    runtime: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
    action: super::Action,
) -> super::Action {
    match action {
        super::Action::Queue(source)
            if editor_delivery(runtime, EditorIntent::Queue) == Delivery::Start =>
        {
            if let Some(error) = submission_error(&source.literal) {
                ui.restore_editor(source);
                ui.status = error.into();
                super::Action::None
            } else {
                ui.submit_literal(source)
            }
        }
        action => action,
    }
}

fn shell_command(literal: &str) -> Option<(&str, bool)> {
    let command = literal.trim().strip_prefix('!')?;
    match command.strip_prefix('!') {
        Some(private) => Some((private.trim(), true)),
        None => Some((command.trim(), false)),
    }
}

pub(super) fn submission_error(literal: &str) -> Option<&'static str> {
    let (command, private) = shell_command(literal)?;
    command.is_empty().then_some(if private {
        "Type a shell command after !!"
    } else {
        "Type a shell command after !"
    })
}

impl Frontend {
    pub(super) fn submit_literal(&mut self, source: EditorDraft) -> super::Action {
        let syntax = source.literal.trim();
        if Builtin::parse(syntax) == Some(Builtin::Quit) {
            super::Action::Quit
        } else if syntax.starts_with('/') {
            super::Action::Command(super::command::CommandInput::Editor(source))
        } else if let Some((command, exclude_from_context)) = shell_command(syntax) {
            super::Action::Shell {
                command: command.to_owned(),
                exclude_from_context,
                source,
            }
        } else {
            super::Action::Submit(source)
        }
    }
}

pub(super) fn recover_queued_input(runtime: &mut SessionControl<EditorDraft>, ui: &mut Frontend) {
    let state = runtime.state();
    if state.pending_steering + state.pending_follow_ups == 0 {
        ui.recover_draft();
    } else {
        runtime.clear_queue();
        ui.status = "Queue withdrawal requested; committed input cannot be withdrawn".into();
    }
}

pub(super) fn submit_editor(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    delivery: Delivery,
    source: EditorDraft,
) {
    if ui.recovery.blocks(runtime.session().id()) {
        ui.restore_editor(source);
        ui.status =
            "Input acceptance unknown; inspect /recovery before sending another prompt".into();
        return;
    }
    if ui.session_io.blocks_input() {
        ui.restore_editor(source);
        ui.status = "Prompt retained; not sent".into();
        return;
    }
    if delivery == Delivery::FollowUp {
        if shell_command(&source.literal).is_some() {
            ui.restore_editor(source);
            ui.status = "Shell commands cannot be queued; use Enter when idle".into();
            return;
        }
        if Builtin::parse(source.literal.split_whitespace().next().unwrap_or("")).is_some()
            || source.literal.trim_start().starts_with("/command:")
        {
            ui.restore_editor(source);
            ui.status =
                "Terminal commands cannot be queued; submit a prompt or resource command".into();
            return;
        }
    }
    let attachments = ui.editor.take_attachments();
    let input = UserInput::Prompt {
        text: source.literal.clone(),
        attachments,
    };
    match runtime.submit(delivery, input, source) {
        Ok(_) => {
            ui.view.follow_end();
            ui.status.clear();
        }
        Err(rejected) => {
            let rejected = *rejected;
            let UserInput::Prompt { attachments, .. } = rejected.input else {
                unreachable!("terminal submits only raw prompts")
            };
            ui.restore_editor(rejected.metadata);
            ui.editor.attachments = attachments;
            ui.status = format!("Input was not queued: {:#}", rejected.reason);
        }
    }
}

pub(super) fn submit_initial_prompts(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    prompts: Vec<String>,
) {
    if prompts.is_empty() {
        return;
    }
    if ui.session_io.blocks_input() || ui.recovery.blocks(runtime.session().id()) {
        let mut attachments = ui.editor.take_attachments();
        let mut drafts = prompts.into_iter().map(|literal| super::RecoveredDraft {
            source: EditorDraft::at_end(literal),
            attachments: std::mem::take(&mut attachments),
        });
        if let Some(first) = drafts.next() {
            ui.show_draft(first);
        }
        ui.editor.recovered.extend(drafts);
        ui.status = "Session display is stale; launch prompts retained, not submitted".into();
        return;
    }
    let mut attachments = ui.editor.take_attachments();
    let inputs = prompts
        .into_iter()
        .map(|literal| {
            let source = EditorDraft::at_end(literal);
            let input = UserInput::Prompt {
                text: source.literal.clone(),
                attachments: std::mem::take(&mut attachments),
            };
            (input, source)
        })
        .collect();
    match runtime.submit_batch(inputs) {
        Ok(_) => {
            ui.view.follow_end();
            ui.status.clear();
        }
        Err(rejected) => {
            let ion_app::RejectedBatch { inputs, reason } = *rejected;
            let mut drafts = inputs.into_iter().map(|(input, source)| {
                let UserInput::Prompt { attachments, .. } = input else {
                    unreachable!("terminal launch submits raw prompts")
                };
                super::RecoveredDraft {
                    source,
                    attachments,
                }
            });
            if let Some(first) = drafts.next() {
                ui.show_draft(first);
            }
            ui.editor.recovered.extend(drafts);
            ui.status = format!("Input was not queued: {reason:#}");
        }
    }
}

pub(super) async fn apply_picker(
    runtime: &mut SessionControl<EditorDraft>,
    services: &std::sync::Arc<Host>,
    ui: &mut Frontend,
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    program: &mut super::ProgramStatusState,
    value: PickerValue,
) -> Result<()> {
    let theme_result = match &value {
        PickerValue::Themes => Some(ui.open_theme_picker()),
        PickerValue::Theme(name) => Some(ui.choose_theme(name)),
        PickerValue::ThemeAction(action) => Some(ui.theme_action(*action)),
        _ => None,
    };
    if let Some(result) = theme_result {
        if let Err(error) = result {
            if ui.pickers.active().is_none() {
                ui.cancel_theme_picker();
            }
            ui.status = format!("{error:#}");
        }
        return Ok(());
    }
    if let PickerValue::CompletionDelivery(policy) = value {
        match runtime.set_completion_delivery(policy) {
            Ok(()) => {
                ui.status = format!(
                    "Managed-work completion: {policy} · prior grants revoked; reports remain inspectable"
                );
                ui.open_settings(runtime.completion_delivery());
            }
            Err(error) => ui.status = format!("{error:#}"),
        }
        return Ok(());
    }
    if let PickerValue::Setting(setting) = value {
        if let Err(error) = ui.apply_setting(setting) {
            ui.status = format!("{error:#}");
        }
        ui.open_settings(runtime.completion_delivery());
        return Ok(());
    }
    if let PickerValue::Task(choice) = value {
        let result = runtime
            .background()
            .context("application has no background owner")
            .and_then(|owner| super::tasks::apply(ui, &owner, choice));
        if let Err(error) = result {
            ui.status = format!("{error:#}");
        }
        super::tasks::restore_if_closed(ui);
        return Ok(());
    }
    if let PickerValue::KeepContext = value {
        ui.status = "Context unchanged; workspace files unchanged".into();
        return Ok(());
    }
    if ui.clipboard_pending() {
        ui.status = format!(
            "Wait for clipboard paste or cancel it with {}",
            ui.keys.hint(crate::keybindings::KeyAction::Interrupt)
        );
        return Ok(());
    }
    if let PickerValue::Mcp(choice) = value {
        if let Err(error) = super::mcp::apply(runtime, ui, choice) {
            ui.status = format!("{error:#}");
        }
        return Ok(());
    }
    let result = match value {
        PickerValue::RemoveAttachment { index, baseline } => {
            ui.remove_attachment(index, baseline);
            return Ok(());
        }
        PickerValue::LiveTool(identity) => {
            ui.open_live_details(super::evidence::Select::Identity(identity));
            return Ok(());
        }
        PickerValue::CommittedTool(identity) => {
            if let Err(error) = super::evidence::open_committed(
                runtime.session(),
                ui,
                super::evidence::Select::Identity(identity),
            ) {
                ui.status = format!("{error:#}");
            }
            return Ok(());
        }
        PickerValue::Context { target, .. } => {
            if let Err(error) = super::navigation::apply_context(runtime, ui, target) {
                ui.status = format!("{error:#}");
            }
            return Ok(());
        }
        PickerValue::Fork { target, .. } => {
            return match apply_fork(runtime, ui, target) {
                Ok(()) => Ok(()),
                Err(error) => {
                    ui.status = format!("{error:#}");
                    Ok(())
                }
            };
        }
        PickerValue::Session { path, id, .. } => super::session_io::start_binding(
            runtime,
            ui,
            ion_app::BindingChange::SwitchSession {
                path,
                expected_id: Some(id),
            },
            None,
        ),
        PickerValue::AddProvider | PickerValue::ProviderModels(_) => {
            anyhow::bail!("startup model setup choice reached a live Session")
        }
        PickerValue::Model { route: model, .. } => super::configuration::select_model(
            runtime,
            ui,
            services.clone(),
            super::configuration::ModelRequest::Identity(model),
        ),
        PickerValue::DefaultModel(model) => super::configuration::select_model(
            runtime,
            ui,
            services.clone(),
            super::configuration::ModelRequest::Default(model),
        ),
        PickerValue::SaveModelScope(submitted) => {
            if let Err(error) = super::model_scope::save(runtime, ui, services.clone(), submitted) {
                ui.pickers
                    .set_scope_notice(format!("Model scope save not started: {error:#}"));
            }
            return Ok(());
        }
        PickerValue::Reasoning(reasoning) | PickerValue::DefaultReasoning(reasoning) => {
            let save = matches!(value, PickerValue::DefaultReasoning(_));
            if let Err(error) = super::session_io::start_preference_binding(
                runtime,
                ui,
                ion_app::BindingChange::SelectReasoning(reasoning),
                save.then(|| services.clone()),
            ) {
                ui.status = format!("{error:#}");
            }
            return Ok(());
        }
        PickerValue::LogoutKey(provider) => {
            super::configuration::remove_saved_key(runtime, ui, services.clone(), provider)
        }
        PickerValue::Plan(request) => {
            if runtime.is_busy() || ui.session_io.command_slot_occupied() {
                ui.status = "This action is available after the operation".into();
            } else {
                ui.status.clear();
                ui.pickers.account(services.clone(), request);
            }
            return Ok(());
        }
        PickerValue::PlanModel(models, slug, save_default) => models
            .bind(&slug)
            .map_err(anyhow::Error::from)
            .and_then(|model| {
                super::session_io::start_preference_binding(
                    runtime,
                    ui,
                    ion_app::BindingChange::SelectPlanModel(model),
                    save_default.then(|| services.clone()),
                )
            }),
        PickerValue::Login(provider) => {
            if runtime.is_busy() {
                ui.status = "This action is available after the operation".into();
                return Ok(());
            }
            ui.status = match super::login_in_terminal(
                terminal,
                screen,
                services.credentials(),
                &provider,
                program,
                ui,
            )
            .await?
            {
                Ok(()) => format!("Saved {provider} API key; environment keys take precedence"),
                Err(error) => format!("{error:#}"),
            };
            return Ok(());
        }
        PickerValue::Setting(_)
        | PickerValue::ScopeRow
        | PickerValue::KeepContext
        | PickerValue::Task(_)
        | PickerValue::Mcp(_)
        | PickerValue::CompletionDelivery(_)
        | PickerValue::Themes
        | PickerValue::Theme(_)
        | PickerValue::ThemeAction(_) => {
            unreachable!("handled above")
        }
    };
    match result {
        Ok(()) => {}
        Err(error) => ui.status = format!("{error:#}"),
    }
    Ok(())
}
