mod acp_client;
mod args;
mod auth;
mod headless;
mod local;
mod setup;
mod terminal_text;

use std::{
    error::Error,
    future::pending,
    io::{self, IsTerminal},
    process::ExitCode,
    time::Duration,
};

use clap::Parser;
use ion_agent::CloseMode;
use ion_ai::{ContentPart, Message, Role};
use ion_proto::stdio;
use ion_tui::screen::ProgramResume;

use args::{AcpArgs, AcpCommand, Cli, Command};
use setup::Launch;

#[global_allocator]
static ALLOC: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

fn main() -> ExitCode {
    // Strip even malformed tokens, and in every mode: tools, editors and
    // protocol clients must never inherit permission to register commands.
    let token = std::env::var_os("OSC7577_TOKEN");
    if token.is_some() {
        // SAFETY: first thing in single-threaded startup, before Tokio or
        // any other threads that might read the process environment.
        #[expect(unsafe_code, reason = "remove_var requires single-threaded startup")]
        unsafe {
            std::env::remove_var("OSC7577_TOKEN")
        };
    }
    #[cfg(unix)]
    if let Some(status) = ion_harness::init_shell_supervisor() {
        return status;
    }
    launch(
        token
            .and_then(|s| s.into_string().ok())
            .and_then(ProgramResume::new),
    )
}

#[tokio::main]
async fn launch(program_resume: Option<ProgramResume>) -> ExitCode {
    let mut cli = Cli::parse();
    if !cli.print_prompts.is_empty() {
        cli.print = true;
        cli.prompts = std::mem::take(&mut cli.print_prompts);
    }
    let headless = cli.cmd.is_none() && (cli.print || !io::stdout().is_terminal());
    if let Err(err) = cli.validate(headless) {
        err.exit();
    }
    if let Err(err) = monty_alloc::set_hard_limit(None) {
        diagnostic(err);
        return ExitCode::FAILURE;
    }
    let out = run(cli, headless, program_resume).await;
    ion_harness::auth::AuthStore::drain_in_flight().await;
    match out {
        Ok(code) => ExitCode::from(code),
        Err(err) => match err.downcast::<clap::Error>() {
            Ok(err) => err.exit(),
            Err(err) => {
                diagnostic(err);
                ExitCode::FAILURE
            }
        },
    }
}

fn diagnostic(msg: impl std::fmt::Display) {
    if io::stderr().is_terminal() {
        eprintln!(
            "ion: {}",
            terminal_text::Filter::default().strip(&msg.to_string())
        );
    } else {
        eprintln!("ion: {msg}");
    }
}

async fn run(mut cli: Cli, headless: bool, program_resume: Option<ProgramResume>) -> Result<u8> {
    match cli.cmd.take() {
        Some(Command::Sessions) => {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::InvalidSubcommand,
                "unknown command 'sessions'; use `ion --resume` to choose a session \
                 or `ion -- sessions` to send a literal prompt\n",
            )
            .into());
        }
        Some(Command::Inspect { path, children }) => local::inspect(&path, children, cli.json)?,
        Some(Command::Models { refresh_acp }) => local::models(cli.json, refresh_acp).await?,
        Some(Command::Use(args)) => local::activate(args, cli.tuning.context_window, cli.json)?,
        Some(Command::Config) => local::config(cli.json)?,
        Some(Command::Access { mode }) => local::access(mode, cli.json)?,
        Some(Command::Login(args)) => return auth::login(args).await,
        Some(Command::Logout(args)) => return auth::logout(args).await,
        Some(Command::Rpc) => {
            let Launch { setup, open, .. } = Launch::prepare(cli, false).await?;
            setup
                .single(open, async |session| {
                    ion_proto::rpc::serve_stdio(session).await?;
                    Ok(0)
                })
                .await?;
        }
        Some(Command::Acp(AcpArgs {
            cmd: Some(AcpCommand::Connect(args)),
        })) => {
            return acp_client::run(args, cli.cwd, cli.json).await;
        }
        Some(Command::Acp(AcpArgs { cmd: None })) => {
            ion_proto::acp::serve_stdio(setup::acp(cli).await?).await?;
        }
        None => return run_session(cli, headless, program_resume).await,
    }
    Ok(0)
}

fn shutdown(timeout: Option<u64>) -> io::Result<impl Future<Output = Stop>> {
    let signal = stdio::shutdown_signal()?;
    Ok(async move {
        tokio::select! {
            reason = async {
                match signal.await {
                    Some(code) => Stop::Signal(code),
                    None => pending().await,
                }
            } => reason,
            reason = async {
                let Some(secs) = timeout else { return pending().await };
                tokio::time::sleep(Duration::from_secs(secs)).await;
                Stop::Timeout(secs)
            } => reason,
        }
    })
}

fn session_in_use() -> Box<dyn Error + Send + Sync> {
    io::Error::new(io::ErrorKind::WouldBlock,
        "Session already open. Quit the other Ion process or wait for the closed terminal to release it, then retry.").into()
}

async fn run_session(
    mut cli: Cli,
    headless: bool,
    program_resume: Option<ProgramResume>,
) -> Result<u8> {
    let stop = shutdown(cli.timeout)?;
    tokio::pin!(stop);
    let args = std::mem::take(&mut cli.prompts);
    if !headless && args.iter().any(|s| s.trim().is_empty()) {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::InvalidValue,
            "provide a non-empty prompt",
        )
        .into());
    }
    cli.prompts = tokio::select! {
        biased;
        reason = &mut stop => return reason.exit("print mode", Ok(())),
        res = async {
            if headless {
                headless::prompts(args, cli.recover_turn).await
            } else {
                headless::with_stdin(args).await
            }
        } => res?,
    };
    let Launch {
        setup,
        mut cli,
        open,
        notice,
        hold_prompt,
    } = tokio::select! {
        biased;
        reason = &mut stop => return reason.exit("print mode", Ok(())),
        res = Launch::prepare(cli, !headless) => res?,
    };
    let mut prompts = std::mem::take(&mut cli.prompts);
    if headless {
        let out = stdio::stdout()?;
        return setup
            .single(open, async |session| {
                headless::run_to(
                    session,
                    prompts,
                    cli.json,
                    io::stdout().is_terminal(),
                    cli.recover_turn,
                    out,
                    stop.as_mut(),
                )
                .await
            })
            .await;
    }
    let result = async {
        let scope = setup.tool_scope();
        let (session, workspace) = setup.open_scoped(open, &scope).await?;
        let host = setup::Host::new(&setup, scope, &cli, workspace);
        let mut task = ion_ui::Task::new(session, host);
        let mode = if cli.fullscreen || (!cli.inline && setup.fullscreen()) {
            ion_ui::Mode::Fullscreen
        } else {
            ion_ui::Mode::Inline
        };
        let start = ion_ui::TerminalStart {
            program_resume,
            prompt: prompts.pop(),
            notice,
            hold_prompt,
            pick_session: cli.resume,
            pick_login: setup.needs_login() && !hold_prompt && !cli.resume,
        };
        // Only the terminal owns signals once it can hand the tty to a cooked-mode child.
        let out = match ready_stop(stop.as_mut()).await {
            Some(reason) => Err(reason),
            None => match ion_ui::run_terminal_with_host(&mut task, mode, start).await {
                Err(ion_ui::TuiError::Signal(code)) => Err(Stop::Signal(code)),
                res => Ok(res),
            },
        };
        let binding = task.session.history_binding();
        let closed = task.close(CloseMode::StopAndJoin).await.map_err(Into::into);
        if matches!(out, Ok(Ok(())))
            && closed.is_ok()
            && let Some(binding) = binding
            && let Some(command) = setup.resume_command(binding).await
        {
            use std::io::Write;
            let _ = writeln!(io::stdout(), "Resume this session:\n{command}");
        }
        match out {
            Ok(res) => with_cleanup(res.map(|()| 0).map_err(Into::into), closed),
            Err(reason) => reason.exit("terminal mode", closed),
        }
    }
    .await;
    setup.report_worktrees();
    result
}

async fn ready_stop(stop: impl Future<Output = Stop>) -> Option<Stop> {
    tokio::select! {
        biased;
        reason = stop => Some(reason),
        () = std::future::ready(()) => None,
    }
}

pub(crate) enum Stop {
    Signal(u8),
    Timeout(u64),
}

impl Stop {
    fn exit(self, mode: &str, cleanup: Result<()>) -> Result<u8> {
        if let Err(err) = cleanup {
            diagnostic(err);
        }
        match self {
            Self::Signal(code) => Ok(code),
            Self::Timeout(secs) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{mode} timed out after {secs}s"),
            )
            .into()),
        }
    }
}

fn message(prompt: String) -> Message {
    Message {
        role: Role::User,
        parts: vec![ContentPart::Text(prompt)],
    }
}

fn with_cleanup<T>(out: Result<T>, closed: Result<()>) -> Result<T> {
    match (out, closed) {
        (Err(err), Err(cleanup)) => {
            Err(io::Error::other(format!("{err}; cleanup: {cleanup}")).into())
        }
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(value), Ok(())) => Ok(value),
    }
}

fn cleanup(report: ion_agent::CloseReport) -> Result<()> {
    if report.cleanup_errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(report.cleanup_errors.join("\n")).into())
    }
}

#[cfg(test)]
mod tests {
    use ion_agent::{CancellationToken, Tool, ToolContext};
    use ion_harness::code_mode::{CodeError, CodeExecTool, CodeLimits, MontyState};
    use serde_json::{Value, json};

    #[test]
    fn terminal_failure_preserves_the_session_cleanup_error() {
        let out =
            super::with_cleanup::<()>(Err("terminal failed".into()), Err("session failed".into()));
        assert!(
            matches!(out, Err(err) if err.to_string() == "terminal failed; cleanup: session failed")
        );
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn monty_live_memory_limits_small_retained_objects() {
        monty_alloc::set_hard_limit(None).unwrap();
        let ctx = ToolContext::new(
            std::env::current_dir().unwrap(),
            CancellationToken::new(),
            1024,
        );
        let out = CodeExecTool::default()
            .execute(json!({"code":"42"}), ctx.clone())
            .await
            .unwrap();
        assert!(out.model_view.contains("result=42"));
        let code = "
keep = []
for i in range(250000):
    keep.append([i, str(i), {'value': i}])
len(keep)";
        let out = MontyState::start(code.into(), Value::Null, CodeLimits::default(), &ctx).await;
        assert!(matches!(out, Err(CodeError::LimitExceeded(msg)) if msg.contains("MemoryError")));
    }
}
