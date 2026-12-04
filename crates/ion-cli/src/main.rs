//! Local CLI and terminal host for the same coding Agent and Session.
use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use ion_ai::{Content, Message};
use ion_app::{Application, ChatGptPlan, CodingModel, Host, Resources, SavedSelection};
use ion_core::{ForkPoint, Session};

mod agent_events;
mod chatgpt;
mod cli;
mod clipboard;
mod clipboard_reader;
mod display_text;
mod doctor;
mod edit_diff;
mod external_editor;
mod headless;
mod inspection;
mod keybindings;
mod markdown;
mod mcp_cli;
mod model_auth;
mod presentation_style;
mod publication;
mod rpc;
mod session_usage;
mod stdio;
mod terminal_client;
mod terminal_commands;
mod terminal_completion;
mod terminal_input;
mod termination;
mod themes;
mod tool_output;
mod transcript;
mod transcript_detail;
mod transcript_render;

use cli::{Action, CommandsAction, Invocation};

fn configured_cwd(cwd: Option<PathBuf>) -> Result<PathBuf> {
    let path = cwd.unwrap_or(std::env::current_dir()?);
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve working directory {}", path.display()))?;
    ensure!(path.is_dir(), "working directory is not a directory");
    Ok(path)
}

#[tokio::main]
async fn main() {
    let result = match cli::parse() {
        Ok(invocation) => run_cli(invocation).await,
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        // Reporting to a broken stderr must not replace the original failure
        // with a printing panic after controlled cleanup has completed.
        // Errors can quote repository metadata before trust is granted.
        let diagnostic = display_text::diagnostic(&format!("{error:#}"));
        let _ = writeln!(io::stderr().lock(), "ion: {diagnostic}");
        std::process::exit(1);
    }
}

async fn run_cli(cli: Invocation) -> Result<()> {
    if matches!(cli.action, Action::ClipboardRead) {
        return clipboard_reader::write_native();
    }
    let tool_selection = cli.tool_selection;
    if matches!(cli.action, Action::SyntaxLicenses) {
        let mut notices = String::from("# Bundled syntax definitions\n\n");
        for license in two_face::acknowledgement::listing().for_syntaxes() {
            license.write_md(&mut notices);
        }
        return Ok(io::stdout().lock().write_all(notices.as_bytes())?);
    }
    let mut host = Host::from_environment()?;
    let explicit_scope = cli.model_scope.is_some();
    if let Some(patterns) = cli.model_scope {
        host = host.with_model_scope(patterns);
        // Validate an explicit invocation even when --model or a saved Session
        // chooses the initial binding. Invalid preferences must not be ignored.
        host.models().cycle_choices(host.credentials())?;
    }
    if cli.approve_project_resources
        || cli.no_skills
        || !cli.skills.is_empty()
        || cli.no_prompt_templates
        || !cli.prompt_templates.is_empty()
        || cli.system_prompt.is_some()
        || !cli.append_system_prompts.is_empty()
    {
        let cwd = configured_cwd(cli.cwd.clone())?;
        host = host.with_resource_selection(ion_app::ResourceSelection {
            skills: ion_app::ResourcePaths::new(&cwd, !cli.no_skills, cli.skills)?,
            prompt_templates: ion_app::ResourcePaths::new(
                &cwd,
                !cli.no_prompt_templates,
                cli.prompt_templates,
            )?,
            project: cli
                .approve_project_resources
                .then(|| ion_app::ProjectResourceApproval::new(&cwd))
                .transpose()?,
            system_prompts: ion_app::SystemPrompts::resolve(
                &cwd,
                cli.system_prompt,
                cli.append_system_prompts,
            )?,
        });
    }
    let host = Arc::new(host);
    let credentials = host.credentials();
    let models = host.models();
    match cli.action {
        Action::ClipboardRead | Action::SyntaxLicenses => {
            unreachable!("standalone command handled before Host setup")
        }
        Action::Chatgpt { action } => chatgpt::run(&host, action).await,
        Action::Doctor => doctor::run(&host, &configured_cwd(cli.cwd)?),
        Action::Install { source } => {
            change_package(
                &host,
                &configured_cwd(cli.cwd)?,
                &source,
                PackageChange::Install,
            )
            .await
        }
        Action::Update { source } => {
            change_package(
                &host,
                &configured_cwd(cli.cwd)?,
                &source,
                PackageChange::Update,
            )
            .await
        }
        Action::Remove { source } => {
            let packages = ion_app::ResourcePackages::new(host.config_root());
            report_package(
                "Removed ",
                &packages.remove(&configured_cwd(cli.cwd)?, &source)?,
            )
        }
        Action::List => {
            let packages = ion_app::ResourcePackages::new(host.config_root()).list()?;
            if packages.is_empty() {
                return print_stdout(format_args!("No packages installed."));
            }
            for package in packages {
                report_package("", &package)?;
            }
            Ok(())
        }
        Action::Models { query } => {
            let query = query.unwrap_or_default().to_ascii_lowercase();
            for choice in models.choices(credentials)? {
                let model = &choice.selected;
                if !model.provider.contains(&query)
                    && !model.model.to_ascii_lowercase().contains(&query)
                    && !choice.label.to_ascii_lowercase().contains(&query)
                {
                    continue;
                }
                print_stdout(format_args!(
                    "{}/{}\t{}\t{}",
                    metadata_field(&model.provider),
                    metadata_field(&model.model),
                    metadata_field(choice.label),
                    metadata_field(&model_auth::choice_label(&choice))
                ))?;
            }
            Ok(())
        }
        Action::Use {
            provider,
            model,
            endpoint,
            wire,
            api_key_env,
            header_env,
            chat_token_field,
            context_window,
            max_output_tokens,
            images,
        } => {
            let (provider, model) = if endpoint.is_none() {
                let selected = models.resolve_pattern(&model, Some(&provider), credentials)?;
                (selected.provider, selected.model)
            } else {
                (provider, model)
            };
            let saved = SavedSelection {
                provider,
                model,
                endpoint,
                wire,
                api_key_env,
                gateway: ion_app::GatewayOptions {
                    headers: header_env,
                    chat_token_field,
                },
                context_window_tokens: context_window,
                max_output_tokens,
                image_input: images,
            };
            let resolved = models.save_default(&saved)?;
            print_stdout(format_args!(
                "Selected {}/{}",
                metadata_field(&resolved.provider),
                metadata_field(&resolved.model)
            ))?;
            Ok(())
        }
        Action::Login { provider } => {
            ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "API-key login requires a terminal; use an environment variable in headless mode"
            );
            let termination =
                termination::Termination::listen(tokio_util::sync::CancellationToken::new(), None)?;
            let terminated = termination.token();
            let result = async {
                ensure!(!terminated.is_cancelled(), "login interrupted");
                let mut terminal = ion_terminal::TerminalSession::with_requirements(
                    ion_terminal::TerminalRequirements {
                        keyboard_enhancement: false,
                        ..Default::default()
                    },
                )
                .await?;
                // Keep input validation intact: unsafe provider text is rejected
                // by the secret reader, not transformed into a different prompt.
                let prompt = format!("{provider} API key: ");
                let entry = tokio::select! {
                    biased;
                    _ = terminated.cancelled() => Ok(Err(ion_terminal::SecretRejection::Cancelled)),
                    entry = terminal.read_secret(&prompt) => entry,
                };
                let key = match (entry, terminal.restore()) {
                    (entry, Ok(())) => entry?,
                    (Ok(_), Err(error)) => return Err(error.into()),
                    (Err(error), Err(cleanup)) => {
                        return Err(anyhow::Error::new(error)
                            .context(format!("login terminal cleanup also failed: {cleanup}")));
                    }
                }?;
                credentials.save_api_key(&provider, &key)?;
                print_stdout(format_args!(
                    "Saved {} credential.",
                    metadata_field(&provider)
                ))?;
                Ok(())
            }
            .await;
            termination.finish(result).await
        }
        Action::Logout { provider } => {
            credentials.remove(&provider)?;
            print_stdout(format_args!(
                "Removed saved {} credential. Any environment key remains active.",
                metadata_field(&provider)
            ))?;
            Ok(())
        }
        Action::Auth => {
            let mut seen = BTreeSet::new();
            for choice in models.choices(credentials)? {
                let model = &choice.selected;
                if seen.insert(model.provider.clone()) {
                    print_stdout(format_args!(
                        "{}: {}",
                        metadata_field(&model.provider),
                        metadata_field(&model_auth::source(&choice.credential))
                    ))?;
                }
            }
            Ok(())
        }
        Action::Sessions => {
            let cwd = cli.cwd.unwrap_or(std::env::current_dir()?).canonicalize()?;
            let catalog = host.sessions(Some(cwd));
            for session in catalog.list()? {
                print_stdout(format_args!(
                    "{}\t{}\t{} turn(s)\t{}\t{}",
                    session.id,
                    metadata_field(session.name.as_deref().unwrap_or("")),
                    session.turns,
                    session
                        .model
                        .as_ref()
                        .map_or_else(String::new, |model| format!(
                            "{}/{}",
                            metadata_field(&model.provider),
                            metadata_field(&model.model)
                        )),
                    metadata_field(session.preview.as_deref().unwrap_or(""))
                ))?;
            }
            Ok(())
        }
        Action::Resources => {
            let cwd = cli.cwd.unwrap_or(std::env::current_dir()?).canonicalize()?;
            let resources = host.resources(&cwd)?;
            for skill in resources.skills() {
                print_stdout(format_args!(
                    "skill\t{}\t{}\t{}",
                    metadata_field(&skill.name),
                    metadata_field(&skill.description),
                    metadata_field(&skill.path.to_string_lossy())
                ))?;
            }
            for template in resources.templates() {
                print_stdout(format_args!(
                    "prompt\t{}\t{}\t{}",
                    metadata_field(&template.name),
                    metadata_field(&template.description),
                    metadata_field(&template.path.to_string_lossy())
                ))?;
            }
            for diagnostic in resources.diagnostics() {
                print_stderr(format_args!(
                    "[resource: {}: {}]",
                    metadata_field(&diagnostic.path.to_string_lossy()),
                    metadata_field(&diagnostic.message)
                ))?;
            }
            Ok(())
        }
        Action::Commands { action } => {
            let cwd = configured_cwd(cli.cwd.clone())?;
            let commands = ion_app::CommandConfig::with_project(host.config_root(), &cwd)?;
            match action.unwrap_or(CommandsAction::List) {
                CommandsAction::List => {
                    if let Some(path) = commands.project_path().filter(|path| path.is_file()) {
                        print_stderr(format_args!(
                            "[commands project: {}]",
                            metadata_field(&path.to_string_lossy())
                        ))?;
                    }
                    let catalog = commands.list()?;
                    for diagnostic in catalog.diagnostics() {
                        print_stderr(format_args!("[commands: {}]", metadata_field(diagnostic)))?;
                    }
                    for command in catalog.iter() {
                        print_stdout(format_args!(
                            "{}\t{}\t{}",
                            metadata_field(&command.name),
                            metadata_field(&command.description),
                            command.origin
                        ))?;
                    }
                }
                CommandsAction::Trust => {
                    let path = commands.trust_project()?;
                    print_stdout(format_args!(
                        "Trusted project commands manifest {}",
                        metadata_field(&path.to_string_lossy())
                    ))?;
                }
                CommandsAction::Untrust => {
                    commands.untrust_project()?;
                    print_stdout(format_args!("Removed project commands trust"))?;
                }
            }
            Ok(())
        }
        Action::Trust => {
            let cwd = configured_cwd(cli.cwd.clone())?;
            let config = host.mcp_config_for(&cwd)?;
            config.trust_project()?;
            let path = config
                .project_path()
                .context("project MCP configuration path is unavailable")?;
            print_stdout(format_args!(
                "Trusted project MCP configuration {}",
                metadata_field(&path.to_string_lossy())
            ))?;
            Ok(())
        }
        Action::Untrust => {
            let cwd = configured_cwd(cli.cwd.clone())?;
            let config = host.mcp_config_for(&cwd)?;
            config.untrust_project()?;
            print_stdout(format_args!("Removed project MCP trust"))?;
            Ok(())
        }
        Action::Mcp { action } => {
            let cwd = configured_cwd(cli.cwd.clone())?;
            let config = host.mcp_config_for(&cwd)?;
            mcp_cli::run(action, &config)
        }
        action => {
            let interactive_setup = matches!(action, Action::Chat { .. });
            // Pure owners precede startup UI; the same owner later admits all
            // coding work. Passive commands without a picker keep OS defaults.
            let application = matches!(
                action,
                Action::Run { .. } | Action::Chat { .. } | Action::Compact { .. } | Action::Rpc
            )
            .then(|| {
                let application = ion_app::CodingApplication::new(host.clone(), None)
                    .with_code_mode(cli.code_mode);
                if cli.read_only {
                    application.with_read_only_tools()
                } else {
                    application.with_tool_selection(tool_selection)
                }
            });
            let application_owner = application
                .as_ref()
                .and_then(ion_app::CodingApplication::owner);
            let stop = tokio_util::sync::CancellationToken::new();
            let termination = if application.is_some() || cli.resume_session {
                Some(termination::Termination::listen(
                    stop.clone(),
                    application_owner.clone(),
                )?)
            } else {
                None
            };
            let terminated = termination
                .as_ref()
                .map(termination::Termination::token)
                .unwrap_or_default();
            let mut early_retirement = None;
            let result = {
                let early_retirement = &mut early_retirement;
                async move {
            let credentials = host.credentials();
            let models = host.models();
            let keys = if cli.resume_session || interactive_setup {
                keybindings::KeyBindings::load(host.config_root())?
            } else {
                keybindings::KeyBindings::default()
            };
            let themes = if cli.resume_session || interactive_setup {
                themes::Themes::load(host.config_root(), cli.use_theme.as_deref())?
            } else {
                themes::Themes::default()
            };
            let explicit_cwd = cli.cwd.is_some();
            let cwd = cli.cwd.unwrap_or(std::env::current_dir()?).canonicalize()?;
            ensure!(cwd.is_dir(), "working directory is not a directory");
            let catalog = host.sessions(Some(cwd.clone()));
            let (path, requested_id) = if cli.no_session {
                (None, None)
            } else {
            let (path, requested_id) = if cli.resume_session {
                let Some((path, id)) =
                    terminal_client::choose_session(catalog.clone(), &keys, &themes, &terminated).await?
                else {
                    return Ok(());
                };
                (path, Some(id))
            } else if let Some(explicit) = cli.session {
                catalog.resolve_launch(explicit, &stop)?
            } else if cli.continue_session {
                let saved = catalog.latest()?;
                (saved.path, Some(saved.id))
            } else if matches!(
                action,
                Action::Inspect
                    | Action::Usage
                    | Action::Export { .. }
                    | Action::Turns
                    | Action::Compact { .. }
                    | Action::Clone
                    | Action::Fork { .. }
            ) {
                bail!(
                    "use --continue, --resume in a terminal, or --session ID; run `ion sessions` to find one"
                )
            } else {
                (catalog.new_path()?, None)
            };
            (Some(path), requested_id)
            };
            ensure!(!stop.is_cancelled(), "application startup interrupted");
            let saved = requested_id.is_some() || path.as_ref().is_some_and(|path| path.is_file());
            let saved_path = || path.as_deref().context("this command requires a saved Session");
            let check_identity = |actual| -> Result<()> {
                ensure!(requested_id.is_none_or(|wanted| wanted == actual),
                    "saved Session changed since it was selected; reopen the picker or resolve its ID again");
                Ok(())
            };
            let check_cwd = |actual: Option<&std::path::Path>| -> Result<()> {
                ensure!(
                    !explicit_cwd || actual == Some(cwd.as_path()),
                    "--cwd does not match the session's working directory ({})",
                    actual.map_or_else(|| "(none)".into(), |cwd| cwd.display().to_string())
                );
                Ok(())
            };
            match &action {
                Action::Usage => {
                    ensure!(saved, "session does not exist");
                    let (metadata, usage) = Session::inspect_usage(saved_path()?)?;
                    check_identity(metadata.id)?;
                    check_cwd(metadata.cwd.as_deref())?;
                    print_stdout(format_args!(
                        "Session {}\n{}",
                        metadata.id,
                        session_usage::render(&usage)
                    ))?;
                    return Ok(());
                }
                Action::Turns => {
                    ensure!(saved, "session does not exist");
                    let (metadata, turns) = Session::inspect_turns(saved_path()?, preview_input)?;
                    check_identity(metadata.id)?;
                    check_cwd(metadata.cwd.as_deref())?;
                    for turn in turns {
                        print_stdout(format_args!(
                            "{}\t{}\t{}",
                            turn.turn,
                            if turn.ended { "ended" } else { "active" },
                            turn.input
                        ))?;
                    }
                    return Ok(());
                }
                Action::Inspect | Action::Export { .. } => {
                    ensure!(saved, "session does not exist");
                    let view = Session::inspect(saved_path()?)?;
                    check_identity(view.id)?;
                    check_cwd(view.cwd.as_deref())?;
                    if let Action::Export { path: output } = &action {
                        if let Some(output) = output {
                            let target = if output.is_absolute() {
                                output.clone()
                            } else {
                                view.cwd
                                    .as_deref()
                                    .context("relative export path requires a working directory")?
                                    .join(output)
                            };
                            transcript::save_new(&view, &target).with_context(|| {
                                format!("cannot save transcript to {}", target.display())
                            })?;
                            print_stdout(format_args!("{}", target.display()))?;
                        } else {
                            io::stdout().write_all(transcript::render(&view).as_bytes())?;
                        }
                    } else {
                        inspection::write(&view, &mut io::stdout().lock())?;
                    }
                    return Ok(());
                }
                _ => {}
            }

            let passive_candidate = (interactive_setup && cli.image.is_empty()
                && matches!(&action, Action::Chat { input } if input.is_empty()))
                || (matches!(&action, Action::Rpc) && cli.model.is_none() && cli.chatgpt.is_none());
            // Passive reopen and explicit copies can retain the validated
            // writer. Other launches still preflight before trying the lease.
            let acquire_early = passive_candidate || matches!(action, Action::Clone | Action::Fork { .. });
            let metadata = (saved && !acquire_early)
                .then(|| Ok::<_, anyhow::Error>(Session::inspect_metadata(saved_path()?)?)).transpose()?;
            let location = if let Some(metadata) = &metadata {
                Some((metadata.id, metadata.cwd.clone()))
            } else if saved {
                let location = Session::inspect_location(saved_path()?)?;
                Some((location.id, location.cwd))
            } else {
                None
            };
            if let Some((id, actual)) = &location {
                // For an explicit copy, --cwd names the destination. All
                // execution and selected-point forks still require a match.
                if !matches!(action, Action::Clone) {
                    check_cwd(actual.as_deref())?;
                }
                check_identity(*id)?;
            }
            let mut opened = if let Some((id, actual)) = &location && acquire_early {
                let mut acquisition = ion_app::SessionTarget::Open {
                    path: saved_path()?.to_owned(),
                    expected_id: Some(*id),
                }.prepare(actual.clone(), stop.clone());
                let session = acquisition.join().await?;
                *early_retirement = Some(session.retirement());
                Some(session)
            } else {
                None
            };

            if matches!(action, Action::Clone) {
                let source = opened.as_ref().context("session does not exist")?;
                let cloned = if explicit_cwd {
                    source.clone_into_workspace(catalog.new_path()?, &cwd)?
                } else {
                    let target = host.sessions(source.cwd().map(std::path::Path::to_owned)).new_path()?;
                    source.clone_to(target)?
                };
                let id = cloned.id().to_string();
                print_stdout(format_args!("Cloned session as {}", metadata_field(&id)))?;
                return Ok(());
            }
            if let Action::Fork { turn, after } = &action {
                let source = opened.as_ref().context("session does not exist")?;
                let target = host.sessions(source.cwd().map(std::path::Path::to_owned)).new_path()?;
                let fork = source.fork_to(
                    &target,
                    if *after {
                        ForkPoint::AfterTurn(*turn)
                    } else {
                        ForkPoint::BeforeTurn(*turn)
                    },
                )?;
                let id = fork.id().to_string();
                print_stdout(format_args!("Forked session as {}", metadata_field(&id)))?;
                return Ok(());
            }
            if matches!(action, Action::Compact { .. }) {
                ensure!(saved, "session does not exist");
            }
            let session_cwd = match &location {
                Some((_, saved_cwd)) => {
                    let saved_cwd = saved_cwd.as_deref().context("coding requires a working directory")?;
                    ensure!(
                        saved_cwd.is_dir(),
                        "saved working directory is unavailable: {}; if the checkout moved, use `ion --session ID_OR_PATH --cwd NEW_DIR clone`",
                        metadata_field(&saved_cwd.to_string_lossy()),
                    );
                    saved_cwd
                }
                None => cwd.as_path(),
            };
            let previous = match &opened {
                Some(session) => session.model_preference()?,
                None => metadata.and_then(|metadata| metadata.last_model),
            };
            let automatic_model = cli.chatgpt.is_none() && cli.model.is_none();
            let restore_plan = automatic_model
                && previous.as_ref().is_some_and(ChatGptPlan::is_saved_identity);
            let (selected, passive_reopen) = if cli.chatgpt.is_some() || restore_plan {
                if restore_plan && passive_candidate {
                    // The scope guides model selection. It does not replace or
                    // block the exact saved identity when browsing a Session.
                    (CodingModel::ChatGpt(chatgpt::restore_saved(
                        &host, previous.as_ref().context("missing saved ChatGPT model")?,
                    )?), true)
                } else {
                    ensure!(!explicit_scope, "--models does not select ChatGPT plan models; use --chatgpt PROFILE/MODEL");
                    // Catalog discovery may await the account and network. Never
                    // carry a Session writer through that boundary.
                    drop(opened.take());
                    if let Some(receipt) = early_retirement.take() {
                        receipt.join().await?;
                    }
                    (CodingModel::ChatGpt(chatgpt::resolve(&host, cli.chatgpt, previous.as_ref(), &stop).await?), false)
                }
            } else if automatic_model && passive_candidate && let Some(model) = &previous {
                let application = application.as_ref().expect("coding application");
                (application.restore_configured_model(model)?, true)
            } else {
                let selection = match cli.model {
                    Some(pattern) => models.resolve_pattern(&pattern.text, pattern.provider.as_deref(), credentials).map(CodingModel::from),
                    None if previous.is_some() => models.choose(None, previous.clone(), credentials).map(CodingModel::from),
                    None => models.choose_default(credentials),
                };
                // Browsing an already-selected conversation is not model access.
                // Explicit new inputs or a different model retain startup preflight.
                let passive_reopen = passive_candidate
                    && previous.as_ref().is_some_and(|previous| selection.as_ref().is_ok_and(|selected| selected.identity() == *previous));
                let selected = if interactive_setup && !passive_reopen {
                    // Don't hold the writer across a model picker or credential
                    // entry. A saved path must still resolve on later acquisition.
                    drop(opened.take());
                    if let Some(receipt) = early_retirement.take() {
                        receipt.join().await?;
                    }
                    use terminal_client::SetupSelection;
                    let setup = match selection {
                        Ok(CodingModel::Configured(selected)) => SetupSelection::Resolved(selected),
                        Ok(CodingModel::ChatGpt(plan)) => {
                            match plan.validate_access(&stop).await {
                                Ok(()) => SetupSelection::ReadyPlan(plan),
                                Err(error) if !stop.is_cancelled() => SetupSelection::Choose {
                                    save_default: !saved,
                                    notice: Some(format!("Default ChatGPT plan unavailable: {error} · choose another model")),
                                },
                                Err(error) => return Err(error.into()),
                            }
                        }
                        Ok(CodingModel::Unavailable(_)) => bail!("unavailable model cannot start a new Session"),
                        Err(error) if error.is::<ion_app::ModelSelectionRequired>() => {
                            SetupSelection::Choose { save_default: !saved, notice: None }
                        }
                        Err(error) if automatic_model && !saved
                            && error.is::<ion_app::model_setup::RouteNotConfigured>() => {
                            SetupSelection::Choose { save_default: true, notice: Some(format!("{error} · choose another model")) }
                        }
                        Err(error) => return Err(error),
                    };
                    let Some(selected) =
                        terminal_client::setup_model(&host, setup, !explicit_scope, &keys, &themes, &terminated)
                            .await?
                    else {
                        return Ok(());
                    };
                    selected
                } else {
                    let selected = selection?;
                    if let CodingModel::ChatGpt(plan) = &selected {
                        plan.validate_access(&stop).await?;
                    }
                    selected
                };
                if !passive_reopen && let CodingModel::Configured(selection) = &selected {
                    selection.require_access(credentials)?;
                }
                (selected, passive_reopen)
            };
            ensure!(!stop.is_cancelled(), "application startup interrupted");
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let mut sources = cli
                .image
                .iter()
                .map(|path| {
                    let path = ion_app::expand_home_path(path, home.as_deref())
                        .context("cannot expand image path")?;
                    Ok(ion_app::attachments::AttachmentSource::ImageFile(
                        session_cwd.join(path),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            // Startup has not admitted a Session operation or taken terminal
            // custody. Preserve default SIGINT here; registering Tokio's handler
            // would also change the later interactive terminal's signal behavior.

            let paths = match &action {
                Action::Run { input } | Action::Chat { input } => input
                    .files()
                    .map(|path| {
                        let path = ion_app::expand_home_path(path, home.as_deref())
                            .context("cannot expand @file path")?
                            .into_owned();
                        Ok(if path.is_absolute() {
                            path
                        } else {
                            session_cwd.join(path)
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                _ => Vec::new(),
            };
            sources.extend(paths.into_iter().map(ion_app::attachments::AttachmentSource::File));
            let prepared = ion_app::attachments::prepare_attachments(
                &selected.identity(),
                selected.image_input(),
                sources,
                ion_core::AgentLimits::default().max_request_bytes,
                stop.child_token(),
            )
            .await?;

            // Freeze resources and validate the complete launch before creating a
            // Session or starting MCP. Terminal resource errors still belong to
            // ordinary recoverable editor admission, not a second submission path.
            let resources = host.resources(session_cwd)?;
            enum Client {
                Headless(headless::Request, bool),
                Rpc,
                Terminal {
                    prompts: Vec<String>,
                    attachments: ion_app::attachments::PreparedAttachments,
                },
            }
            let client = match action {
                Action::Run { input } => {
                    let mut prompts = input.into_prompts();
                    let first = cli::with_piped_input(
                        expand_input(
                            &resources,
                            prompts.next().unwrap_or_default(),
                            ion_core::AgentLimits::default().max_request_bytes,
                        )?,
                        cli.piped_input,
                    );
                    let first = ion_app::attachments::compose_prompt(first, &prepared.text, prepared.images);
                    let messages = std::iter::once(Ok(first)).chain(prompts.map(|prompt| {
                        expand_input(
                            &resources,
                            prompt,
                            ion_core::AgentLimits::default().max_request_bytes,
                        )
                        .map(|text| ion_ai::Message::user_input(text, []))
                    }));
                    let messages = ion_app::preflight_messages(
                        messages,
                        ion_core::AgentLimits {
                            image_input: selected.image_input(),
                            ..ion_core::AgentLimits::default()
                        },
                    )?;
                    Client::Headless(headless::Request::Prompts(messages), cli.json)
                }
                Action::Chat { input } => {
                    let files_only = input.files().next().is_some();
                    let mut prompts: Vec<_> = input.into_prompts().collect();
                    if prompts.is_empty() && files_only {
                        prompts.push(String::new());
                    }
                    Client::Terminal {
                        prompts,
                        attachments: prepared,
                    }
                }
                Action::Compact { instructions } => {
                    Client::Headless(headless::Request::Compact(instructions), false)
                }
                Action::Rpc => Client::Rpc,
                _ => unreachable!("non-agent action handled above"),
            };
            if let Client::Terminal {
                prompts,
                attachments,
            } = &client
            {
                validate_launch_size(&ion_app::attachments::compose_prompt(
                    prompts.first().cloned().unwrap_or_default(),
                    &attachments.text,
                    attachments.images.clone(),
                ))?;
                for prompt in prompts.iter().skip(1) {
                    validate_launch_size(&ion_ai::Message::user_input(prompt.clone(), []))?;
                }
            }
            if let Client::Headless(headless::Request::Compact(Some(instructions)), _) = &client {
                validate_launch_size(&ion_ai::Message::user_input(instructions.clone(), []))?;
            }
            ensure!(!stop.is_cancelled(), "application startup interrupted");
            let target = match (opened, path, &location) {
                (Some(session), _, _) => ion_app::SessionTarget::Acquired(session),
                (None, Some(path), Some((id, _))) if automatic_model => ion_app::SessionTarget::OpenAtModel {
                    path,
                    expected_id: *id,
                    expected_model: previous,
                },
                (None, Some(path), Some((id, _))) => ion_app::SessionTarget::Open { path, expected_id: Some(*id) },
                (None, Some(path), None) => ion_app::SessionTarget::Create(path),
                (None, None, None) => ion_app::SessionTarget::InMemory,
                (None, None, Some(_)) => bail!("missing saved Session path"),
            };
            // Preserve preflight's default SIGINT disposition, then keep one
            // stream through MCP startup, writer acquisition and the client.
            let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
            let mut application = application.expect("non-coding commands returned before runtime setup");
            let startup = if matches!(client, Client::Headless(headless::Request::Compact(_), _)) {
                Vec::new()
            } else {
                application.configure_workspace_mcp(session_cwd, stop.clone(),
                    if cli.no_session { ion_app::McpDiagnostics::Memory } else { ion_app::McpDiagnostics::RetainedFile },
                    !passive_reopen)?
            };
            let mut interrupted = stop.is_cancelled();
            let mut handed_off = false;
            // Terminal and bidirectional RPC own a live question responder.
            // One-shot headless, compaction and managed children have no answer
            // channel and therefore no declared question tool.
            let questions = matches!(&client, Client::Terminal { .. } | Client::Rpc)
                .then(ion_app::QuestionCustody::new);
            let mut retirements = Some(application
                .session_retirements()
                .expect("coding resource scope"));
            // Every fallible setup step after MCP startup belongs to the same
            // exit scope as the client, so preflight errors still join cleanup.
            let result = async {
                ensure!(!interrupted, "MCP startup interrupted");
                let mut startup_diagnostics = startup
                    .into_iter()
                    .map(|diagnostic| format!("[mcp: {}]", metadata_field(&diagnostic)))
                    .collect::<Vec<_>>();
                let mut preparation = application.open_session(
                    target,
                    session_cwd.to_path_buf(),
                    selected,
                    ion_app::SessionOptions { reasoning: cli.reasoning, questions },
                    resources,
                    stop.clone(),
                );
                drop(application);
                let prepared = tokio::select! {
                    biased;
                    _ = termination::requested(&mut interrupt, &terminated) => {
                        interrupted = true;
                        preparation.request_stop();
                        preparation.join().await
                    }
                    result = preparation.join() => result,
                };
                let setup = match prepared {
                    Ok(setup) => {
                        // The successful binding now owns the retirement receipt.
                        early_retirement.take();
                        setup
                    }
                    Err(error) => {
                        let error = if interrupted || stop.is_cancelled() {
                            error.context("application setup interrupted")
                        } else {
                            error
                        };
                        // Failed-server cleanup diagnostics must not disappear
                        // just because independent binding preflight also fails.
                        for diagnostic in &startup_diagnostics {
                            if let Err(delivery) = print_stderr(format_args!("{diagnostic}")) {
                                return Err(error.context(format!(
                                    "startup diagnostic delivery also failed: {delivery:#}"
                                )));
                            }
                        }
                        return Err(error);
                    }
                };
                ensure!(!interrupted, "application setup interrupted");
                for diagnostic in setup.resources().diagnostics() {
                    startup_diagnostics.push(format!(
                        "[resource: {}: {}]",
                        metadata_field(&diagnostic.path.to_string_lossy()),
                        metadata_field(&diagnostic.message)
                    ));
                }
                for diagnostic in setup.commands().diagnostics() {
                    startup_diagnostics.push(format!("[commands: {}]", metadata_field(diagnostic)));
                }
                if !matches!(&client, Client::Terminal { .. }) {
                    for diagnostic in &startup_diagnostics {
                        print_stderr(format_args!("{diagnostic}"))?;
                    }
                }
                // Each client takes the only binding and joins its control.
                handed_off = true;
                let setup = setup.with_completion_delivery(cli.completion_delivery);
                match client {
                    Client::Headless(request, json) => {
                        // Headless joins this scope through its owning close,
                        // before potentially blocking on final publication.
                        retirements.take();
                        headless::run(setup, request, json, interrupt, terminated.clone()).await
                    }
                    Client::Rpc => rpc::run(setup, host, interrupt, terminated.clone()).await,
                    Client::Terminal {
                        prompts,
                        attachments,
                    } => {
                        terminal_client::chat(terminal_client::ChatInit {
                            setup,
                            services: host,
                            attachments: attachments.into_sources(),
                            startup_diagnostics,
                            initial_prompts: prompts,
                            passive_reopen,
                            tui_mode: cli.tui_mode,
                            dedicated_pane: cli.dedicated_pane,
                            keys,
                            themes,
                            interrupt,
                            termination: terminated.clone(),
                        })
                        .await
                    }
                }
            }
            .await;
            // After handoff the client control owns application shutdown. Before
            // handoff, join here before releasing the captured MCP environment.
            let result = if !handed_off && let Some(owner) = &application_owner {
                match (result, owner.join_shutdown().await) {
                    (result, Ok(())) => result,
                    (Ok(()), Err(error)) => Err(error),
                    (Err(error), Err(cleanup)) => {
                        Err(error.context(format!("application shutdown also failed: {cleanup}")))
                    }
                }
            } else {
                result
            };
            if let Some(retirements) = retirements {
                match (result, retirements.join().await) {
                    (result, Ok(())) => result,
                    (Ok(()), Err(error)) => Err(error.into()),
                    (Err(error), Err(cleanup)) => {
                        Err(error.context(format!("Session resource cleanup also failed: {cleanup}")))
                    }
                }
            } else {
                result
            }
            }.await
            };
            let result = match early_retirement {
                Some(receipt) => match (result, receipt.join().await) {
                    (result, Ok(())) => result,
                    (Ok(()), Err(error)) => Err(error.into()),
                    (Err(error), Err(cleanup)) => {
                        Err(error.context(format!("early Session cleanup also failed: {cleanup}")))
                    }
                },
                None => result,
            };
            match termination {
                Some(termination) => termination.finish(result).await,
                None => result,
            }
        }
    }
}

// Keep each lock inside synchronous publication, never across client awaits.
// A failed confirmation does not roll back an already-applied host effect.
enum PackageChange {
    Install,
    Update,
}

async fn change_package(
    host: &Host,
    cwd: &Path,
    source: &str,
    change: PackageChange,
) -> Result<()> {
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let termination =
        termination::Termination::listen(tokio_util::sync::CancellationToken::new(), None)?;
    let stop = termination.token().child_token();
    let packages = ion_app::ResourcePackages::new(host.config_root());
    let mut request = std::pin::pin!(async {
        match change {
            PackageChange::Install => packages.install(cwd, source, stop.clone()).await,
            PackageChange::Update => packages.update(cwd, source, stop.clone()).await,
        }
    });
    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => {
            stop.cancel();
            request.await
        }
        result = &mut request => result,
    };
    let label = match change {
        PackageChange::Install => "Installed ",
        PackageChange::Update => "Selected ",
    };
    termination
        .finish(result.and_then(|package| report_package(label, &package)))
        .await
}

fn report_package(prefix: &str, package: &ion_app::ResourcePackage) -> Result<()> {
    let source = metadata_field(&package.source());
    if let Some(commit) = package.commit() {
        print_stdout(format_args!(
            "{prefix}{source}\t{}\t{commit}",
            package.digest()
        ))
    } else {
        print_stdout(format_args!("{prefix}{source}\t{}", package.digest()))
    }
}

fn print_stdout(arguments: std::fmt::Arguments<'_>) -> Result<()> {
    writeln!(io::stdout().lock(), "{arguments}").context("cannot write CLI stdout")
}

fn print_stderr(arguments: std::fmt::Arguments<'_>) -> Result<()> {
    writeln!(io::stderr().lock(), "{arguments}").context("cannot write CLI stderr")
}

fn validate_launch_size(message: &ion_ai::Message) -> Result<()> {
    ensure!(
        serde_json::to_vec(message)?.len() <= ion_core::AgentLimits::default().max_request_bytes,
        "launch input exceeds input byte limit"
    );
    Ok(())
}

fn expand_input(resources: &Resources, prompt: String, max_output_bytes: usize) -> Result<String> {
    resources
        .expand_command(&prompt, max_output_bytes)
        .transpose()
        .map(|expanded| expanded.unwrap_or(prompt))
}

fn preview_input(input: &Message) -> String {
    let text = input
        .content
        .iter()
        .find_map(|part| match part {
            Content::Text(text) if !text.trim().is_empty() => Some(text.as_str()),
            Content::ToolResult(result) => Some(result.name.as_str()),
            Content::ToolCall(call) => Some(call.name.as_str()),
            _ => None,
        })
        .unwrap_or(
            if input
                .content
                .iter()
                .any(|part| matches!(part, Content::Image(_)))
            {
                "[image]"
            } else {
                "[no text]"
            },
        );
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(120)
        .map(metadata_character)
        .collect()
}

// Plain one-line metadata only: keep formatter delimiters outside these fields.
// Identities and machine-readable/durable data remain exact.
fn metadata_field(text: &str) -> String {
    text.chars().map(metadata_character).collect()
}

fn metadata_character(ch: char) -> char {
    if ch.is_control() { ' ' } else { ch }
}
