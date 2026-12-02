//! Command origin, lexical identity and terminal-only dispatch.
//!
//! Editor commands own their exact source; shortcuts leave the editor untouched.
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use ion_app::{ModelCycleDirection, SessionControl};
use ion_terminal::{Screen, TerminalSession};

use super::{
    Builtin, EditorDraft, Frontend, Picker, ProgramStatusState, TuiMode, context_report,
    edit_text_in_terminal, evidence,
    interaction::{editor_delivery, submit_editor},
    login_in_terminal, navigation, tasks,
};
use ion_app::attachments::AttachmentSource;

/// Completion spells quoted paths as JSON, not shell words. An unquoted tail
/// remains one literal path, including spaces; only its home prefix is expanded.
pub(super) fn file_path(args: &str, cwd: &Path, home: Option<&Path>) -> Result<PathBuf> {
    let path = if args.starts_with('"') {
        Cow::Owned(serde_json::from_str::<String>(args).context("invalid JSON-quoted path")?)
    } else {
        Cow::Borrowed(args)
    };
    anyhow::ensure!(!path.is_empty(), "path must not be empty");
    let path = ion_app::expand_home_path(Path::new(path.as_ref()), home)
        .context("cannot expand file path")?;
    Ok(cwd.join(path))
}

pub(super) enum CommandInput {
    Editor(EditorDraft),
    Shortcut(Builtin),
    CycleModel(ModelCycleDirection),
    CycleReasoning,
}

#[derive(Debug, PartialEq, Eq)]
enum CommandKind<'a> {
    Builtin(Builtin),
    CycleModel(ModelCycleDirection),
    CycleReasoning,
    UserCommand(&'a str),
}

struct ParsedCommand<'a> {
    kind: Option<CommandKind<'a>>,
    args: &'a str,
}

impl CommandInput {
    fn parsed(&self) -> ParsedCommand<'_> {
        match self {
            Self::Shortcut(builtin) => ParsedCommand {
                kind: Some(CommandKind::Builtin(*builtin)),
                args: "",
            },
            Self::CycleModel(direction) => ParsedCommand {
                kind: Some(CommandKind::CycleModel(*direction)),
                args: "",
            },
            Self::CycleReasoning => ParsedCommand {
                kind: Some(CommandKind::CycleReasoning),
                args: "",
            },
            Self::Editor(source) => {
                let syntax = source.literal.trim();
                let (name, args) = syntax
                    .split_once(char::is_whitespace)
                    .unwrap_or((syntax, ""));
                let kind = Builtin::parse(name)
                    .map(CommandKind::Builtin)
                    .or_else(|| name.strip_prefix("/command:").map(CommandKind::UserCommand));
                ParsedCommand {
                    kind,
                    args: args.trim(),
                }
            }
        }
    }

    fn into_editor(self) -> Option<EditorDraft> {
        match self {
            Self::Editor(source) => Some(source),
            Self::Shortcut(_) | Self::CycleModel(_) | Self::CycleReasoning => None,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "dispatch borrows both application control and native terminal custody"
)]
pub(super) async fn dispatch_command(
    runtime: &mut SessionControl<EditorDraft>,
    services: &std::sync::Arc<ion_app::Host>,
    ui: &mut Frontend,
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    program: &mut ProgramStatusState,
    interrupt: &mut tokio::signal::unix::Signal,
    input: CommandInput,
) -> Result<()> {
    ui.reconcile_recovery(runtime.session().id())?;
    let ParsedCommand { kind, args } = input.parsed();
    let Some(kind) = kind else {
        // Only recognized commands consume slash input. Host owns resource
        // expansion; every other literal uses ordinary prompt admission.
        let delivery = editor_delivery(runtime, super::interaction::EditorIntent::Submit);
        submit_editor(
            runtime,
            ui,
            delivery,
            input.into_editor().expect("prompt originates in editor"),
        );
        return Ok(());
    };
    if ui.clipboard_pending()
        && !matches!(
            kind,
            CommandKind::Builtin(
                Builtin::Help
                    | Builtin::Tui
                    | Builtin::Settings
                    | Builtin::Copy
                    | Builtin::Tasks
                    | Builtin::Recovery
            )
        )
    {
        if let Some(source) = input.into_editor() {
            ui.restore_editor(source);
        }
        ui.status = format!(
            "Wait for clipboard paste or cancel it with {}",
            ui.keys.hint(crate::keybindings::KeyAction::Interrupt)
        );
        return Ok(());
    }
    if ui.session_io.command_slot_occupied()
        && !(kind == CommandKind::Builtin(Builtin::Editor) && !ui.session_io.has_pending_effect())
        && !matches!(
            kind,
            CommandKind::Builtin(Builtin::Help | Builtin::Tui | Builtin::Tasks)
        )
    {
        if let Some(source) = input.into_editor() {
            ui.restore_editor(source);
        }
        ui.status = "Wait for Session inspection or binding; interrupt remains available".into();
        return Ok(());
    }
    if ui.session_io.blocks_input()
        && matches!(
            kind,
            CommandKind::UserCommand(_) | CommandKind::Builtin(Builtin::Compact)
        )
    {
        if let Some(source) = input.into_editor() {
            ui.restore_editor(source);
        }
        ui.status = "Command retained; not started".into();
        return Ok(());
    }
    // Modal external I/O cannot monopolize foreground controls while work runs.
    // Host itself enforces drained replacement for model/session operations.
    if runtime.is_busy()
        && (matches!(
            kind,
            CommandKind::Builtin(Builtin::Login | Builtin::Logout | Builtin::Editor)
        ) || (kind == CommandKind::Builtin(Builtin::Name) && !args.is_empty()))
    {
        if let Some(source) = input.into_editor() {
            ui.restore_editor(source);
        }
        ui.status = "This action is available after the operation".into();
        return Ok(());
    }
    match kind {
        CommandKind::CycleReasoning => {
            if let Err(error) = super::configuration::cycle_reasoning(runtime, ui) {
                ui.status = format!("{error:#}");
            }
        }
        CommandKind::CycleModel(direction) => {
            if let Err(error) = super::configuration::select_model(
                runtime,
                ui,
                services.clone(),
                super::configuration::ModelRequest::Cycle(direction),
            ) {
                ui.status = format!("{error:#}");
            }
        }
        CommandKind::Builtin(Builtin::Login) if !args.is_empty() => {
            match login_in_terminal(terminal, screen, services.credentials(), args, program, ui)
                .await?
            {
                Ok(()) => ui.status = "Credential saved".into(),
                // Credential entry is modal, never a recoverable model prompt.
                Err(error) => ui.status = format!("{error:#}"),
            }
        }
        CommandKind::Builtin(Builtin::Model) if !args.is_empty() => {
            let result = super::configuration::select_model(
                runtime,
                ui,
                services.clone(),
                super::configuration::ModelRequest::Pattern(args.to_owned()),
            );
            let source = input.into_editor();
            match result {
                Ok(()) => ui.session_io.retain_source(source),
                Err(error) => {
                    if let Some(source) = source {
                        ui.restore_editor(source);
                    }
                    ui.status = format!("{error:#}");
                }
            }
        }
        CommandKind::Builtin(Builtin::Mcp) => {
            let args = args.to_owned();
            let source = input
                .into_editor()
                .unwrap_or_else(|| EditorDraft::at_end("/mcp".into()));
            super::mcp::command(runtime, ui, &args, source);
        }
        CommandKind::Builtin(Builtin::Compact) => {
            let instructions = (!args.is_empty()).then(|| args.to_owned());
            let source = input
                .into_editor()
                .unwrap_or_else(|| EditorDraft::at_end("/compact".into()));
            match runtime.compact(instructions, source) {
                Ok(_) => ui.status.clear(),
                Err((source, error)) => {
                    ui.restore_editor(source);
                    ui.status = format!("Compaction was not started: {error:#}");
                }
            }
        }
        CommandKind::Builtin(Builtin::Copy) if args.is_empty() => {
            if ui.mode == TuiMode::Fullscreen
                && ui.input_target() == super::interaction::InputTarget::Composer
                && let Some(text) = ui.text_selection.selected_text()
            {
                return super::copy_visible_selection(ui, terminal, &text, true).await;
            }
            let reader = runtime.session().reader()?;
            let result = ui.session_io.start(runtime.session(), async move {
                Ok(super::session_io::ReadOutput::Copy(
                    reader
                        .last_completed_answer()
                        .await?
                        .context("no completed assistant answer to copy")?,
                ))
            });
            match result {
                Ok(()) => ui.session_io.retain_source(input.into_editor()),
                Err(error) => {
                    if let Some(source) = input.into_editor() {
                        ui.restore_editor(source);
                    }
                    ui.status = format!("Copy failed: {error:#}");
                }
            }
        }
        CommandKind::Builtin(Builtin::Attach) => {
            match super::attach::run(runtime, terminal, screen, args).await {
                Ok(Some(status)) => ui.status = status,
                Ok(None) => ui.status.clear(),
                Err(error) => ui.status = format!("Attachment failed: {error:#}"),
            }
        }
        CommandKind::Builtin(Builtin::Editor) if args.is_empty() => {
            ui.editor.completion.clear();
            match edit_text_in_terminal(
                terminal,
                screen,
                interrupt,
                &ui.termination,
                &ui.cwd,
                &ui.editor.draft,
                super::MAX_DRAFT,
            )
            .await?
            {
                Ok(text) => {
                    ui.replace_draft_atomic(text);
                    ui.status = "Draft returned from editor".into();
                }
                Err(error) => {
                    if let Some(source) = input.into_editor() {
                        ui.restore_editor(source);
                    }
                    ui.status = format!("Editor failed: {error:#}; original draft retained");
                }
            }
        }
        CommandKind::UserCommand(name) => {
            let argv = match ion_app::parse_command_args(args) {
                Ok(argv) => argv,
                Err(error) => {
                    ui.restore_editor(
                        input
                            .into_editor()
                            .expect("user command originates in editor"),
                    );
                    ui.status = format!("Command was not started: {error:#}");
                    return Ok(());
                }
            };
            // Host retains the original draft independently of the command identity.
            let name = name.to_owned();
            let draft = input
                .into_editor()
                .expect("user command originates in editor");
            match runtime.command(&name, &argv, draft) {
                Ok(_) => ui.status.clear(),
                Err((draft, error)) => {
                    ui.restore_editor(draft);
                    ui.status = format!("Command was not started: {error:#}");
                }
            }
        }
        CommandKind::Builtin(builtin) => {
            match handle_builtin(runtime, services, ui, builtin, args) {
                Ok(()) => {
                    if matches!(
                        builtin,
                        Builtin::Reasoning
                            | Builtin::Reload
                            | Builtin::Session
                            | Builtin::Export
                            | Builtin::Recovery
                            | Builtin::New
                            | Builtin::Clone
                            | Builtin::Tree
                            | Builtin::Fork
                            | Builtin::ForkAfter
                            | Builtin::Resume
                            | Builtin::Name
                            | Builtin::Model
                            | Builtin::ScopedModels
                            | Builtin::Login
                            | Builtin::Logout
                    ) {
                        ui.session_io.retain_source(input.into_editor());
                    }
                }
                Err(error) => {
                    if let Some(source) = input.into_editor() {
                        ui.restore_editor(source);
                    }
                    ui.status = format!("{error:#}");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn handle_builtin(
    runtime: &mut SessionControl<EditorDraft>,
    services: &std::sync::Arc<ion_app::Host>,
    ui: &mut Frontend,
    builtin: Builtin,
    args: &str,
) -> Result<()> {
    match builtin {
        Builtin::Help => {
            let help = if args.is_empty() {
                Builtin::help(&ui.keys)
            } else {
                Builtin::help_for(args, &ui.keys)
                    .context("unknown help topic; use /help or type / to discover commands")?
            };
            ui.print(help);
        }
        Builtin::Settings => {
            if let Some(policy) = args.strip_prefix("completion ") {
                let policy = policy.parse().map_err(anyhow::Error::msg)?;
                runtime.set_completion_delivery(policy)?;
                ui.status = format!(
                    "Managed-work completion: {policy} · prior grants revoked; reports remain inspectable"
                );
            } else {
                ui.output_settings(args, runtime.completion_delivery())?;
            }
        }
        Builtin::Reasoning => {
            if args.is_empty() {
                let reader = runtime.session().reader()?;
                let agent = runtime.agent().clone();
                let services = services.clone();
                ui.session_io.start(runtime.session(), async move {
                    let current = reader.status().await?.reasoning;
                    let default = tokio::task::spawn_blocking(move || {
                        services.models().saved_default_reasoning()
                    })
                    .await
                    .context("read saved generation effort")??;
                    Ok(super::session_io::ReadOutput::Picker(Box::new(
                        Picker::reasoning_for(&agent, current, default)?,
                    )))
                })?;
            } else {
                let reasoning = args
                    .parse::<ion_ai::Reasoning>()
                    .map_err(anyhow::Error::msg)?;
                super::session_io::start_binding(
                    runtime,
                    ui,
                    ion_app::BindingChange::SelectReasoning(reasoning),
                    None,
                )?;
            }
        }
        Builtin::Tui => match args {
            "" => ui.print(format!(
                "TUI mode: {}. Use /tui inline or /tui fullscreen",
                ui.mode.label()
            )),
            "inline" | "regular" => {
                let warning = ui.set_tui_mode(TuiMode::Inline)?;
                ui.status = match warning {
                    Some(warning) => {
                        format!("Inline TUI · {warning}; crash durability uncertain")
                    }
                    None => "Inline TUI · native terminal scrollback".into(),
                };
            }
            "fullscreen" => {
                let warning = ui.set_tui_mode(TuiMode::Fullscreen)?;
                ui.status = match warning {
                    Some(warning) => {
                        format!("Fullscreen TUI · {warning}; crash durability uncertain")
                    }
                    None => format!(
                        "Fullscreen TUI · {} / {} or mouse wheel scrolls",
                        ui.keys.label(crate::keybindings::KeyAction::PageUp),
                        ui.keys.label(crate::keybindings::KeyAction::PageDown)
                    ),
                };
            }
            _ => anyhow::bail!("use /tui inline or /tui fullscreen"),
        },
        Builtin::Find => {
            anyhow::ensure!(args.is_empty(), "use /find");
            ui.open_find();
        }
        Builtin::File => {
            anyhow::ensure!(!args.is_empty(), "use /file PATH");
            let home = std::env::var_os("HOME").map(PathBuf::from);
            ui.attach(AttachmentSource::File(file_path(
                args,
                &ui.cwd,
                home.as_deref(),
            )?));
        }
        Builtin::Attachments => {
            anyhow::ensure!(args.is_empty(), "use /attachments");
            ui.open_attachments();
        }
        Builtin::Skills => ui.print(super::resource_commands::skills(
            runtime.resources(),
            &ui.cwd,
        )),
        Builtin::Prompts => ui.print(super::resource_commands::prompts(
            runtime.resources(),
            &ui.cwd,
        )),
        Builtin::Reload => {
            anyhow::ensure!(
                !ui.theme_io.has_action(),
                "Wait for the requested theme operation to finish"
            );
            ui.dismiss_theme_picker();
            let root = services.config_root().to_owned();
            let themes = ui.themes.clone();
            let io = runtime.session().io()?;
            ui.session_io
                .start_presentation_reload(runtime.session(), async move {
                    let presentation = io
                        .run(move |_| {
                            Ok((|| -> Result<_> {
                                Ok(super::session_io::Presentation {
                                    keys: crate::keybindings::KeyBindings::load(&root)?,
                                    themes: themes.reloaded()?,
                                    footer: super::orientation::Footer::load(&root)?,
                                })
                            })())
                        })
                        .await??;
                    Ok(super::session_io::ReadOutput::Reload(Box::new(
                        presentation,
                    )))
                })?;
        }
        Builtin::Session => {
            let io = runtime.session().io()?;
            let path = runtime
                .session()
                .file_path()
                .ok()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("{} (in memory)", runtime.session_id()));
            let agent = runtime.agent().clone();
            let instructions = runtime.instructions().to_owned();
            ui.session_io.start(runtime.session(), async move {
                let (usage, report) = io
                    .run(move |session| agent.session_report(session, &instructions))
                    .await?;
                let summary = usage.compacted_through.map_or_else(String::new, |through| {
                    format!(" · summary through {through}")
                });
                Ok(super::session_io::ReadOutput::SessionInfo(format!(
                    "Session {} · {} turn(s) · {}{}\n{}\n{}",
                    path,
                    usage.turns,
                    usage.name.as_deref().unwrap_or("unnamed"),
                    summary,
                    context_report(&report),
                    crate::session_usage::render(&usage.usage),
                )))
            })?;
        }
        Builtin::Recovery => super::recovery::command(runtime, ui, args)?,
        Builtin::Export => {
            let requested = if args.is_empty() {
                format!("ion-session-{}.html", uuid::Uuid::now_v7())
            } else {
                args.to_owned()
            };
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let target = file_path(&requested, &ui.cwd, home.as_deref())?;
            let io = runtime.session().io()?;
            ui.session_io
                .start_file_write(runtime.session(), async move {
                    Ok(io
                        .run(move |session| {
                            let view = session.view()?;
                            Ok(crate::transcript::save_new(&view, &target)
                                .map(|()| super::session_io::ReadOutput::Exported(target)))
                        })
                        .await??)
                })?;
        }
        Builtin::New => {
            super::session_io::start_binding(
                runtime,
                ui,
                ion_app::BindingChange::NewSession,
                None,
            )?;
        }
        Builtin::Clone => {
            super::session_io::start_binding(
                runtime,
                ui,
                ion_app::BindingChange::CloneSession,
                None,
            )?;
        }
        Builtin::Tree => navigation::tree(runtime, ui, args)?,
        Builtin::Fork => navigation::fork(runtime, ui, args)?,
        Builtin::ForkAfter => navigation::fork_after(runtime, ui, args)?,
        Builtin::Resume => navigation::resume(runtime, ui, args)?,
        Builtin::Name => {
            if args.is_empty() {
                let reader = runtime.session().reader()?;
                ui.session_io.start(runtime.session(), async move {
                    let name = reader.status().await?.name;
                    Ok(super::session_io::ReadOutput::Notice(
                        name.unwrap_or_else(|| "Session has no name".into()),
                    ))
                })?;
            } else {
                super::session_io::start_binding(
                    runtime,
                    ui,
                    ion_app::BindingChange::SetName(Some(args.to_owned())),
                    None,
                )?;
            }
        }
        Builtin::Model if args.is_empty() => {
            let services = services.clone();
            let current = runtime.agent().model().clone();
            let io = runtime.session().io()?;
            ui.session_io.start(runtime.session(), async move {
                let choices = io
                    .run(move |_| Ok(services.models().selection_choices(services.credentials())))
                    .await??;
                Ok(super::session_io::ReadOutput::Models { choices, current })
            })?;
        }
        Builtin::ScopedModels if args.is_empty() => {
            let services = services.clone();
            let io = runtime.session().io()?;
            ui.session_io.start(runtime.session(), async move {
                let choices = io
                    .run(move |_| Ok(services.models().scope_choices(services.credentials())))
                    .await??;
                Ok(super::session_io::ReadOutput::ModelScope(choices))
            })?;
        }
        Builtin::Login if args.is_empty() => {
            let services = services.clone();
            let io = runtime.session().io()?;
            ui.session_io.start(runtime.session(), async move {
                Ok(super::session_io::ReadOutput::Picker(Box::new(
                    io.run(move |_| Ok(Picker::providers(&services))).await??,
                )))
            })?;
        }
        Builtin::Logout if args.is_empty() => {
            ui.pickers
                .account(services.clone(), super::plan::PlanRequest::LogoutAccounts);
        }
        Builtin::Logout => {
            super::configuration::remove_saved_key(runtime, ui, services.clone(), args.to_owned())?;
        }
        Builtin::Mcp => anyhow::bail!("use /mcp [reconnect [SERVER]]"),
        Builtin::Tasks => {
            let owner = runtime
                .background()
                .context("application has no background owner")?;
            tasks::command(ui, &owner, args)?;
        }
        Builtin::Commands => {
            if !args.is_empty() {
                anyhow::bail!("use /commands");
            }
            let catalog = runtime.commands();
            let mut lines = Vec::new();
            for command in catalog.iter() {
                lines.push(format!(
                    "/command:{} — {} · {}",
                    command.name, command.description, command.origin
                ));
            }
            for diagnostic in catalog.diagnostics() {
                lines.push(format!("[commands: {diagnostic}]"));
            }
            ui.print(if lines.is_empty() {
                "No enabled user commands. Configure commands.json or a trusted project .ion/commands.json".into()
            } else {
                lines.join("\n")
            });
        }
        Builtin::Tools if args.is_empty() => evidence::list(runtime, ui, None)?,
        Builtin::Tools if args.starts_with("output ") => {
            let query = args["output ".len()..].trim();
            anyhow::ensure!(!query.is_empty(), "use /tools output TEXT");
            evidence::list(runtime, ui, Some(query.to_owned()))?;
        }
        Builtin::Tools => {
            anyhow::ensure!(
                args == "unavailable",
                "use /tools [output TEXT|unavailable]"
            );
            let catalog = runtime.agent().session_tool_catalog(runtime.session());
            let mut notices = catalog.unavailable().peekable();
            if notices.peek().is_none() {
                ui.status = "No unavailable tool registrations".into();
            } else {
                for (name, reason) in notices {
                    ui.print(format!("Unavailable tool {name}: {reason}"));
                }
            }
        }
        Builtin::Tool => {
            let selection = match args {
                "all" => evidence::Select::Conversation,
                "" => evidence::Select::Latest,
                number => {
                    evidence::Select::Number(number.parse::<usize>().context("use /tool [N|all]")?)
                }
            };
            evidence::open(runtime, ui, selection)?;
        }
        kind => anyhow::bail!("use {}", kind.usage()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_path_decodes_completion_spelling_and_resolves_home() {
        let cwd = Path::new("/workspace");
        let home = Path::new("/home/user");
        for name in [
            "screen shots/café 🦀.png",
            "quote\" and slash\\.png",
            "line\n tab\t.png",
        ] {
            let raw = format!("~/{name}");
            let quoted = serde_json::to_string(&raw).unwrap();
            assert_eq!(
                file_path(&quoted, cwd, Some(home)).unwrap(),
                home.join(name)
            );
            assert_eq!(file_path(&raw, cwd, Some(home)).unwrap(), home.join(name));
        }
        for literal in [
            "./~/shot.png",
            "~someone/shot.png",
            "$HOME/shot.png",
            "@~/shot.png",
            "two pictures.png",
        ] {
            assert_eq!(
                file_path(literal, cwd, Some(home)).unwrap(),
                cwd.join(literal)
            );
        }
        assert_eq!(file_path("~", cwd, Some(home)).unwrap(), home);
    }

    #[test]
    fn file_path_rejects_invalid_quotes_and_home_without_fallback() {
        let cwd = Path::new("/workspace");
        for invalid in [
            "",
            "\"\"",
            "\"unclosed",
            "\"one.png\" \"two.png\"",
            "\"bad\\q.png\"",
        ] {
            assert!(
                file_path(invalid, cwd, Some(Path::new("/home/user"))).is_err(),
                "{invalid:?}"
            );
        }
        for home in [None, Some(Path::new("")), Some(Path::new("relative"))] {
            assert!(file_path("~/shot.png", cwd, home).is_err());
            assert_eq!(
                file_path("shot.png", cwd, home).unwrap(),
                cwd.join("shot.png")
            );
            assert_eq!(
                file_path("/shots/one.png", cwd, home).unwrap(),
                Path::new("/shots/one.png")
            );
        }
    }
}
