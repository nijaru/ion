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

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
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
            let session = Setup::new(&cli)?.open(&cli).await?;
            headless::run(session, prompt, cli.json).await?;
        }
        Some(Command::Rpc) => {
            let session = Setup::new(&cli)?.open(&cli).await?;
            ion_proto::rpc::serve_stdio(session).await?;
        }
        Some(Command::Acp) => {
            let factory = Setup::new(&cli)?.acp(&cli)?;
            ion_proto::acp::serve_stdio(factory).await?;
        }
        None => {
            let session = Setup::new(&cli)?.open(&cli).await?;
            let out = if cli.fullscreen {
                ion_tui::run_terminal_with_mode(&session, ion_tui::Mode::Fullscreen).await
            } else {
                ion_tui::run_terminal(&session).await
            };
            let closed = session.close_with(CloseMode::StopAndJoin).await?;
            out?;
            cleanup(closed)?;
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
