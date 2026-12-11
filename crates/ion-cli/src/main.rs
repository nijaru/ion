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
use ion_proto::stdio;
use ion_runtime::CloseMode;
use ion_wire::{ContentPart, Message, Role};

use args::{AcpArgs, AcpCommand, Cli, Command};
use setup::Setup;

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
    if cli.code_mode
        && let Err(err) = monty_alloc::set_hard_limit(None)
    {
        eprintln!("ion: {err}");
        return ExitCode::FAILURE;
    }
    let filter = io::stderr().is_terminal() && !cli.json;
    let out = run(cli, headless).await;
    ion_coding::auth::AuthStore::drain_in_flight().await;
    match out {
        Ok(code) => ExitCode::from(code),
        Err(err) => match err.downcast::<clap::Error>() {
            Ok(err) => err.exit(),
            Err(err) => {
                let text = err.to_string();
                if filter {
                    eprintln!("ion: {}", terminal_text::Filter::default().strip(&text));
                } else {
                    eprintln!("ion: {text}");
                }
                ExitCode::FAILURE
            }
        },
    }
}

async fn run(mut cli: Cli, headless: bool) -> Result<u8> {
    match cli.cmd.take() {
        Some(Command::Inspect { path }) => local::inspect(&path, cli.json)?,
        Some(Command::Models) => local::models(cli.json)?,
        Some(Command::Use(args)) => local::activate(args, cli.tuning.context_window, cli.json)?,
        Some(Command::Config) => local::config(cli.json)?,
        Some(Command::Login(args)) => return auth::login(args).await,
        Some(Command::Logout(args)) => return auth::logout(args).await,
        Some(Command::Doctor) => {
            return Ok(u8::from(!local::doctor(cli.model.as_deref(), cli.json)?));
        }
        Some(Command::Rpc) => {
            let setup = Setup::new(&cli, false).await?;
            setup
                .close_with(async |scope| {
                    let mcp = scope.borrow().mcp();
                    ion_proto::rpc::serve_stdio(setup.open(&cli, mcp.as_ref()).await?).await?;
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
            let setup = Setup::new(&cli, false).await.map_err(|err| {
                if matches!(
                    err.downcast_ref::<ion_coding::config::ConfigError>(),
                    Some(
                        ion_coding::config::ConfigError::NoRoute
                            | ion_coding::config::ConfigError::Credential(_)
                    )
                ) || matches!(
                    err.downcast_ref::<ion_wire::WireError>(),
                    Some(ion_wire::WireError::Auth(_))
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
    let setup = tokio::select! {
        biased;
        reason = &mut stop => return reason.exit("print mode", Ok(())),
        res = Setup::new(&cli, !headless && cli.cmd.is_none()) => res?,
    };
    setup
        .close_with(async |scope| {
            let initial = scope.borrow().mcp();
            let (mut session, notice) = setup.start(&cli, headless, initial.as_ref()).await?;
            if headless {
                let out = stdio::stdout()?;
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
            let host = setup::Host::new(&setup, scope, &cli);
            let mode = if cli.fullscreen || (!cli.inline && setup.fullscreen()) {
                ion_tui::Mode::Fullscreen
            } else {
                ion_tui::Mode::Inline
            };
            let start = ion_tui::TerminalStart {
                prompt: prompts.pop(),
                notice: match (notice, setup.startup_notice()) {
                    (Some(a), Some(b)) => Some(format!("{a} · {b}")),
                    (a, b) => a.or_else(|| b.map(str::to_owned)),
                },
                hold_prompt: setup.startup_notice().is_some(),
                pick_session: cli.resume,
                pick_login: setup.needs_login() && setup.startup_notice().is_none() && !cli.resume,
            };
            // Only the terminal owns signals once it can hand the tty to a cooked-mode child.
            let out = match ready_stop(stop.as_mut()).await {
                Some(reason) => Err(reason),
                None => {
                    match ion_tui::run_terminal_with_host(&mut session, mode, &host, start).await {
                        Err(ion_tui::TuiError::Signal(code)) => Err(Stop::Signal(code)),
                        res => Ok(res),
                    }
                }
            };
            let closed = session
                .close_with(CloseMode::StopAndJoin)
                .await
                .map_err(Into::into)
                .and_then(cleanup);
            match out {
                Ok(res) => {
                    res?;
                    closed?;
                    Ok(0)
                }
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
            eprintln!("ion: {err}");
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

fn cleanup(report: ion_runtime::CloseReport) -> Result<()> {
    if report.cleanup_errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(report.cleanup_errors.join("\n")).into())
    }
}

#[cfg(test)]
mod tests {
    use ion_coding::code_mode::{CodeError, CodeExecTool, CodeLimits, CodeRuntime, MontyRuntime};
    use ion_runtime::{CancellationToken, Tool, ToolContext};
    use serde_json::{Value, json};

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
