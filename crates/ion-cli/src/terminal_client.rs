//! Native coding application over shared Host control and the reusable agent runtime.
#[cfg(test)]
use ion_ai::{Content, Message};
#[cfg(test)]
use ion_terminal::KeyCode;
#[cfg(test)]
use std::fs;
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
};

use crate::display_text::{fit_line, push_wrapped};
use crate::keybindings::{self, COMPLETION, COMPOSER, HISTORY, KeyAction, KeyBindings};
use crate::terminal_commands::Builtin;
use crate::transcript_detail::DetailView;
use anyhow::{Context, Result};
use ion_ai::ModelRef;
use ion_app::attachments::AttachmentSource;

use ion_app::{CredentialStore, QuestionResponder, Resources};
use ion_core::TranscriptItem;
#[cfg(test)]
use ion_core::{Session, SessionEntry, TurnEndReason};
use ion_terminal::{
    Frame, InputEvent, KeyEvent, Modifiers, MouseEvent, MouseKind, ProgramStatus, Screen,
    TerminalSession,
};
use ratatui::text::Line;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;
mod activity;
mod attach;
mod block_presenter;
mod clipboard_input;
mod command;
mod configuration;
mod conversation;
mod dock;
mod draft;
mod editing;
mod editor;
mod editor_control;
mod editor_recovery;
mod evidence;
#[cfg(test)]
use evidence::modal_rows;
mod file_discovery;
mod gestures;
mod history_view;
mod interaction;
mod mcp;
mod model_scope;
mod navigation;
mod orientation;
mod output;
pub(crate) mod paint;
mod picker;
mod plan;
mod provider_usage;
mod question;
mod recovery;
mod resource_commands;
mod retained_output;
mod session_io;
mod session_search;
mod setup;
mod tasks;
mod text_selection;
mod theme_io;
mod theme_selection;
use clipboard_input::*;
use command::{CommandInput, dispatch_command};
use editor::{Editor, EditorDraft, RecoveredDraft};
use history_view::HistoryViewport;
use interaction::{apply_picker, submit_editor, submit_initial_prompts};
use picker::{Picker, PickerItem, PickerValue, Pickers};
use question::{QuestionAction, QuestionModal};
pub use setup::{SetupSelection, choose_session, setup_model};

pub(crate) const MAX_DRAFT: usize = ion_core::MAX_RECALL_PROMPT_BYTES;
const PREVIEW_PAINT_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Default)]
pub(super) struct ProgramStatusState {
    // Preparation and modal activity overlay this result; neither consumes it.
    settled: Option<ProgramStatus>,
    blocked_auth: bool,
    blocked_question: bool,
    blocked_refresh: bool,
    published: Option<ProgramStatus>,
}

impl ProgramStatusState {
    fn settle(&mut self, status: ProgramStatus) {
        self.settled = Some(status);
    }

    fn observe<M>(&mut self, update: &ion_app::ControlUpdate<M>) {
        if let ion_app::ControlUpdate::Settled(settlement) = update {
            self.settle(settlement_program_status(&settlement.outcome));
        }
    }

    fn status(&self, busy: bool) -> ProgramStatus {
        if self.blocked_auth {
            ProgramStatus::BlockedAuth
        } else if self.blocked_question {
            ProgramStatus::BlockedQuestion
        } else if self.blocked_refresh {
            ProgramStatus::Error
        } else if busy {
            ProgramStatus::Working
        } else {
            self.settled.unwrap_or(ProgramStatus::Idle)
        }
    }

    fn publish(&mut self, terminal: &mut TerminalSession, busy: bool) -> Result<()> {
        let status = self.status(busy);
        if self.published == Some(status) {
            return Ok(());
        }
        terminal
            .publish_status(status)
            .context("publish terminal program status")?;
        self.published = Some(status);
        Ok(())
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TuiMode {
    #[default]
    #[value(alias = "regular")]
    #[serde(alias = "regular")]
    Inline,
    Fullscreen,
}

impl TuiMode {
    const fn label(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Fullscreen => "fullscreen",
        }
    }
}

use activity::ActiveOperation;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Welcome {
    #[default]
    None,
    ModelSetup,
    Chat,
}

#[derive(Default)]
struct Frontend {
    keys: KeyBindings,
    themes: crate::themes::Themes,
    footer: orientation::Footer,
    spinner_frame: usize,
    spinner_visible: bool,
    retry_progress: Option<activity::RetryProgress>,
    command_preview: ion_core::ToolOutputPreview,
    theme_io: theme_io::ThemeIo,
    theme_preview_name: Option<String>,
    theme_picker: Option<theme_selection::ThemePicker>,
    mode: TuiMode,
    dedicated_pane: bool,
    welcome: Welcome,
    output_detail: crate::tool_output::OutputDetail,
    inline_disclosure: Option<(
        crate::tool_output::OutputDetail,
        crate::transcript_render::ThinkingVisibility,
    )>,
    thinking_visibility: crate::transcript_render::ThinkingVisibility,
    conversation: conversation::Conversation,
    presenter: block_presenter::BlockPresenter,
    view: block_presenter::ConversationView,
    history_view: Option<HistoryViewport>,
    editor: Editor,
    gestures: gestures::Gestures,
    recovery: recovery::Recovery,
    status: String,
    session_io: session_io::SessionIo,
    pickers: Pickers,
    task_return: Option<Pickers>,
    details: Option<evidence::Inspection>,
    clipboard_job: Option<ClipboardJob>,
    text_selection: text_selection::Selection,
    termination: CancellationToken,
    question: Option<QuestionModal>,
    cwd: PathBuf,
    config_root: Option<PathBuf>,
    session_label: String,
    // Selected preference from accepted History, not an active Turn's controls.
    reasoning_preference: Option<ion_ai::Reasoning>,
    context_estimate: Option<Result<ion_core::ContextReport, ion_core::AgentError>>,
    usage_totals: ion_core::UsageTotals,
    provider_usage: provider_usage::UsageStatus,
    model_billing: Option<ion_app::ModelBilling>,
}

pub struct ChatInit {
    pub services: std::sync::Arc<ion_app::Host>,
    pub setup: ion_app::SessionSetup,
    pub attachments: Vec<AttachmentSource>,
    pub startup_diagnostics: Vec<String>,
    pub initial_prompts: Vec<String>,
    pub passive_reopen: bool,
    pub tui_mode: Option<TuiMode>,
    pub dedicated_pane: bool,
    pub(crate) keys: KeyBindings,
    pub(crate) themes: crate::themes::Themes,
    pub(crate) interrupt: tokio::signal::unix::Signal,
    pub(crate) termination: CancellationToken,
}

pub async fn chat(init: ChatInit) -> Result<()> {
    let mut runtime = init
        .setup
        .into_application_control::<EditorDraft>()
        .with_shell_output();
    let background = runtime.background();
    let mut background_revision = 0;
    let mut completion_revision = 0;
    let mut mcp_changes = runtime.mcp_changes();
    let mut ui = Frontend {
        editor: Editor {
            attachments: init.attachments,
            ..Editor::default()
        },
        termination: init.termination,
        dedicated_pane: init.dedicated_pane,
        welcome: if init.passive_reopen {
            Welcome::None
        } else {
            Welcome::Chat
        },
        config_root: Some(init.services.config_root().to_owned()),
        keys: init.keys,
        themes: init.themes,
        model_billing: runtime.model_billing().cloned(),
        provider_usage: provider_usage::UsageStatus::new(init.passive_reopen),
        ..Frontend::default()
    };
    let mut interrupt = init.interrupt;
    let mut initial_prompts = Some(init.initial_prompts).filter(|prompts| !prompts.is_empty());
    let mut program = ProgramStatusState::default();
    ui.pickers.save_model_default = true;
    let mut terminal_owner = None;
    let mut screen_owner = None;
    let mut outcome = async {
        // All fallible terminal setup shares the control's shutdown boundary.
        let settings = ion_app::user_settings::UserSettings::load(init.services.config_root())?;
        ui.footer = orientation::Footer::from_settings(&settings)?;
        ui.mode = match init.tui_mode {
            Some(mode) => mode,
            None => settings.tui_mode()?.unwrap_or_default(),
        };
        ui.thinking_visibility = settings.thinking_visibility()?.unwrap_or_default();
        let questions = runtime
            .attach_question_responder()
            .context("attach the terminal question consumer")?;
        ui.session_io.request_refresh();
        if init.passive_reopen {
            ui.start_history_refresh(&runtime);
        }
        let enter = TerminalSession::enter_with_job_control();
        tokio::pin!(enter);
        // While the terminal negotiates modes, prepare the same read-only
        // snapshot the loop will apply. Neither path takes the other's lease.
        let entered = tokio::select! {
            terminal = &mut enter => terminal,
            () = ui.session_io.prefetch_refresh(), if ui.session_io.has_read() => enter.await,
        };
        terminal_owner = Some(entered.context("interactive chat requires a terminal")?);
        let terminal = terminal_owner.as_mut().expect("entered terminal");
        screen_owner = Some(if ui.dedicated_pane {
            let (width, height) = terminal.size()?;
            Screen::dedicated(width, height)
        } else {
            new_inline_screen(terminal, &ui.termination).await?
        });
        let screen = screen_owner.as_mut().expect("initialized screen");
        ui.cwd = runtime.session().cwd().context("terminal coding requires a working directory")?.to_owned();
        ui.session_label = format!("Session {}", &runtime.session().id().to_string()[..8]);
        for diagnostic in init.startup_diagnostics {
            ui.note(diagnostic);
        }
        let mut poll_control = true;
        let mut theme_poll = tokio::time::interval(Duration::from_secs(1));
        theme_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut spinner = tokio::time::interval(Duration::from_millis(100));
        spinner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_preview_paint: Option<Instant> = None;
        let mut preview_only = false;
        loop {
            terminal.check_active().context("terminal lifecycle failed")?;
            ui.provider_usage.bind(runtime.provider_usage().filter(|source| ui.footer.shows_provider_usage(source.kind())));
            ui.reconcile_recovery(runtime.session().id())?;
            ui.start_history_refresh(&runtime);
            if let Some(history) = &mut ui.history_view {
                history.start(runtime.session(), ui.conversation.revision(), runtime.is_busy());
            }
            ui.sync_question(questions.as_ref());
            ui.gestures.reconcile_stop(runtime.stop_target().as_ref());
            ui.reconcile_local_gestures();
            mcp::refresh(&runtime, &mut ui);
            ui.refresh_completion(Some(runtime.resources()), Some(runtime.commands()), false);
            program.blocked_refresh = ui.session_io.refresh_error.is_some();
            program.blocked_question = ui.question_owns_input();
            program.blocked_auth = ui.pickers.account_busy();
            program.publish(terminal, runtime.is_busy() || ui.session_io.reports_work())?;
            // Only another provisional update can defer a paint. A key,
            // resize, or committed update bypasses this deadline.
            let preview_deadline = if std::mem::take(&mut preview_only) {
                next_preview_paint.filter(|deadline| *deadline > Instant::now())
            } else {
                None
            };
            if preview_deadline.is_none() {
                let queued = runtime.queued_inputs(terminal.size()?.0 as usize);
                let operation = ActiveOperation::from_state(runtime.state());
                ui.spinner_visible = false;
                let painted = draw(terminal, screen, &mut ui, operation, Some(runtime.agent().model()), &queued).await?;
                next_preview_paint = painted.then(|| Instant::now() + PREVIEW_PAINT_INTERVAL);
                #[cfg(debug_assertions)]
                if std::env::var_os("ION_SMOKE_PANIC_AFTER_FIRST_DRAW").is_some() {
                    panic!("ION smoke panic after first terminal draw");
                }
            }
            // CLI text is not simulated editor input. Admit the ordered batch
            // once after first draw, without interpreting terminal commands.
            // Host custody owns all subsequent Turns, rejection and Stop.
            tokio::select! {
                biased;
                _ = crate::termination::requested(&mut interrupt, &ui.termination) => anyhow::bail!("terminal interrupted"),
                () = std::future::ready(()) => {}
            }
            if !ui.session_io.blocks_input() && let Some(prompts) = initial_prompts.take() {
                submit_initial_prompts(&mut runtime, &mut ui, prompts);
                poll_control = true;
                continue;
            }
            let retry_paint = next_preview_paint.is_none();
            let readiness = runtime.completion_changes();
            let gesture_deadline = ui.gestures.deadline();
            let usage_deadline = ui.provider_usage.deadline();
            let event = tokio::select! {
                _ = tokio::time::sleep_until(gesture_deadline.unwrap_or_else(tokio::time::Instant::now)), if gesture_deadline.is_some() => {
                    ui.gestures.expire(tokio::time::Instant::now());
                    continue;
                },
                _ = crate::termination::requested(&mut interrupt, &ui.termination) => anyhow::bail!("terminal interrupted"),
                _ = readiness.changed(completion_revision) => {
                    completion_revision = readiness.revision();
                    if let Some(owner) = &background { tasks::refresh(&mut ui, owner); }
                    poll_control = true;
                    continue;
                },
                changed = async { mcp_changes.as_mut().expect("MCP change receiver").changed().await }, if mcp_changes.is_some() => {
                    if changed.is_err() { mcp_changes = None; }
                    continue;
                },
                // Idle is eager. Disable this branch until another UI action
                // can have produced work or reliable updates.
                update = runtime.next(), if poll_control => {
                    poll_control = !matches!(update, ion_app::ControlUpdate::Idle);
                    program.observe(&update);
                    if matches!(&update, ion_app::ControlUpdate::BindingFinished(finished) if matches!(&finished.result, Ok(ion_app::BindingResult::SessionSwitched { .. }))) {
                        mcp_changes = runtime.mcp_changes();
                    }
                    preview_only = activity::is_preview(&update);
                    let _visible_settlement_error = activity::apply(&mut ui, &runtime, update)?;
                    continue;
                },
                revision = async { background.as_ref().expect("guarded owner").changed(background_revision).await }, if background.is_some() => {
                    background_revision = revision;
                    let owner = background.as_ref().expect("guarded owner");
                    owner.check()?;
                    let summary = owner.summary();
                    tasks::refresh(&mut ui, owner);
                    ui.status = format!("Background: {} running · {} retained results · /tasks", summary.running, summary.joined);
                    continue;
                },
                _ = tokio::time::sleep(Duration::from_millis(50)), if retry_paint => continue,
                _ = tokio::time::sleep_until(preview_deadline.unwrap_or_else(Instant::now)), if preview_deadline.is_some() => continue,
                _ = tokio::time::sleep_until(usage_deadline.unwrap_or_else(tokio::time::Instant::now)), if usage_deadline.is_some() => {
                    ui.provider_usage.start();
                    continue;
                },
                () = ui.provider_usage.complete(), if ui.provider_usage.pending() => continue,
                _ = spinner.tick(), if !retry_paint && ui.spinner_visible => {
                    ui.spinner_frame = ui.spinner_frame.wrapping_add(1);
                    continue;
                },
                _ = theme_poll.tick(), if ui.themes.watch_name().is_some() && !ui.session_io.reloading_presentation() => {
                    ui.theme_io.poll(&ui.themes);
                    continue;
                },
                completion = ui.theme_io.complete(), if ui.theme_io.has_job() => {
                    ui.apply_theme_completion(completion?);
                    ui.theme_io.start_next(&ui.themes);
                    continue;
                },
                current = async { ui.history_view.as_mut().expect("pending history").complete().await }, if ui.history_view.as_ref().is_some_and(HistoryViewport::pending) => {
                    ui.finish_history_read(current);
                    continue;
                },
                event = terminal.next_input_with_job_control() => event,
                joined = async { (&mut ui.clipboard_job.as_mut().expect("pending clipboard").task).await }, if ui.clipboard_job.is_some() => {
                    if let Err(error) = finish_joined_clipboard_paste(&mut ui, joined) {
                        ui.status = format!("Paste failed: {error:#}");
                    }
                    continue;
                },
                finished = ui.session_io.complete(), if ui.session_io.has_read() => {
                    match session_io::apply(&mut runtime, &mut ui, finished) {
                        Ok(Some(session_io::UiEffect::Copy(text))) => {
                            ui.status = match crate::clipboard::copy(&text, terminal).await {
                                Ok(crate::clipboard::CopyOutcome::Copied) => "Copied last assistant text".into(),
                                Ok(crate::clipboard::CopyOutcome::RequestedFromTerminal) => "Sent clipboard request to terminal".into(),
                                Err(error) => crate::clipboard::failure_status(error)?,
                            };
                        }
                        Ok(Some(session_io::UiEffect::ModelAccess { selection, missing, save_default, source })) => {
                            let access = if runtime.is_busy() {
                                Err(anyhow::anyhow!("This action is available after the operation"))
                            } else if missing {
                                login_in_terminal(terminal, screen, init.services.credentials(), &selection.provider, &mut program, &mut ui).await?
                            } else { Ok(()) };
                            let result = access.and_then(|()| configuration::model_access_ready(&runtime, &mut ui, init.services.clone(), selection, save_default));
                            match result {
                                Ok(()) => ui.session_io.retain_source(source),
                                Err(error) => {
                                    if let Some(source) = source { ui.return_command_source(source); }
                                    ui.status = format!("Model selection failed: {error:#}");
                                }
                            }
                        }
                        Ok(None) => {},
                        Err(error) => ui.status = format!("Session inspection failed: {error:#}"),
                    }
                    poll_control = true;
                    continue;
                },
                notice = ui.pickers.complete(), if ui.pickers.has_job() => {
                    if let Some(notice) = notice { ui.note(notice); }
                    continue;
                }
            };
            terminal.check_active().context("terminal lifecycle failed while awaiting input")?;
            let event = event.context("terminal input ended unexpectedly")??;
            invalidate_resized_input(terminal, screen, &mut ui)?;
            if ui.account_input(&event) { continue; }
            match event {
                InputEvent::SuspendRequested => {
                    suspend_terminal(terminal, screen, &mut ui, &mut program).await?;
                    poll_control = true;
                },
                InputEvent::Key(key) => {
                    if ui.begin_key(key) { continue; }
                    if ui.keys.matches(KeyAction::Suspend, key) {
                        suspend_terminal(terminal, screen, &mut ui, &mut program).await?;
                        poll_control = true;
                        continue;
                    }
                    let stop_target = runtime.stop_target();
                    let wake_only = stop_target.as_ref().is_some_and(ion_app::StopTarget::wake_only);
                    if let Some(confirmed) = ui.stop_key(key, stop_target) {
                        if confirmed {
                            runtime.request_stop();
                            if wake_only {
                                ui.status = "Pending wake cancelled; managed work was not stopped".into();
                            }
                            poll_control = true;
                        }
                        continue;
                    }
                    if ui.question_owns_input() {
                        let action = ui.question_key(key);
                        apply_question_action(&mut ui, questions.as_ref(), action, terminal, screen, &mut interrupt).await?;
                        poll_control = true;
                        continue;
                    }
                    let action = ui.key(key, Some(runtime.resources()), Some(runtime.commands()));
                    match interaction::resolve_editor_action(&runtime, &mut ui, action) {
                        Action::None => {},
                        Action::Quit => break,
                        Action::Submit(source) => {
                            let delivery = interaction::editor_delivery(&runtime, interaction::EditorIntent::Submit);
                            submit_editor(&mut runtime, &mut ui, delivery, source);
                        },
                        Action::Queue(source) => {
                            let delivery = interaction::editor_delivery(&runtime, interaction::EditorIntent::Queue);
                            submit_editor(&mut runtime, &mut ui, delivery, source);
                        },
                        Action::Recover => {
                            interaction::recover_queued_input(&mut runtime, &mut ui);
                        },
                        Action::Shell { command, exclude_from_context, source } => {
                            if ui.session_io.blocks_input() {
                                ui.restore_editor(source);
                                ui.status = "Shell command retained; not started".into();
                                continue;
                            }
                            match runtime.shell(command, exclude_from_context, source) {
                                Ok(_) => {
                                    ui.status.clear();
                                }
                                Err((source, error)) => {
                                    program.settle(ProgramStatus::Error);
                                    ui.restore_editor(source);
                                    ui.status = format!("Shell was not started: {error:#}");
                                }
                            }
                        },
                        Action::ChildTasks(target) => {
                            tasks::jump(&mut ui, background.as_deref(), target);
                        },
                        Action::InspectOutput => {
                            if let Err(error) = evidence::open_latest_output(&runtime, &mut ui) {
                                ui.status = format!("{error:#}");
                            }
                        },
                        Action::InspectAdjacent(later) => {
                            if !ui.session_io.command_slot_occupied()
                                && let Err(error) = evidence::adjacent(&mut ui, runtime.session(), later)
                            {
                                ui.status = format!("{error:#}");
                            }
                        },
                        Action::BrowseLiveOutput(occurrence) => {
                            if let Err(error) = evidence::browse_live(&mut ui, runtime.session(), occurrence) {
                                ui.status = format!("Cannot read retained output: {error:#}");
                            }
                        },
                        Action::ReadCapture(step) => {
                            if let Err(error) = retained_output::start(&mut ui, runtime.session(), step) {
                                ui.status = format!("Cannot read retained output: {error:#}");
                            }
                        },
                        Action::SaveOutput => {
                            match output::start(&mut ui, runtime.session()) {
                                Ok(()) => ui.status = "Saving output…".into(),
                                Err(error) => ui.status = format!("Output was not saved: {error:#}"),
                            }
                        },
                        Action::CopyDetail => {
                            copy_detail_evidence(&mut ui, terminal).await?;
                        },
                        Action::Command(command) => {
                            dispatch_command(
                                &mut runtime,
                                &init.services,
                                &mut ui,
                                terminal,
                                screen,
                                &mut program,
                                &mut interrupt,
                                command,
                            )
                            .await?;
                        },
                        Action::PasteClipboard => start_clipboard_paste(&mut ui, runtime.agent()),
                        Action::Pick(value) => apply_picker(&mut runtime, &init.services, &mut ui, terminal, screen, &mut program, value).await?,
                    }
                    poll_control = true;
                },
                InputEvent::Paste(text) => {
                    ui.gestures.reset();
                    if ui.question_owns_input() {
                        let action = ui
                            .question
                            .as_mut()
                            .expect("question owns input")
                            .paste(&text);
                        apply_question_action(&mut ui, questions.as_ref(), action, terminal, screen, &mut interrupt).await?;
                        poll_control = true;
                    } else if ui.input_target() == interaction::InputTarget::History {
                        if let Some(history) = &mut ui.history_view {
                            history.insert_query(&text);
                        }
                    } else if ui.input_target() != interaction::InputTarget::Details {
                        ui.insert(&text);
                    }
                },
                InputEvent::Rejected(error) => {
                    ui.gestures.invalidate();
                    ui.editor.break_edit_focus();
                    ui.status = error.to_string();
                },
                InputEvent::Resize(size) => {
                    ui.text_selection.invalidate();
                    ui.editor.completion.invalidate_visibility();
                    ui.pickers.invalidate_visibility();
                    if let Some(question) = &mut ui.question {
                        question.invalidate_visibility();
                    }
                    screen.note_resize((size.columns, size.rows));
                },
                InputEvent::Mouse(mouse) => {
                    ui.gestures.reset();
                    if let Some(text) = ui.transcript_mouse(mouse) {
                        copy_visible_selection(&mut ui, terminal, &text, false).await?;
                    }
                    ui.mouse(mouse.kind());
                },
                InputEvent::ColorsChanged => {},
            }
        }
        Ok(())
    }.await;
    ui.themes.cancel_preview();
    ui.pickers.close();
    // shutdown closes admission, stops and joins both preparation and Core work.
    // Process every reliable return/settlement even when presentation has failed.
    runtime.request_shutdown();
    while ui.session_io.has_read() {
        let finished = ui.session_io.complete().await;
        session_io::cleanup(&mut ui, finished, &mut outcome);
    }
    let report = runtime.shutdown().await;
    for update in report.updates {
        activity::cleanup_update(&mut ui, &runtime, update, &mut outcome);
    }
    for error in report.cleanup_errors {
        activity::combine_error(&mut outcome, error.into());
    }
    // A model binding may have committed before Stop, with its receipt
    // arriving during shutdown. Finish its requested default write as well.
    while ui.session_io.has_read() {
        let finished = ui.session_io.complete().await;
        session_io::cleanup(&mut ui, finished, &mut outcome);
    }
    if outcome.is_ok() {
        let refreshed: Result<()> = async {
            let path = runtime.session().file_path().ok();
            let history = session_io::final_history(
                runtime.session(),
                ui.conversation.checkpoint(runtime.session()),
            )
            .await?;
            ui.apply_history(path, history);
            Ok(())
        }
        .await;
        if let Err(error) = refreshed {
            activity::combine_error(&mut outcome, error.context("final Session refresh failed"));
        }
    }
    for cleanup in [
        cancel_clipboard_paste(&mut ui).await,
        ui.shutdown_theme_io().await,
        ui.pickers.shutdown().await,
    ] {
        if let Err(error) = cleanup {
            activity::combine_error(&mut outcome, error);
        }
    }
    if let Some(terminal) = terminal_owner.as_mut() {
        let cleanup: Result<()> = async {
            if let Some(screen) = screen_owner.as_mut()
                && outcome.is_ok()
            {
                // Publish pending output before releasing the surface.
                ui.view.follow_end();
                draw(terminal, screen, &mut ui, None, None, &[]).await?;
                release_surface(terminal, screen).await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = cleanup {
            activity::combine_error(&mut outcome, error);
        }
        if let Err(error) = terminal.restore() {
            activity::combine_error(&mut outcome, error.into());
        }
    }
    if outcome.is_ok()
        && std::io::stdout().is_terminal()
        && ui.conversation.items().next().is_some()
        && let Some(command) = resume_command(runtime.catalog(), runtime.session())
    {
        crate::print_stdout(format_args!("To resume: {command}"))?;
    }
    outcome
}

fn resume_command(
    catalog: &ion_app::SessionCatalog,
    session: &ion_core::Session,
) -> Option<String> {
    let path = session.file_path().ok()?;
    if catalog.is_managed_path(path) {
        return Some(format!("ion --session {} chat", session.id()));
    }
    // An external Session needs its absolute database path even from another cwd.
    let path = std::path::absolute(path).ok()?;
    let path = path.to_str()?;
    if path.chars().any(char::is_control) {
        return None;
    }
    Some(format!(
        "ion --session {} chat",
        shlex::try_quote(path).ok()?
    ))
}

// Shorten display labels only; selectors and current-Session matching use full IDs.
fn short_session_id(id: &str) -> &str {
    let end = id
        .char_indices()
        .nth(12)
        .map_or(id.len(), |(index, _)| index);
    &id[..end]
}

fn invalidate_resized_input(
    terminal: &TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
) -> Result<()> {
    // A key or paste can beat SIGWINCH in chat and before Session admission.
    let size = terminal.size()?;
    let published = if terminal.is_alt_screen()? {
        screen.fullscreen_size()
    } else {
        screen.observe_resize(size);
        screen.primary_size()
    };
    if size != published {
        // Stale paint cannot authorize a selection. Keyboard cursor motion
        // still follows the last painted wrapping until a new frame lands.
        ui.text_selection.invalidate();
        ui.invalidate_interaction_paint();
    }
    Ok(())
}

async fn release_surface(terminal: &mut TerminalSession, screen: &mut Screen) -> Result<()> {
    if terminal.is_alt_screen()? {
        terminal.leave_alt_screen()?;
        screen.invalidate();
    }
    // Closing must not archive picker chrome or erase an unqualified surface.
    // Allow the existing resize/query recovery to settle, but never hold exit
    // indefinitely when the terminal stops answering geometry queries.
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if terminal.try_release_inline(screen).await? {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("terminal surface could not be qualified for cleanup")?
}

async fn suspend_terminal(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    program: &mut ProgramStatusState,
) -> Result<()> {
    ui.editor.break_edit_focus();
    ui.invalidate_interaction_paint();
    terminal.release_inline(screen).await?;
    terminal
        .suspend_to_job_control()
        .await
        .context("suspend terminal job")?;
    program.published = None;
    // The shell may have written anywhere while we were stopped. Its current
    // cursor, not the old live footprint, establishes our new ownership boundary.
    *screen = reacquire_inline_screen(terminal, screen, &ui.termination)
        .await
        .context("restore terminal after job suspension")?;
    Ok(())
}

async fn reacquire_inline_screen(
    terminal: &mut TerminalSession,
    screen: &Screen,
    termination: &CancellationToken,
) -> Result<Screen> {
    if screen.is_dedicated() {
        let (width, height) = terminal.size()?;
        Ok(Screen::dedicated(width, height))
    } else {
        new_inline_screen(terminal, termination).await
    }
}

async fn new_inline_screen(
    terminal: &mut TerminalSession,
    termination: &CancellationToken,
) -> Result<Screen> {
    if terminal.is_alt_screen()? {
        terminal.leave_alt_screen()?;
    }
    loop {
        let geometry = tokio::select! {
            biased;
            _ = termination.cancelled() => anyhow::bail!("terminal interrupted"),
            geometry = terminal.primary_geometry() => geometry.context("read primary terminal geometry")?,
        };
        if let Some(((width, height), (cursor_column, cursor_row))) = geometry {
            anyhow::ensure!(
                cursor_column < width && cursor_row < height,
                "primary cursor reply is outside terminal geometry"
            );
            return Ok(Screen::with_live_height(width, cursor_row, height, 1));
        }
        tokio::task::yield_now().await;
    }
}

impl Frontend {
    // While account work owns input, stop takes effect only after the join.
    // Keep terminal lifecycle input independent of the account operation.
    fn account_input(&mut self, event: &InputEvent) -> bool {
        if !self.pickers.account_busy() {
            return false;
        }
        match event {
            InputEvent::Key(key)
                if !key.repeat
                    && (self.keys.matches(KeyAction::Cancel, *key)
                        || self.keys.matches(KeyAction::Interrupt, *key)) =>
            {
                self.pickers.cancel_account();
                true
            }
            InputEvent::Key(key) if self.keys.matches(KeyAction::Suspend, *key) => false,
            InputEvent::Key(_)
            | InputEvent::Paste(_)
            | InputEvent::Mouse(_)
            | InputEvent::Rejected(_) => true,
            _ => false,
        }
    }
}

async fn login_in_terminal(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    credentials: &CredentialStore,
    provider: &str,
    program: &mut ProgramStatusState,
    ui: &mut Frontend,
) -> Result<Result<()>> {
    anyhow::ensure!(!provider.is_empty(), "use /login PROVIDER");
    terminal.release_inline(screen).await?;
    // Command admission allows credential entry only while foreground control is idle.
    program.blocked_auth = true;
    program.publish(terminal, false)?;
    let prompt = format!("{provider} API key: ");
    // Secret entry is cancellation-safe and quarantines type-ahead on drop.
    // Once a key is submitted, the existing save below must still be joined.
    let entry = tokio::select! {
        biased;
        _ = ui.termination.cancelled() => Ok(Err(ion_terminal::SecretRejection::Cancelled)),
        entry = terminal.read_secret(&prompt) => entry,
    }
    .context("read login credential")?;
    let result = match entry
        .map_err(anyhow::Error::new)
        .context("read login credential")
    {
        Ok(key) => {
            let credentials = credentials.clone();
            let target = provider.to_owned();
            let saved =
                tokio::task::spawn_blocking(move || credentials.save_api_key(&target, &key))
                    .await
                    .context("join credential save")?;
            // A late directory sync failure can follow publication of the new
            // key. Retire the old balance after any attempted save.
            ui.provider_usage.credential_changed(provider);
            saved
        }
        Err(error) => Err(error),
    };
    let restored = reacquire_inline_screen(terminal, screen, &ui.termination).await;
    program.blocked_auth = false;
    program.publish(terminal, false)?;
    *screen = restored.context("restore inline chat after login")?;
    Ok(result)
}

async fn copy_detail_evidence(ui: &mut Frontend, terminal: &mut TerminalSession) -> Result<()> {
    let Some((number, evidence)) = ui
        .details
        .as_ref()
        .and_then(|details| details.view.copy_evidence())
    else {
        ui.status = "No selected tool evidence; open /tool N to copy".into();
        return Ok(());
    };
    let outcome = crate::clipboard::copy(evidence, terminal).await;
    ui.status = match outcome {
        Ok(crate::clipboard::CopyOutcome::Copied) => {
            format!("Copied tool {number} evidence")
        }
        Ok(crate::clipboard::CopyOutcome::RequestedFromTerminal) => {
            format!("Sent tool {number} clipboard request to terminal")
        }
        Err(error) => crate::clipboard::failure_status(error)?,
    };
    Ok(())
}

// The outer result owns terminal lifecycle; only the editor's own failure is
// recoverable. Never resume admission after losing input or physical output.
async fn edit_text_in_terminal(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    interrupt: &mut tokio::signal::unix::Signal,
    termination: &CancellationToken,
    cwd: &Path,
    text: &str,
    max_bytes: usize,
) -> Result<Result<String>> {
    let handoff = async {
        terminal
            .release_inline(screen)
            .await
            .context("release chat surface for editor")?;
        let edited = terminal
            .with_external(|| crate::external_editor::edit(cwd, text, max_bytes, termination))
            .await
            .context("external editor terminal handoff")?;
        *screen = reacquire_inline_screen(terminal, screen, termination)
            .await
            .context("restore inline chat after editor")?;
        Ok(edited)
    };
    tokio::pin!(handoff);
    loop {
        tokio::select! {
            biased;
            signal = interrupt.recv() => {
                // The cooked TTY delivers Ctrl-C to both processes. The editor
                // owns interrupts through terminal restoration; do not replay
                // its cancellation as an Ion exit or cancel its wait future.
                anyhow::ensure!(signal.is_some(), "terminal interrupt observer closed");
            }
            result = &mut handoff => return result,
        }
    }
}

fn context_report(report: &Result<ion_core::ContextReport, ion_core::AgentError>) -> String {
    use ion_core::{ContextCapacity, ContextEstimateBasis};
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            return format!(
                "Context estimate unavailable: {}",
                crate::metadata_field(&error.to_string())
            );
        }
    };
    let model = format!(
        "{}/{}",
        crate::metadata_field(&report.model.provider),
        crate::metadata_field(&report.model.model)
    );
    let active = report
        .turn
        .map_or_else(String::new, |turn| format!(" · turn {turn} active"));
    let window = report
        .context_window_tokens
        .map_or_else(|| "unknown".into(), |window| window.to_string());
    let basis = match report.basis {
        ContextEstimateBasis::Calibrated => "calibrated",
        ContextEstimateBasis::BytesFallback => "cold, byte-based",
    };
    let budget = match report.capacity {
        ContextCapacity::Available { max_output_tokens } => {
            format!("Output budget: ≤{max_output_tokens} tokens")
        }
        ContextCapacity::RequestBytesExceeded => {
            "Output budget unavailable: retained request exceeds byte limit".into()
        }
        ContextCapacity::ContextWindowExhausted => {
            "Output budget unavailable: estimated input fills context window".into()
        }
        ContextCapacity::OutputDisabled => {
            "Output budget unavailable: configured output ceiling is zero".into()
        }
    };
    format!(
        "Context estimate · {model} · entry {}{active}\n~{} input tokens ({basis}) · window {window} tokens\n{budget} · retained request {}/{} bytes (planning, not wire)\nCurrent instructions/tools; excludes draft/queued input. Not an in-flight budget; active turns may retain earlier instructions/loadouts.",
        report.revision,
        report.estimated_input_tokens,
        report.retained_request_bytes,
        report.max_request_bytes,
    )
}

fn transcript_item_turn(item: &TranscriptItem) -> Option<u64> {
    match item {
        TranscriptItem::User(message) | TranscriptItem::Assistant(message) => message.turn,
        TranscriptItem::ActivityGroup(group) => Some(group.turn),
        TranscriptItem::Readiness { turn, .. } | TranscriptItem::TurnTermination { turn, .. } => {
            Some(*turn)
        }
        TranscriptItem::UserShell(_) | TranscriptItem::Oversized { .. } => None,
    }
}

enum Action {
    None,
    Submit(EditorDraft),
    Shell {
        command: String,
        exclude_from_context: bool,
        source: EditorDraft,
    },
    Queue(EditorDraft),
    Recover,
    PasteClipboard,
    CopyDetail,
    InspectOutput,
    InspectAdjacent(bool),
    ChildTasks(crate::tool_output::delegation::TaskTarget),
    BrowseLiveOutput(ion_core::ToolOccurrence),
    ReadCapture(retained_output::Step),
    SaveOutput,
    Command(CommandInput),
    Pick(PickerValue),
    Quit,
}

impl Frontend {
    fn sync_question(&mut self, responder: Option<&QuestionResponder>) {
        let Some(responder) = responder else {
            return;
        };
        match responder.pending() {
            Ok(Some(pending)) => {
                if self
                    .question
                    .as_ref()
                    .is_none_or(|question| question.request() != pending.request)
                {
                    self.question = Some(QuestionModal::new(pending.request, pending.questions));
                    self.editor.completion.clear();
                    self.editor.break_edit_focus();
                }
            }
            Ok(None) => {
                if self.question.take().is_some() {
                    self.status = "Question closed".into();
                    self.editor.break_edit_focus();
                }
            }
            Err(_) => {
                self.question = None;
            }
        }
    }

    fn question_owns_input(&self) -> bool {
        self.input_target() == interaction::InputTarget::Question
    }

    fn question_visible(&self) -> bool {
        self.question_owns_input()
            && self
                .question
                .as_ref()
                .is_some_and(|question| !question.is_collapsed())
    }

    fn attach(&mut self, attachment: AttachmentSource) {
        self.gestures.invalidate();
        self.editor.attach(attachment);
        self.status = format!(
            "{} attachment(s) attached to the next prompt",
            self.editor.attachments.len()
        );
    }

    #[cfg(test)]
    fn pending_history_rows(&mut self, width: usize) -> Vec<Line<'static>> {
        self.history_rows(width, conversation::Rows::Pending)
    }

    fn history_rows(&mut self, width: usize, selection: conversation::Rows) -> Vec<Line<'static>> {
        let mut rows = Vec::new();
        if let Some(banner) = self.conversation.banner() {
            rows.push(Line::default());
            rows.extend(notice_rows(banner, width));
            rows.push(Line::default());
        }
        let content = self.presenter.publication(
            &self.conversation,
            width.saturating_sub(1).max(1),
            selection,
            &crate::tool_output::RenderOptions::new(
                self.output_detail,
                self.themes.theme(),
                self.thinking_visibility,
                &self.cwd,
            ),
        );
        rows.extend(content);
        rows
    }

    fn print(&mut self, message: String) {
        self.conversation.note(message, false);
        self.view.follow_end();
    }

    fn note(&mut self, message: String) {
        self.conversation.note(message, true);
        self.view.follow_end();
    }

    fn refresh_completion(
        &mut self,
        resources: Option<&Resources>,
        commands: Option<&ion_app::CommandCatalog>,
        force: bool,
    ) {
        if self.input_target() != interaction::InputTarget::Composer {
            self.editor.completion.clear();
            self.pickers.cancel_files();
            return;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let scope = self.editor.completion.file_scope(
            &self.editor.draft,
            self.editor.cursor,
            &self.cwd,
            home.as_deref(),
            force,
        );
        self.editor.completion.refresh(
            &self.editor.draft,
            self.editor.cursor,
            resources,
            commands,
            scope.as_ref().and_then(|scope| self.pickers.files(scope)),
            force,
        );
        if self.editor.completion.wants_files()
            && let Some(scope) = scope
        {
            self.pickers.request_files(&scope);
        } else {
            self.pickers.cancel_files();
        }
    }

    fn key(
        &mut self,
        key: KeyEvent,
        resources: Option<&Resources>,
        commands: Option<&ion_app::CommandCatalog>,
    ) -> Action {
        if self.begin_key(key) {
            return Action::None;
        }
        if tasks::from_details(self) {
            return tasks::key(self, key);
        }
        if self.input_target() == interaction::InputTarget::Details {
            self.invalidate_interaction_paint();
            self.editor.break_edit_focus();
            self.editor.completion.clear();
            return self.detail_key(key);
        }
        if self.input_target() == interaction::InputTarget::History {
            return self.history_key(key);
        }
        // The real input pump dispatches question actions to Host. Direct
        // frontend callers must never fall through into composer editing.
        if self.input_target() == interaction::InputTarget::Question {
            return Action::None;
        }
        if self.theme_picker.is_some()
            && matches!(
                self.keys.action(crate::keybindings::PICKER, key),
                Some(KeyAction::Cancel | KeyAction::Interrupt)
            )
        {
            self.cancel_theme_picker();
            return Action::None;
        }
        if self.pickers.active().is_some() {
            self.editor.break_edit_focus();
            self.editor.completion.clear();
            return self
                .pickers
                .key(key, &self.keys)
                .map_or(Action::None, Action::Pick);
        }
        let mut input = self.keys.action(COMPOSER, key);
        let completion_key = self
            .keys
            .action(COMPLETION, key)
            .or(input.filter(|action| *action == KeyAction::FollowUp));
        self.refresh_completion(resources, commands, input == Some(KeyAction::Tab));
        if (self.editor.completion.active() || self.editor.completion.wants_files())
            && completion_key == Some(KeyAction::Cancel)
        {
            self.editor.break_edit_focus();
            self.editor.completion.dismiss();
            self.pickers.cancel_files();
            return Action::None;
        }
        if self.editor.completion.visible()
            || (self.editor.completion.active() && completion_key == Some(KeyAction::Tab))
        {
            match completion_key {
                Some(KeyAction::SelectUp | KeyAction::SelectDown) => {
                    self.editor.break_edit_focus();
                    self.editor
                        .completion
                        .move_selection(completion_key == Some(KeyAction::SelectDown));
                    return Action::None;
                }
                Some(confirm @ (KeyAction::Tab | KeyAction::Confirm | KeyAction::FollowUp)) => {
                    if key.repeat {
                        return Action::None;
                    }
                    self.editor.break_edit_focus();
                    if !self.editor.completion.visible() {
                        return Action::None;
                    }
                    let Some((range, text, cursor)) =
                        self.editor.completion.replacement(&self.editor.draft)
                    else {
                        return Action::None;
                    };
                    let command = self.editor.completion.completes_command();
                    self.editor.replace_text(range, &text, cursor);
                    self.editor.completion.clear();
                    // For commands, preserve the intent the fully typed text
                    // would have. File completion only edits the draft.
                    input = match (command, confirm) {
                        (true, KeyAction::Confirm) => Some(KeyAction::Submit),
                        (true, KeyAction::FollowUp) => Some(KeyAction::FollowUp),
                        _ => return Action::None,
                    };
                }
                _ => {}
            }
        }
        // Completion owns navigation aliases before composer activation policy.
        if key.repeat && input.is_some_and(KeyAction::requires_fresh_press) {
            return Action::None;
        }
        self.editor.prepare_edit_key(key, &self.keys);
        // Preparing clipboard attachments never acknowledges a future prompt.
        if self.clipboard_pending()
            && matches!(input, Some(KeyAction::Submit | KeyAction::FollowUp))
            && Builtin::parse(self.editor.draft.split_whitespace().next().unwrap_or("")).is_none()
        {
            self.status = "Wait for clipboard paste, then send the prompt".into();
            return Action::None;
        }
        if matches!(input, Some(KeyAction::Interrupt | KeyAction::Cancel))
            && let Some(task) = self.clipboard_cancel_target()
        {
            let target = gestures::Target::Clipboard(task);
            if self
                .gestures
                .activate(target, key, tokio::time::Instant::now())
            {
                self.clipboard_job
                    .as_ref()
                    .expect("retained clipboard")
                    .stop
                    .cancel();
                self.status = "Cancelling input preparation…".into();
            }
            return Action::None;
        }
        if self.editor.undo_key(key, &self.keys) || self.editor.yank_keys(key, &self.keys) {
            self.refresh_completion(resources, commands, false);
            return Action::None;
        }
        if input.is_some_and(|action| self.editor.apply(action)) {
            self.refresh_completion(resources, commands, false);
            return Action::None;
        }
        let action = match input {
            Some(KeyAction::Interrupt | KeyAction::Cancel)
                if input == Some(KeyAction::Interrupt)
                    || self.editor.draft.trim_start().starts_with('!') =>
            {
                let now = tokio::time::Instant::now();
                if self.editor.draft.is_empty() && self.editor.attachments.is_empty() {
                    if self.gestures.confirm(gestures::Target::Exit, key, now) {
                        return Action::Quit;
                    }
                } else if self.gestures.activate(
                    gestures::Target::Clear(self.editor.baseline),
                    key,
                    now,
                ) {
                    self.editor.clear_draft();
                    self.status = format!(
                        "Draft cleared · {} restores text and attachments",
                        self.keys.hint(KeyAction::Undo)
                    );
                }
                Action::None
            }
            Some(KeyAction::Cancel)
                if self.editor.draft.trim().is_empty() && self.editor.attachments.is_empty() =>
            {
                if self.gestures.confirm(
                    gestures::Target::Tree(self.editor.baseline),
                    key,
                    tokio::time::Instant::now(),
                ) {
                    Action::Command(CommandInput::Shortcut(Builtin::Tree))
                } else {
                    Action::None
                }
            }
            Some(KeyAction::Exit)
                if !key.repeat
                    && self.editor.draft.is_empty()
                    && self.editor.attachments.is_empty() =>
            {
                Action::Quit
            }
            Some(KeyAction::Tab) => {
                if !self.editor.completion.wants_files() {
                    self.insert("\t");
                }
                Action::None
            }
            Some(KeyAction::ExpandTools) => {
                if self.mode == TuiMode::Inline && !self.dedicated_pane {
                    self.open_history(HistoryViewport::expanded_tools());
                    return Action::None;
                }
                self.toggle_tool_output();
                Action::None
            }
            Some(KeyAction::ToggleThinking) => {
                self.toggle_thinking();
                Action::None
            }
            Some(KeyAction::InspectOutput) => {
                if self.mode == TuiMode::Fullscreen
                    && self.view.is_reading()
                    && let Some(view) = self
                        .view
                        .top_activity()
                        .map(DetailView::at_activity)
                        .or_else(|| self.view.top_source().map(DetailView::at_source))
                {
                    self.details = Some(evidence::Inspection::live(view));
                    Action::None
                } else {
                    Action::InspectOutput
                }
            }
            Some(action @ (KeyAction::TranscriptPrevious | KeyAction::TranscriptNext))
                if self.mode == TuiMode::Fullscreen =>
            {
                self.presenter.jump_message(
                    &self.conversation,
                    &mut self.view,
                    action == KeyAction::TranscriptNext,
                    self.thinking_visibility,
                );
                Action::None
            }
            Some(KeyAction::TranscriptTail) if self.mode == TuiMode::Fullscreen => {
                self.view.follow_end();
                Action::None
            }
            Some(KeyAction::Transcript) => {
                self.open_history(HistoryViewport::default());
                return Action::None;
            }
            Some(KeyAction::TranscriptFind) => {
                self.open_find();
                return Action::None;
            }
            Some(KeyAction::Attachments) => {
                Action::Command(CommandInput::Shortcut(Builtin::Attachments))
            }
            Some(KeyAction::Copy) => Action::Command(CommandInput::Shortcut(Builtin::Copy)),
            Some(KeyAction::External) => Action::Command(CommandInput::Shortcut(Builtin::Editor)),
            Some(KeyAction::Model) => Action::Command(CommandInput::Shortcut(Builtin::Model)),
            Some(KeyAction::Resume) => Action::Command(CommandInput::Shortcut(Builtin::Resume)),
            Some(KeyAction::CycleReasoning) => Action::Command(CommandInput::CycleReasoning),
            Some(KeyAction::ModelForward) => Action::Command(CommandInput::CycleModel(
                ion_app::ModelCycleDirection::Forward,
            )),
            Some(KeyAction::ModelBackward) => Action::Command(CommandInput::CycleModel(
                ion_app::ModelCycleDirection::Backward,
            )),
            Some(KeyAction::Paste) => Action::PasteClipboard,
            Some(KeyAction::NewLine) => {
                self.insert("\n");
                Action::None
            }
            Some(KeyAction::FollowUp) => {
                if self.editor.draft.trim().is_empty() && self.editor.attachments.is_empty() {
                    Action::None
                } else {
                    Action::Queue(self.editor.take_literal())
                }
            }
            Some(KeyAction::Submit) => {
                let syntax = self.editor.draft.trim();
                let invalid_shell = interaction::submission_error(&self.editor.draft);
                if syntax.is_empty() && self.editor.attachments.is_empty() {
                    Action::None
                } else if let Some(status) = invalid_shell {
                    self.status = status.into();
                    Action::None
                } else {
                    let source = self.editor.take_literal();
                    self.submit_literal(source)
                }
            }
            Some(KeyAction::Dequeue) => Action::Recover,
            Some(KeyAction::CursorUp | KeyAction::CursorDown) => {
                self.editor
                    .move_vertical(input == Some(KeyAction::CursorDown));
                Action::None
            }
            Some(KeyAction::PageUp) => {
                self.view.scroll(-10);
                Action::None
            }
            Some(KeyAction::PageDown) => {
                self.view.scroll(10);
                Action::None
            }
            None => {
                if let Some(ch) = keybindings::printable(key) {
                    let mut bytes = [0; 4];
                    self.editor.insert_typed(ch.encode_utf8(&mut bytes));
                }
                Action::None
            }
            _ => Action::None,
        };
        self.refresh_completion(resources, commands, false);
        action
    }

    fn transcript_mouse(&mut self, event: MouseEvent) -> Option<String> {
        if self.mode != TuiMode::Fullscreen
            || self.input_target() != interaction::InputTarget::Composer
        {
            return None;
        }
        if event.modifiers() != Modifiers::NONE {
            self.text_selection.cancel_drag();
            return None;
        }
        let (row, col) = (event.row(), event.column());
        match event.kind() {
            MouseKind::Press(0) => {
                self.text_selection.press(row, col);
            }
            MouseKind::Drag(0) => {
                self.text_selection.drag(row, col);
            }
            MouseKind::Release(0 | 3) => return self.text_selection.release(row, col),
            _ => self.text_selection.cancel_drag(),
        }
        None
    }

    fn mouse(&mut self, kind: MouseKind) {
        let down = match kind {
            MouseKind::ScrollUp => false,
            MouseKind::ScrollDown => true,
            _ => return,
        };
        self.text_selection.invalidate();
        self.invalidate_interaction_paint();
        match self.input_target() {
            interaction::InputTarget::Details => {
                let details = self.details.as_mut().expect("derived inspector focus");
                let movement = if down { 3 } else { -3 };
                if let Some(capture) = &mut details.capture {
                    capture.scroll(movement);
                } else {
                    details.view.scroll_by(movement);
                }
            }
            interaction::InputTarget::History => {
                if let Some(history) = &mut self.history_view {
                    history.scroll(if down { 3 } else { -3 });
                }
            }
            interaction::InputTarget::Picker => self.pickers.move_selection(down, 1),
            interaction::InputTarget::Question => self.view.scroll(if down { 3 } else { -3 }),
            interaction::InputTarget::Composer => {
                self.editor.break_edit_focus();
                self.view.scroll(if down { 3 } else { -3 });
            }
        }
    }

    fn open_history(&mut self, view: HistoryViewport) {
        self.editor.completion.clear();
        self.pickers.cancel_files();
        self.history_view = Some(view);
    }

    fn open_find(&mut self) {
        let mut history = HistoryViewport::default();
        history.toggle_find();
        self.open_history(history);
    }

    fn history_key(&mut self, key: KeyEvent) -> Action {
        let history = self
            .history_view
            .as_mut()
            .expect("derived transcript focus");
        let finding = history.is_finding();
        let Some(action) = self.keys.action(
            if finding {
                crate::keybindings::FIND
            } else {
                HISTORY
            },
            key,
        ) else {
            if finding && let Some(ch) = keybindings::printable(key) {
                history.insert_query(ch.encode_utf8(&mut [0; 4]));
            }
            return Action::None;
        };
        if key.repeat && action.requires_fresh_press() {
            return Action::None;
        }
        if finding {
            match action {
                KeyAction::Cancel | KeyAction::Interrupt | KeyAction::TranscriptFind => {
                    history.toggle_find()
                }
                KeyAction::Transcript => self.history_view = None,
                KeyAction::InspectOutput => self.inspect_history(),
                KeyAction::FindNext | KeyAction::FindPrevious => {
                    history.step_match(action == KeyAction::FindPrevious)
                }
                KeyAction::PageUp | KeyAction::PageDown => {
                    history.turn_page(action == KeyAction::PageDown)
                }
                KeyAction::TranscriptTail => history.follow_end(),
                _ => history.edit_query(action),
            }
            return Action::None;
        }
        let page = history.page_rows.max(1) as isize;
        match action {
            KeyAction::Cancel | KeyAction::Transcript => self.history_view = None,
            KeyAction::ExpandTools if history.is_expanded_tools() => self.history_view = None,
            KeyAction::InspectOutput => self.inspect_history(),
            KeyAction::TranscriptFind => history.toggle_find(),
            KeyAction::DetailUp => history.scroll(-1),
            KeyAction::DetailDown => history.scroll(1),
            KeyAction::PageUp => history.scroll(-page),
            KeyAction::PageDown => history.scroll(page),
            KeyAction::DetailEnd | KeyAction::TranscriptTail => history.follow_end(),
            KeyAction::TranscriptPrevious | KeyAction::TranscriptNext => {
                if let Some(document) = &history.page {
                    history.presenter.jump_message(
                        document,
                        &mut history.view,
                        action == KeyAction::TranscriptNext,
                        self.thinking_visibility,
                    );
                }
            }
            _ => {}
        }
        Action::None
    }

    fn inspect_history(&mut self) {
        let history = self
            .history_view
            .as_mut()
            .expect("derived transcript focus");
        let activity = history.view.top_activity();
        let source = history.open_inspection();
        let view = if let Some(activity) = activity {
            DetailView::at_activity(activity)
        } else {
            source.map_or_else(DetailView::default, DetailView::at_source)
        };
        self.details = Some(evidence::Inspection::page(view));
    }

    fn finish_history_read(&mut self, completion: history_view::Completion) {
        match completion {
            history_view::Completion::Current => {}
            history_view::Completion::LoadedPage { at_start } => {
                if let Some(history) = &self.history_view
                    && history.is_archive()
                {
                    let source = if at_start {
                        history.page_first_source()
                    } else {
                        None
                    };
                    let view = source.map_or_else(DetailView::default, DetailView::at_source);
                    self.details = Some(evidence::Inspection::page(view));
                }
            }
            history_view::Completion::Stale => {
                self.details = None;
                self.history_view = None;
                self.status = "Transcript selection changed; reopen history".into();
            }
            history_view::Completion::Expanded(source) => {
                self.details = Some(evidence::Inspection::page(DetailView::at_source(source)));
            }
        }
    }

    fn discard_provisional(&mut self) {
        self.view.discard_provisional();
        if let Some(details) = &mut self.details
            && matches!(details.source, evidence::Source::Live)
        {
            details.view.discard_provisional();
        }
    }

    fn open_live_details(&mut self, selection: evidence::Select) {
        match selection.view(self.conversation.items()) {
            Ok(view) => self.details = Some(evidence::Inspection::live(view)),
            Err(status) => self.status = status.into(),
        }
    }

    #[cfg(test)]
    fn open_details(&mut self, number: Option<usize>) {
        self.open_live_details(
            number.map_or(evidence::Select::Conversation, evidence::Select::Number),
        );
    }
}

async fn prepare_draw(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &Frontend,
) -> Result<Option<(u16, u16)>> {
    if matches!(
        ui.input_target(),
        interaction::InputTarget::Details | interaction::InputTarget::History
    ) || tasks::from_details(ui)
        || ui.mode == TuiMode::Fullscreen
    {
        terminal.enter_alt_screen(screen).await?;
        let (width, height) = terminal.size()?;
        screen.resize_fullscreen(width, height);
        return Ok(Some((width, height)));
    }
    if terminal.is_alt_screen()? {
        // Restore first: the alternate cursor is not evidence about primary
        // ownership. Reconcile the parked, cleared primary tail before repaint.
        terminal.leave_alt_screen()?;
        screen.invalidate();
    }
    Ok(terminal.prepare_inline(screen).await?)
}

async fn draw(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    model: Option<&ModelRef>,
    queued: &[ion_app::QueuedInput],
) -> Result<bool> {
    if terminal.colors_need_refresh() {
        terminal.refresh_colors().await?;
    }
    ui.themes.observe(terminal.colors());
    ui.sync_theme_preview();
    // Layout is not publication: a deferred geometry reconciliation cannot
    // leave an old menu authorized as a keyboard target.
    ui.invalidate_interaction_paint();
    let Some(geometry) = prepare_draw(terminal, screen, ui).await? else {
        ui.text_selection.invalidate();
        return Ok(false);
    };
    draw_prepared(terminal, screen, ui, operation, model, queued, geometry)
}

fn draw_prepared(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    model: Option<&ModelRef>,
    queued: &[ion_app::QueuedInput],
    (width, height): (u16, u16),
) -> Result<bool> {
    if ui.mode != TuiMode::Fullscreen || ui.input_target() != interaction::InputTarget::Composer {
        ui.text_selection.invalidate();
    }
    if tasks::from_details(ui) {
        return tasks::draw(terminal, screen, ui, operation, width, height);
    }
    if ui.input_target() == interaction::InputTarget::Details {
        return evidence::draw(terminal, screen, ui, operation, width, height);
    }
    if ui.history_view.is_some() {
        return draw_history_fullscreen(terminal, screen, ui, (width, height));
    }
    if ui.mode == TuiMode::Fullscreen {
        return draw_chat_fullscreen(
            terminal,
            screen,
            ui,
            operation,
            model,
            queued,
            (width, height),
        );
    }

    let disclosure = (ui.output_detail, ui.thinking_visibility);
    if ui
        .inline_disclosure
        .is_some_and(|painted| painted != disclosure)
    {
        screen.request_replay();
    }
    let publication = ui.conversation.prepare_publication();
    let selection = if screen.replay_pending() {
        conversation::Rows::Sealed
    } else {
        conversation::Rows::Pending
    };
    let commit_rows = ui.history_rows(width.max(1) as usize, selection);
    let width = width.max(1) as usize;
    let physical_budget = height.max(1) as usize;
    let dock = dock::Dock::prepare(ui, operation, model, queued, width, physical_budget);
    let mut live_rows = ui.presenter.window(
        &ui.conversation,
        &mut ui.view,
        (width, dock.body_rows),
        true,
        operation.is_some(),
        &crate::tool_output::RenderOptions::new(
            ui.output_detail,
            ui.themes.theme(),
            ui.thinking_visibility,
            &ui.cwd,
        ),
    );
    let body_height = live_rows.len();
    let cursor = dock.cursor.map(|(row, col)| (body_height + row, col));
    live_rows.extend(dock.rows);
    let frame = Frame {
        live: &live_rows,
        cursor,
    };
    let desired_live_height = frame.required_rows(width as u16).min(physical_budget);
    let painted = terminal.paint_inline(screen, |screen, out| {
        screen.begin_replay(out)?;
        screen.commit_lines(out, &commit_rows)?;
        if desired_live_height > screen.live_height() {
            screen.ensure_live_height(out, desired_live_height)?;
        } else if desired_live_height < screen.live_height() {
            screen.set_live_height(desired_live_height);
        }
        screen.draw(out, &frame)
    })?;
    let Some(receipt) = painted else {
        return Ok(false);
    };
    dock.paint.observe(ui, receipt);
    ui.inline_disclosure = Some(disclosure);
    assert!(
        ui.conversation.acknowledge(publication),
        "paint acknowledges its prepared source prefix"
    );
    Ok(true)
}

fn settlement_program_status(outcome: &ion_app::OperationOutcome) -> ProgramStatus {
    use ion_app::OperationOutcome;
    match outcome {
        OperationOutcome::Turn(Err(ion_core::AgentError::Cancelled))
        | OperationOutcome::Compact(Err(ion_core::AgentError::Cancelled)) => ProgramStatus::Idle,
        OperationOutcome::Shell(Ok(output)) if output.value["cancelled"] == true => {
            ProgramStatus::Idle
        }
        OperationOutcome::Shell(Ok(output)) if output.is_error => ProgramStatus::Error,
        OperationOutcome::NotDispatched(_)
        | OperationOutcome::Turn(Err(_))
        | OperationOutcome::Compact(Err(_))
        | OperationOutcome::Shell(Err(_)) => ProgramStatus::Error,
        _ => ProgramStatus::Done,
    }
}

fn status_feedback(ui: &Frontend, width: usize) -> Option<String> {
    if let Some(prompt) = ui.gestures.prompt() {
        return Some(prompt.to_owned());
    }
    let editor_error = (ui.input_target() == interaction::InputTarget::Composer)
        .then(|| ui.editor.error.map(|error| error.to_string()))
        .flatten();
    let notice = editor_error.as_deref().unwrap_or(&ui.status);
    let attachment = if ui.editor.attachments.is_empty() {
        String::new()
    } else {
        format!(
            " · {} attachment(s) attached · {} manage",
            ui.editor.attachments.len(),
            ui.keys.hint(KeyAction::Attachments)
        )
    };

    let recovery = if ui.editor.recovered.is_empty() {
        String::new()
    } else {
        format!(
            " · {} recovered draft(s) · {} cycles",
            ui.editor.recovered.len(),
            ui.keys.hint(KeyAction::Dequeue)
        )
    };
    let mut status = notice.to_owned();
    if ui.session_io.has_command_read() && !ui.session_io.blocked {
        let pending = if ui.session_io.blocks_input() {
            "Preparing local command · prompts wait"
        } else {
            "Reading local state…"
        };
        status = if status.is_empty() {
            pending.into()
        } else {
            format!("{pending} · {status}")
        };
    }
    if ui.session_io.blocked {
        let refresh = ui.session_io.refresh_error.as_ref().map_or_else(
            || "Session refresh required · prompts blocked".to_owned(),
            |error| format!("/session retries · prompts blocked: {error}"),
        );
        status = if status.is_empty() {
            refresh
        } else {
            format!("{refresh} · {status}")
        };
    }
    if ui.question_owns_input() && !ui.question_visible() {
        let hint = QuestionModal::collapsed_hint(&ui.keys);
        if status.is_empty() {
            status = hint;
        } else {
            status.push_str(" · ");
            status.push_str(&hint);
        }
    }
    let detail = format!("{attachment}{recovery}");
    if !detail.is_empty() {
        let detail_width = detail.width();
        let last_row = status.rsplit('\n').next().unwrap_or_default();
        if status.is_empty() {
            status.push_str(detail.trim_start_matches(" · "));
        } else if last_row.width() + detail_width > width {
            status.push('\n');
            status.push_str(detail.trim_start_matches(" · "));
        } else {
            status.push_str(&detail);
        }
    }
    if ui.clipboard_cancel_target().is_some() {
        let controls = format!("{} cancels paste", ui.keys.hint(KeyAction::Interrupt));
        return Some(if status.is_empty() {
            controls
        } else {
            format!("{controls} · {status}")
        });
    }
    (!status.is_empty()).then_some(status)
}

fn visible_status(
    ui: &Frontend,
    operation: Option<ActiveOperation>,
    width: usize,
) -> Option<String> {
    let feedback = status_feedback(ui, width);
    if ui.gestures.prompt().is_some() || ui.clipboard_cancel_target().is_some() {
        return feedback;
    }
    let status = feedback.unwrap_or_default();
    if let Some(operation) = operation {
        let label = operation.label();
        return Some(if operation.is_cancelled() {
            if status.is_empty() {
                label.to_owned()
            } else {
                format!("{label} · {status}")
            }
        } else if status.is_empty() {
            let controls = operation.controls(ui);
            format!("{controls} · {label}")
        } else {
            format!("{} stops · {label} · {status}", ui.stop_hint())
        });
    }
    (!status.is_empty()).then_some(status)
}

fn draw_history_fullscreen(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    (width, height): (u16, u16),
) -> Result<bool> {
    let width = width.max(1) as usize;
    let history = ui.history_view.as_mut().expect("history viewport active");
    let height = height.max(1);
    let finding = history.is_finding();
    let body = height - 1 - u16::from(finding && height > 1);
    let (title, output_detail, close_keys) = if history.is_expanded_tools() {
        (
            "Expanded transcript",
            crate::tool_output::OutputDetail::Expanded,
            [KeyAction::ExpandTools, KeyAction::Cancel],
        )
    } else {
        (
            "Transcript",
            ui.output_detail,
            [KeyAction::Cancel, KeyAction::Transcript],
        )
    };
    let options = crate::tool_output::RenderOptions::new(
        output_detail,
        ui.themes.theme(),
        ui.thinking_visibility,
        &ui.cwd,
    );
    history.scan(width, &options);
    let mut rows = history.page.as_ref().map_or_else(Vec::new, |page| {
        history.presenter.window(
            page,
            &mut history.view,
            (width, body as usize),
            false,
            false,
            &options,
        )
    });
    rows.resize_with(body as usize, Line::default);
    let close = close_keys
        .into_iter()
        .find_map(|action| ui.keys.bound_hint(action))
        .map_or_else(String::new, |key| format!(" · {key} close"));
    let inspect = ui
        .keys
        .bound_hint(KeyAction::InspectOutput)
        .map_or_else(String::new, |key| format!(" · {key} inspect"));
    let question = if ui.question.is_some() {
        " · question pending"
    } else {
        ""
    };
    let style = ui
        .themes
        .theme()
        .style(crate::presentation_style::Role::Secondary);
    let cursor = if let Some(((query, caret), status)) = history.find_frame() {
        let input = crate::terminal_input::input_window(query, caret, width, 1);
        rows.extend(input.lines.into_iter().map(Line::raw));
        if height > 1 {
            let earlier = ui.keys.hint(KeyAction::PageUp);
            let later = ui.keys.hint(KeyAction::PageDown);
            rows.push(Line::styled(fit_line(
                &format!("Find committed page · {status}{question} · {earlier}/{later} pages{inspect}"), width), style));
        }
        Some((body as usize, input.cursor_col as u16))
    } else {
        let find = ui
            .keys
            .bound_hint(KeyAction::TranscriptFind)
            .map_or_else(String::new, |key| format!(" · {key} find"));
        rows.push(Line::styled(
            fit_line(
                &format!(
                    "{title}{close}{question}{inspect}{}{find}",
                    history.status()
                ),
                width,
            ),
            style,
        ));
        None
    };
    let painted = terminal
        .paint_fullscreen(screen, |screen, out| {
            screen.draw_fullscreen(out, &rows, cursor)
        })?
        .is_some();
    if painted {
        history.page_rows = body.saturating_sub(1);
    }
    Ok(painted)
}

fn draw_chat_fullscreen(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    model: Option<&ModelRef>,
    queued: &[ion_app::QueuedInput],
    (width, height): (u16, u16),
) -> Result<bool> {
    let width = width.max(1) as usize;
    let height = height.max(1) as usize;
    let dock = dock::Dock::prepare(ui, operation, model, queued, width, height);
    let content = ui.presenter.window(
        &ui.conversation,
        &mut ui.view,
        (width, dock.body_rows),
        false,
        operation.is_some(),
        &crate::tool_output::RenderOptions::new(
            ui.output_detail,
            ui.themes.theme(),
            ui.thinking_visibility,
            &ui.cwd,
        ),
    );
    let mut rows = vec![Line::default(); height];
    let padding = dock.body_rows.saturating_sub(content.len());
    for (index, row) in content.into_iter().enumerate() {
        rows[padding + index] = row;
    }
    let cursor = dock.cursor.map(|(row, col)| (dock.body_rows + row, col));
    for (index, row) in dock.rows.into_iter().enumerate() {
        rows[dock.body_rows + index] = row;
    }
    let selection_frame = (ui.input_target() == interaction::InputTarget::Composer).then(|| {
        text_selection::Frame::new(
            (width as u16, height as u16),
            padding,
            &rows[padding..dock.body_rows],
            ui.conversation.revision(),
        )
    });
    if let Some(frame) = &selection_frame {
        ui.text_selection.prepare(frame, &mut rows);
    }

    let Some(receipt) = terminal.paint_fullscreen(screen, |screen, out| {
        screen.draw_fullscreen(out, &rows, cursor)
    })?
    else {
        ui.text_selection.invalidate();
        return Ok(false);
    };
    if let Some(frame) = selection_frame {
        ui.text_selection.publish(frame);
    }
    dock.paint.observe(ui, receipt);
    Ok(true)
}

async fn copy_visible_selection(
    ui: &mut Frontend,
    terminal: &mut TerminalSession,
    text: &str,
    notify: bool,
) -> Result<()> {
    match crate::clipboard::copy(text, terminal).await {
        Ok(outcome) if notify => {
            ui.status = match outcome {
                crate::clipboard::CopyOutcome::Copied => "Copied selection",
                crate::clipboard::CopyOutcome::RequestedFromTerminal => {
                    "Terminal clipboard requested"
                }
            }
            .into();
        }
        Ok(_) => {}
        Err(error) => ui.status = crate::clipboard::failure_status(error)?,
    }
    Ok(())
}

async fn apply_question_action(
    ui: &mut Frontend,
    responder: Option<&QuestionResponder>,
    action: QuestionAction,
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    interrupt: &mut tokio::signal::unix::Signal,
) -> Result<()> {
    match action {
        QuestionAction::None => {}
        QuestionAction::Scroll { up } => {
            ui.view.scroll(if up { -10 } else { 10 });
        }
        QuestionAction::Edit {
            request,
            index,
            text,
        } => {
            let edited = edit_text_in_terminal(
                terminal,
                screen,
                interrupt,
                &ui.termination,
                &ui.cwd,
                &text,
                ion_app::MAX_ANSWER_BYTES,
            )
            .await?;
            // Core work runs independently. The question may have expired while
            // the native editor owned the terminal; never reuse its old lease.
            ui.sync_question(responder);
            if let Some(question) = &mut ui.question {
                question.finish_external_edit(request, index, edited);
            }
        }
        QuestionAction::Answer(request, answers) => {
            let Some(responder) = responder else {
                ui.question = None;
                ui.status = "Question responder is unavailable".into();
                return Ok(());
            };
            match responder.answer(request, answers) {
                Ok(()) => {
                    ui.question = None;
                    ui.status.clear();
                }
                Err(error) => {
                    if let Some(question) = &mut ui.question {
                        question.set_status(format!("Answer was not accepted: {error}"));
                    }
                }
            }
        }
        QuestionAction::Cancel(request) => {
            let Some(responder) = responder else {
                ui.question = None;
                ui.status = "Question responder is unavailable".into();
                return Ok(());
            };
            match responder.cancel(request) {
                Ok(()) => {
                    ui.question = None;
                    ui.status = "Question cancelled".into();
                }
                Err(error) => {
                    if let Some(question) = &mut ui.question {
                        question.set_status(format!("Question was not cancelled: {error}"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn notice_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    push_wrapped(&mut rows, text, width);
    rows.into_iter().map(Line::raw).collect()
}

#[cfg(test)]
fn painted_dock_rows(
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    width: u16,
    height: u16,
) -> (Vec<Line<'static>>, Option<(usize, u16)>) {
    let dock = dock::Dock::prepare(
        ui,
        operation,
        None,
        &[],
        usize::from(width.max(1)),
        usize::from(height.max(1)),
    );
    dock.paint.observe_simulated(
        ui,
        (width.max(1), height.max(1)),
        ui.mode == TuiMode::Fullscreen,
    );
    (dock.rows, dock.cursor)
}
#[cfg(test)]
mod interaction_tests;
#[cfg(test)]
mod keybinding_tests;
#[cfg(test)]
mod presentation_tests;

#[cfg(test)]
pub(crate) fn measured_window_fixture(
    items: &[TranscriptItem],
    width: usize,
    budget: usize,
    options: &crate::tool_output::RenderOptions<'_>,
) -> Vec<Line<'static>> {
    let conversation = conversation::fixtures::document(ion_core::TranscriptProjection {
        items: items.to_vec(),
    });
    block_presenter::BlockPresenter::default().window(
        &conversation,
        &mut block_presenter::ConversationView::default(),
        (width, budget),
        false,
        true,
        options,
    )
}
#[cfg(test)]
mod tests;
