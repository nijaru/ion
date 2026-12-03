//! Startup selection before Session, tool or MCP admission.
use crate::keybindings::{KeyAction, KeyBindings};
use anyhow::{Context, Result};
use ion_app::{CodingModel, Host, SavedSelection, Selection, SessionCatalog};
use ion_terminal::{InputEvent, Screen, TerminalSession};
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;

use super::{
    Frontend, PickerValue, ProgramStatusState, draw, invalidate_resized_input, login_in_terminal,
    new_inline_screen,
    picker::{Picker, PickerItem},
    plan::PlanRequest,
    release_surface, suspend_terminal,
};

pub enum SetupSelection {
    Resolved(Selection),
    ReadyPlan(ion_app::ChatGptModel),
    Choose {
        save_default: bool,
        notice: Option<String>,
    },
}

/// Returns None on cancellation. Ready launches never acquire a terminal here.
pub async fn setup_model(
    host: &std::sync::Arc<Host>,
    selection: SetupSelection,
    allow_plan: bool,
    keys: &KeyBindings,
    themes: &crate::themes::Themes,
    termination: &CancellationToken,
) -> Result<Option<CodingModel>> {
    anyhow::ensure!(
        !termination.is_cancelled(),
        "application startup interrupted"
    );
    let (selected, choose_default, notice) = match selection {
        SetupSelection::Resolved(selection) => {
            let (selection, missing) = credential_missing(host, selection).await?;
            if !missing {
                return Ok(Some(selection.into()));
            }
            (Some(selection), false, None)
        }
        SetupSelection::ReadyPlan(plan) => return Ok(Some(CodingModel::ChatGpt(plan))),
        SetupSelection::Choose {
            save_default,
            notice,
        } => (None, save_default, notice),
    };
    anyhow::ensure!(
        !termination.is_cancelled(),
        "application startup interrupted"
    );
    let mut terminal = TerminalSession::enter_with_job_control().await?;
    let mut ui = Frontend {
        keys: keys.clone(),
        themes: themes.clone(),
        status: notice.unwrap_or_default(),
        welcome: super::Welcome::ModelSetup,
        termination: termination.clone(),
        ..Frontend::default()
    };
    let outcome = async {
        let mut screen = new_inline_screen(&mut terminal, termination).await?;
        let outcome = run(
            host,
            selected,
            choose_default,
            allow_plan,
            &mut ui,
            &mut terminal,
            &mut screen,
        )
        .await;
        finish(outcome, release_surface(&mut terminal, &mut screen).await)
    }
    .await;
    let outcome = finish(
        outcome,
        ui.pickers
            .shutdown()
            .await
            .context("join startup model discovery"),
    );
    // Secret entry owns its primary prompt/newline and quarantines its suffix.
    finish(
        outcome,
        terminal.restore().context("restore startup terminal"),
    )
}

/// Browse without allocating a Session, choosing a model or admitting tools.
/// Cancellation returns None; discovery is joined even after terminal failure.
pub async fn choose_session(
    catalog: SessionCatalog,
    keys: &KeyBindings,
    themes: &crate::themes::Themes,
    termination: &CancellationToken,
) -> Result<Option<(PathBuf, uuid::Uuid)>> {
    anyhow::ensure!(
        !termination.is_cancelled(),
        "application startup interrupted"
    );
    let mut terminal = TerminalSession::enter_with_job_control().await?;
    let mut ui = Frontend {
        keys: keys.clone(),
        themes: themes.clone(),
        status: "Choose a Session · type to filter".into(),
        termination: termination.clone(),
        ..Frontend::default()
    };
    ui.pickers
        .open_sessions(catalog, super::picker::SessionBrowser::Launch);
    let outcome = async {
        let mut screen = new_inline_screen(&mut terminal, termination).await?;
        let outcome = async {
        let mut program = ProgramStatusState::default();
        loop {
            anyhow::ensure!(!termination.is_cancelled(), "application startup interrupted");
            program.publish(&mut terminal, false)?;
            let painted = draw(&mut terminal, &mut screen, &mut ui, None, None, &[]).await?;
            let event = tokio::select! {
                biased;
                _ = termination.cancelled() => anyhow::bail!("application startup interrupted"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)), if !painted => continue,
                notice = ui.pickers.complete(), if ui.pickers.has_job() => {
                    // Current-scope notices already render in the picker. A
                    // cancelled worker's failure must still be visible while
                    // its replacement is loading, without duplicating notices.
                    if ui.pickers.loading() && let Some(notice) = notice {
                        ui.status = notice;
                    }
                    continue;
                },
                event = terminal.next_input_with_job_control() => event,
            };
            terminal
                .check_active()
                .context("Session picker terminal failed")?;
            invalidate_resized_input(&terminal, &mut screen, &mut ui)?;
            match event.context("Session picker input ended")?? {
                InputEvent::SuspendRequested => {
                    suspend_terminal(&mut terminal, &mut screen, &mut ui, &mut program).await?;
                }
                InputEvent::Key(key) if keys.matches(KeyAction::Suspend, key) => {
                    suspend_terminal(&mut terminal, &mut screen, &mut ui, &mut program).await?;
                }
                InputEvent::Key(key) => {
                    if let Some(PickerValue::Session { path, id, .. }) = ui.pickers.key(key, keys) {
                        return Ok(Some((path, id)));
                    }
                    if ui.pickers.active().is_none() {
                        return Ok(None);
                    }
                }
                InputEvent::Paste(text) => {
                    ui.pickers.insert(&text);
                }
                InputEvent::Rejected(error) => ui.status = error.to_string(),
                InputEvent::Resize(size) => {
                    ui.pickers.invalidate_visibility();
                    screen.note_resize((size.columns, size.rows));
                }
                InputEvent::Mouse(_) | InputEvent::ColorsChanged => {}
            }
        }
        }.await;
        finish(outcome, release_surface(&mut terminal, &mut screen).await)
    }
    .await;
    let outcome = finish(
        outcome,
        ui.pickers
            .shutdown()
            .await
            .context("join Session discovery"),
    );
    finish(
        outcome,
        terminal.restore().context("restore startup terminal"),
    )
}

fn finish<T>(outcome: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (outcome, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("Startup cleanup also failed: {cleanup:#}")))
        }
    }
}

async fn credential_missing(
    host: &std::sync::Arc<Host>,
    selection: Selection,
) -> Result<(Selection, bool)> {
    let host = host.clone();
    tokio::task::spawn_blocking(move || {
        let missing = selection.credential_missing(host.credentials())?;
        Ok((selection, missing))
    })
    .await
    .context("join startup credential inspection")?
}

#[derive(Default)]
enum SetupPage {
    #[default]
    Start,
    Providers,
    Provider(String),
}

fn show_choices(
    ui: &mut Frontend,
    mut choices: ion_app::ModelChoices,
    page: &SetupPage,
    save_default: bool,
    allow_plan: bool,
) {
    let title = if save_default {
        "Choose default model"
    } else {
        "Choose Session model"
    };
    let has_missing = choices.all.iter().any(|choice| !choice.is_ready());
    if let SetupPage::Provider(provider) = page {
        choices
            .all
            .retain(|choice| &choice.selected.provider == provider);
        // Choosing a provider is explicit, independent of any rotation.
        choices.preferred = None;
        ui.pickers.apply_models(choices, None, title);
    } else if matches!(page, SetupPage::Start)
        && choices.all.iter().any(ion_app::ModelChoice::is_ready)
    {
        choices.all.retain(ion_app::ModelChoice::is_ready);
        ui.pickers.apply_models(choices, None, title);
        if has_missing {
            ui.pickers.append_item(PickerItem {
                label: "Connect a provider".into(),
                detail: Some("Choose an API provider to set up".into()),
                value: PickerValue::AddProvider,
            });
        }
    } else {
        let mut providers = choices
            .all
            .into_iter()
            .filter(|choice| !choice.is_ready())
            .map(|choice| choice.selected.provider)
            .collect::<Vec<_>>();
        providers.sort_unstable();
        providers.dedup();
        ui.pickers.open(Picker {
            title: "Connect a model provider",
            query: String::new(),
            selected: 0,
            items: providers
                .into_iter()
                .map(|provider| PickerItem {
                    label: provider.clone(),
                    detail: Some("Choose a model, then enter an API key".into()),
                    value: PickerValue::ProviderModels(provider),
                })
                .collect(),
        });
    }
    if allow_plan && !matches!(page, SetupPage::Provider(_)) {
        ui.pickers.append_item(PickerItem {
            label: "ChatGPT plan".into(),
            detail: Some("Sign in or choose a ChatGPT plan model for this Session".into()),
            value: PickerValue::Plan(PlanRequest::SetupAccounts),
        });
    }
}

async fn run(
    host: &std::sync::Arc<Host>,
    mut selected: Option<Selection>,
    choose_default: bool,
    allow_plan: bool,
    ui: &mut Frontend,
    terminal: &mut TerminalSession,
    screen: &mut Screen,
) -> Result<Option<CodingModel>> {
    let mut program = ProgramStatusState::default();
    let mut inside_plan = false;
    let mut page = SetupPage::default();
    loop {
        anyhow::ensure!(
            !ui.termination.is_cancelled(),
            "application startup interrupted"
        );
        if let Some(selection) = selected.take() {
            let (selection, missing) = credential_missing(host, selection).await?;
            let login = if missing {
                login_in_terminal(
                    terminal,
                    screen,
                    host.credentials(),
                    &selection.provider,
                    &mut program,
                    ui,
                )
                .await?
            } else {
                Ok(())
            };
            match login {
                Ok(()) => {
                    anyhow::ensure!(
                        !ui.termination.is_cancelled(),
                        "application startup interrupted"
                    );
                    let host = host.clone();
                    let selection = tokio::task::spawn_blocking(move || -> Result<_> {
                        selection.require_access(host.credentials())?;
                        let selection = if choose_default {
                            let selection = host.models().save_default(&SavedSelection {
                                provider: selection.provider,
                                model: selection.model,
                                endpoint: None,
                                wire: None,
                                api_key_env: None,
                                gateway: Default::default(),
                                context_window_tokens: None,
                                max_output_tokens: None,
                                image_input: false,
                            })?;
                            selection.require_access(host.credentials())?;
                            selection
                        } else {
                            selection
                        };
                        Ok(selection)
                    })
                    .await
                    .context("join startup model access")??;
                    return Ok(Some(selection.into()));
                }
                Err(error) => {
                    ui.status = format!("{error:#} · choose a provider or model to retry");
                    page = SetupPage::Start;
                }
            }
        }
        if ui.pickers.active().is_none() {
            inside_plan = false;
            let host = host.clone();
            let choices = tokio::task::spawn_blocking(move || {
                host.models().selection_choices(host.credentials())
            })
            .await
            .context("join startup model discovery")??;
            show_choices(ui, choices, &page, choose_default, allow_plan);
        }
        program.blocked_auth = ui.pickers.account_busy();
        program.publish(terminal, false)?;
        let painted = draw(terminal, screen, ui, None, None, &[]).await?;
        let event = tokio::select! {
            biased;
            _ = ui.termination.cancelled() => anyhow::bail!("application startup interrupted"),
            notice = ui.pickers.complete(), if ui.pickers.has_job() => {
                if let Some(notice) = notice { ui.status = notice; }
                continue;
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)), if !painted => continue,
            event = terminal.next_input_with_job_control() => event.context("model setup input ended")??,
        };
        terminal
            .check_active()
            .context("model setup terminal failed")?;
        invalidate_resized_input(terminal, screen, ui)?;
        if ui.account_input(&event) {
            continue;
        }
        match event {
            InputEvent::SuspendRequested => {
                suspend_terminal(terminal, screen, ui, &mut program).await?;
            }
            InputEvent::Key(key) if ui.keys.matches(KeyAction::Suspend, key) => {
                suspend_terminal(terminal, screen, ui, &mut program).await?;
            }
            InputEvent::Key(key) => match ui.pickers.key(key, &ui.keys) {
                Some(PickerValue::AddProvider) => {
                    page = SetupPage::Providers;
                    ui.status.clear();
                }
                Some(PickerValue::ProviderModels(provider)) => {
                    page = SetupPage::Provider(provider);
                    ui.status.clear();
                }
                Some(PickerValue::Model { route: model, .. }) => {
                    let host = host.clone();
                    selected = Some(
                        tokio::task::spawn_blocking(move || host.models().resolve_identity(&model))
                            .await
                            .context("join startup model resolution")??,
                    );
                }
                Some(PickerValue::Plan(request)) => {
                    inside_plan = true;
                    ui.status.clear();
                    ui.pickers.account(host.clone(), request);
                }
                Some(PickerValue::PlanModel(models, slug, _)) => {
                    return Ok(Some(CodingModel::ChatGpt(models.bind(&slug)?)));
                }
                _ if ui.pickers.active().is_none() && !inside_plan => match page {
                    SetupPage::Start => return Ok(None),
                    _ => page = SetupPage::Start,
                },
                _ => {}
            },
            InputEvent::Paste(text) => {
                ui.pickers.insert(&text);
            }
            InputEvent::Rejected(error) => ui.status = error.to_string(),
            InputEvent::Resize(size) => screen.note_resize((size.columns, size.rows)),
            InputEvent::Mouse(_) | InputEvent::ColorsChanged => {}
        }
    }
}
