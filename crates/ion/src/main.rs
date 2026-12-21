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

use args::{AcpArgs, AcpCommand, Cli, Command};
use setup::Launch;

#[global_allocator]
static ALLOC: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let headless = cli.cmd.is_none() && (cli.print || !io::stdout().is_terminal());
    if let Err(err) = cli.validate(headless) {
        err.exit();
    }
    if let Err(err) = monty_alloc::set_hard_limit(None) {
        diagnostic(err);
        return ExitCode::FAILURE;
    }
    let out = run(cli, headless).await;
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

async fn run(mut cli: Cli, headless: bool) -> Result<u8> {
    match cli.cmd.take() {
        Some(Command::Inspect { path }) => local::inspect(&path, cli.json)?,
        Some(Command::Models) => local::models(cli.json)?,
        Some(Command::Use(args)) => local::activate(args, cli.tuning.context_window, cli.json)?,
        Some(Command::Config) => local::config(cli.json)?,
        Some(Command::Access { mode }) => local::access(mode, cli.json)?,
        Some(Command::Login(args)) => return auth::login(args).await,
        Some(Command::Logout(args)) => return auth::logout(args).await,
        Some(Command::Rpc) => {
            let Launch { setup, open, .. } = Launch::prepare(cli, false).await?;
            setup
                .close_with(async |scope| {
                    let mcp = scope.borrow().current().mcp();
                    let (session, _) = setup.open(open, mcp.as_ref()).await?;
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
            let Launch { setup, cli, .. } = Launch::prepare(cli, false).await.map_err(|err| {
                if matches!(
                    err.downcast_ref::<ion_harness::config::ConfigError>(),
                    Some(
                        ion_harness::config::ConfigError::NoRoute
                            | ion_harness::config::ConfigError::Credential(_)
                    )
                ) || matches!(
                    err.downcast_ref::<ion_ai::WireError>(),
                    Some(ion_ai::WireError::Auth(_))
                ) {
                    return std::io::Error::other(format!(
                        "ACP model unavailable: {err}; run ion login or ion use PROVIDER MODEL"
                    ))
                    .into();
                }
                err
            })?;
            ion_proto::acp::serve_stdio(setup.acp(&cli).await?).await?;
        }
        None => return run_session(cli, headless).await,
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

async fn run_session(mut cli: Cli, headless: bool) -> Result<u8> {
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
    let mut prompts = tokio::select! {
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
        cli,
        open,
        notice,
        hold_prompt,
    } = tokio::select! {
        biased;
        reason = &mut stop => return reason.exit("print mode", Ok(())),
        res = Launch::prepare(cli, !headless) => res?,
    };
    setup
        .close_with(async |scope| {
            let stdout = headless.then(stdio::stdout).transpose()?;
            let initial = scope.borrow().current().mcp();
            let (mut session, workspace) = setup.open(open, initial.as_ref()).await?;
            if let Some(out) = stdout {
                return headless::run_to(
                    session,
                    prompts,
                    cli.json,
                    io::stdout().is_terminal(),
                    cli.recover_turn,
                    out,
                    stop.as_mut(),
                )
                .await;
            }
            let host = setup::Host::new(&setup, scope, &cli, workspace);
            let mode = if cli.fullscreen || (!cli.inline && setup.fullscreen()) {
                ion_ui::Mode::Fullscreen
            } else {
                ion_ui::Mode::Inline
            };
            let start = ion_ui::TerminalStart {
                prompt: prompts.pop(),
                notice,
                hold_prompt,
                pick_session: cli.resume,
                pick_login: setup.needs_login() && !hold_prompt && !cli.resume,
            };
            // Only the terminal owns signals once it can hand the tty to a cooked-mode child.
            let out = match ready_stop(stop.as_mut()).await {
                Some(reason) => Err(reason),
                None => {
                    match ion_ui::run_terminal_with_host(&mut session, mode, &host, start).await {
                        Err(ion_ui::TuiError::Signal(code)) => Err(Stop::Signal(code)),
                        res => Ok(res),
                    }
                }
            };
            let binding = session.history_binding();
            let closed = session
                .close_with(CloseMode::StopAndJoin)
                .await
                .map_err(Into::into)
                .and_then(cleanup);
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
        })
        .await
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
    use ion_harness::code_mode::{CodeError, CodeExecTool, CodeLimits, CodeRuntime, MontyRuntime};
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
        let out = MontyRuntime
            .start(code.into(), Value::Null, CodeLimits::default(), &ctx)
            .await;
        assert!(matches!(out, Err(CodeError::LimitExceeded(msg)) if msg.contains("MemoryError")));
    }
}
