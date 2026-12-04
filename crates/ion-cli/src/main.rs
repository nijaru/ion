mod args;
mod headless;
mod local;
mod setup;
mod terminal_text;

use std::{
    error::Error,
    io::{self, IsTerminal},
    process::ExitCode,
};

use clap::Parser;
use ion_runtime::CloseMode;

use args::{Cli, Command};
use setup::Setup;

#[global_allocator]
static ALLOC: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.code_mode
        && let Err(err) = monty_alloc::set_hard_limit(None)
    {
        eprintln!("ion: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = cli.validate() {
        err.exit();
    }
    let filter = io::stderr().is_terminal() && !cli.json;
    match run(cli).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            let text = err.to_string();
            if filter {
                eprintln!("ion: {}", terminal_text::Filter::default().strip(&text));
            } else {
                eprintln!("ion: {text}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn run(mut cli: Cli) -> Result<bool> {
    let cmd = cli
        .cmd
        .take()
        .or_else(|| cli.prompt.take().map(|prompt| Command::Run { prompt }));
    match cmd {
        Some(Command::Inspect { path }) => local::inspect(&path, cli.json)?,
        Some(Command::Models) => local::models(cli.json)?,
        Some(Command::Use(args)) => local::activate(args, cli.json)?,
        Some(Command::Doctor) => return local::doctor(cli.json),
        Some(Command::Run { prompt }) => {
            let setup = Setup::new(&cli).await?;
            setup
                .close_with(async |mcp| {
                    let session = setup.open(&cli, mcp).await?;
                    headless::run(session, prompt, cli.json, cli.resume).await
                })
                .await?;
        }
        Some(Command::Rpc) => {
            let setup = Setup::new(&cli).await?;
            setup
                .close_with(async |mcp| {
                    ion_proto::rpc::serve_stdio(setup.open(&cli, mcp).await?).await?;
                    Ok(())
                })
                .await?;
        }
        Some(Command::Acp) => {
            let setup = Setup::new(&cli).await?;
            ion_proto::acp::serve_stdio(setup.acp(&cli).await?).await?;
        }
        None => {
            let setup = Setup::new(&cli).await?;
            setup
                .close_with(async |mcp| {
                    let session = setup.open(&cli, mcp).await?;
                    let out = if cli.fullscreen {
                        ion_tui::run_terminal_with_mode(&session, ion_tui::Mode::Fullscreen).await
                    } else {
                        ion_tui::run_terminal(&session).await
                    };
                    let closed = session.close_with(CloseMode::StopAndJoin).await?;
                    out?;
                    cleanup(closed)?;
                    Ok(())
                })
                .await?;
        }
    }
    Ok(true)
}

fn cleanup(report: ion_runtime::CloseReport) -> io::Result<()> {
    if report.cleanup_errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(report.cleanup_errors.join("\n")))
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
