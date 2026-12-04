use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use ion_wire::http::WireFormat;
use url::Url;

#[derive(Parser)]
#[command(version, about = "Ion coding agent")]
pub struct Cli {
    /// Set the working directory for instructions and coding tools.
    #[arg(long, global = true, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
    /// Open or create this journal for run, RPC, or the terminal.
    #[arg(long, global = true, value_name = "PATH")]
    pub session: Option<PathBuf>,
    /// Keep the session in memory.
    #[arg(long, global = true, conflicts_with = "session")]
    pub no_session: bool,
    /// Recover an interrupted turn in the journal named by --session before running a prompt.
    #[arg(long, global = true, conflicts_with = "no_session")]
    pub resume: bool,
    /// Skip workspace and agent-home instructions.
    #[arg(long, global = true)]
    pub no_instructions: bool,
    /// Keep tool access read-only.
    #[arg(long, global = true)]
    pub read_only: bool,
    /// Enable the bounded Python tool.
    #[arg(long, global = true)]
    pub code_mode: bool,
    /// Emit JSON for commands with text output and JSONL for run.
    #[arg(long, global = true)]
    pub json: bool,
    /// Run one prompt instead of opening the terminal.
    #[arg(short, long, value_name = "PROMPT")]
    pub prompt: Option<String>,
    /// Select a route for this invocation.
    #[arg(
        id = "route_override",
        long = "model",
        global = true,
        value_name = "PROVIDER/MODEL"
    )]
    pub model: Option<String>,
    /// Start the terminal in fullscreen mode.
    #[arg(long, global = true)]
    pub fullscreen: bool,
    #[command(subcommand)]
    pub cmd: Option<Command>,
}

impl Cli {
    pub fn validate(&self) -> Result<(), clap::Error> {
        let conflict = |msg| Cli::command().error(ErrorKind::ArgumentConflict, msg);
        if self.session.is_some() && self.no_session {
            return Err(conflict("--session cannot be used with --no-session"));
        }
        if self.cmd.is_some() && self.prompt.is_some() {
            return Err(conflict("--prompt is used without a subcommand"));
        }
        if self.resume
            && (self.session.is_none()
                || !(self.prompt.is_some() || matches!(self.cmd, Some(Command::Run { .. }))))
        {
            return Err(conflict("--resume requires --session and run or --prompt"));
        }
        let tui = self.cmd.is_none() && self.prompt.is_none();
        if self.fullscreen && !tui {
            return Err(conflict("--fullscreen requires terminal mode"));
        }
        if self.json && (tui || matches!(self.cmd, Some(Command::Rpc | Command::Acp))) {
            return Err(conflict(
                "--json applies to run, inspect, models, use, and doctor",
            ));
        }
        if self.session.is_some() && matches!(self.cmd, Some(Command::Acp)) {
            return Err(conflict(
                "ACP stores sessions by ID and does not accept --session",
            ));
        }
        if matches!(
            self.cmd,
            Some(Command::Inspect { .. } | Command::Models | Command::Use(_) | Command::Doctor)
        ) {
            for (set, flag) in [
                (self.read_only, "--read-only"),
                (self.code_mode, "--code-mode"),
                (self.session.is_some(), "--session"),
                (self.no_session, "--no-session"),
                (self.model.is_some(), "--model"),
                (self.cwd.is_some(), "--cwd"),
                (self.no_instructions, "--no-instructions"),
            ] {
                if set {
                    return Err(Cli::command().error(
                        ErrorKind::ArgumentConflict,
                        format!("{flag} requires a session command"),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Send one prompt and print its output.
    Run { prompt: String },
    /// Serve JSONL RPC over stdio.
    Rpc,
    /// Serve ACP v1 over stdio.
    Acp,
    /// Read a saved session.
    Inspect { path: PathBuf },
    /// List provider defaults and saved routes.
    Models,
    /// Save a route and make it active.
    Use(RouteArgs),
    /// Check configuration, credentials, and session storage offline.
    Doctor,
}

#[derive(Args)]
pub struct RouteArgs {
    pub provider: String,
    pub model: String,
    #[arg(long, value_enum)]
    pub wire: Option<Wire>,
    #[arg(long, value_name = "URL", value_parser = endpoint)]
    pub endpoint: Option<String>,
    #[arg(long, value_name = "VAR")]
    pub api_key_env: Option<String>,
    #[arg(long, value_name = "FIELD")]
    pub chat_token_field: Option<String>,
}

fn endpoint(s: &str) -> Result<String, &'static str> {
    Url::parse(s).map_err(|_| "invalid endpoint URL")?;
    Ok(s.into())
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Wire {
    Responses,
    Anthropic,
    Gemini,
    Chat,
}

impl From<Wire> for WireFormat {
    fn from(wire: Wire) -> Self {
        match wire {
            Wire::Responses => Self::Responses,
            Wire::Anthropic => Self::Anthropic,
            Wire::Gemini => Self::Gemini,
            Wire::Chat => Self::ChatCompletions,
        }
    }
}
