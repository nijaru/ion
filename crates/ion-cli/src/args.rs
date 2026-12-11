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
    /// Open or create a journal path, or reopen an existing session by ID.
    #[arg(long, global = true, value_name = "PATH_OR_ID")]
    pub session: Option<PathBuf>,
    /// Keep the session in memory.
    #[arg(long, global = true, conflicts_with = "session")]
    pub no_session: bool,
    /// Reopen the most recent saved session for this folder without recovering its turn.
    #[arg(short = 'c', long = "continue", global = true, conflicts_with_all = ["session", "no_session", "resume"])]
    pub continue_session: bool,
    /// Open the terminal session picker.
    #[arg(short, long, global = true, conflicts_with_all = ["session", "no_session"])]
    pub resume: bool,
    /// Explicitly recover an interrupted turn before running a print-mode prompt.
    #[arg(long, global = true)]
    pub recover_turn: bool,
    /// Skip workspace and agent-home instructions.
    #[arg(long, global = true)]
    pub no_instructions: bool,
    /// Keep tool access read-only.
    #[arg(long, global = true)]
    pub read_only: bool,
    /// Run file and shell tools in a managed git worktree.
    #[arg(long, global = true)]
    pub worktree: bool,
    /// Parent directory for --worktree (default: ION_HOME/worktrees).
    #[arg(long, global = true, requires = "worktree", value_name = "DIR")]
    pub worktree_dir: Option<PathBuf>,
    /// Enable the bounded Python tool.
    #[arg(long, global = true)]
    pub code_mode: bool,
    /// Emit JSON for local commands and JSONL in print mode or ACP connect.
    #[arg(long, global = true)]
    pub json: bool,
    /// Print the answer and exit. Also used automatically when stdout is redirected.
    #[arg(short, long)]
    pub print: bool,
    /// Prompts to submit. Use -- before a prompt that starts with a hyphen.
    #[arg(value_name = "PROMPT")]
    pub prompts: Vec<String>,
    /// Limit the wall-clock duration of print mode, in seconds.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=u32::MAX as u64))]
    pub timeout: Option<u64>,
    #[command(flatten)]
    pub tuning: Tuning,
    /// Select a qualified route, unique model ID, or substring for this invocation.
    #[arg(
        id = "route_override",
        long = "model",
        global = true,
        value_name = "MODEL"
    )]
    pub model: Option<String>,
    /// Start the terminal in fullscreen mode.
    #[arg(long, global = true, conflicts_with = "inline")]
    pub fullscreen: bool,
    /// Start the terminal with native scrollback, overriding saved preferences.
    #[arg(long, global = true)]
    pub inline: bool,
    /// Scope model cycling to comma-separated model IDs or '*' patterns.
    #[arg(long, global = true, value_delimiter = ',', value_name = "LIST")]
    pub models: Vec<String>,
    #[command(subcommand)]
    pub cmd: Option<Command>,
}

impl Cli {
    pub fn validate(&self, headless: bool) -> Result<(), clap::Error> {
        let conflict = |msg| Cli::command().error(ErrorKind::ArgumentConflict, msg);
        if self.session.is_some() && self.no_session {
            return Err(conflict("--session cannot be used with --no-session"));
        }
        if self.cmd.is_some() && (self.print || !self.prompts.is_empty()) {
            return Err(conflict(
                "--print and positional prompts are used without a subcommand",
            ));
        }
        if matches!(self.cmd, Some(Command::Acp(AcpArgs { cmd: Some(_) }))) {
            for (set, flag) in self.tuning.flags().into_iter().chain([
                (self.model.is_some(), "--model"),
                (self.session.is_some(), "--session"),
                (self.no_session, "--no-session"),
                (self.continue_session, "--continue"),
                (self.resume, "--resume"),
                (self.recover_turn, "--recover-turn"),
                (self.read_only, "--read-only"),
                (self.code_mode, "--code-mode"),
                (self.worktree, "--worktree"),
                (self.worktree_dir.is_some(), "--worktree-dir"),
                (self.no_instructions, "--no-instructions"),
            ]) {
                if set {
                    return Err(conflict(&format!(
                        "{flag} cannot be used with ion acp connect"
                    )));
                }
            }
        }
        let tui = self.cmd.is_none() && !headless;
        if self.resume && !tui {
            return Err(conflict(
                "--resume requires terminal mode and cannot be used with --print",
            ));
        }
        if self.continue_session && self.cmd.is_some() {
            return Err(conflict("--continue requires terminal or print mode"));
        }
        if self.recover_turn && (!headless || !(self.session.is_some() || self.continue_session)) {
            return Err(conflict(
                "--recover-turn requires print mode and --session or --continue",
            ));
        }
        if (self.fullscreen || self.inline) && !tui {
            return Err(conflict("--fullscreen and --inline require terminal mode"));
        }
        if !self.models.is_empty() && !tui {
            return Err(conflict("--models requires terminal mode"));
        }
        if self.models.iter().any(|s| s.trim().is_empty()) {
            return Err(conflict("--models requires non-empty model patterns"));
        }
        if self.worktree && (self.continue_session || self.resume || self.recover_turn) {
            return Err(conflict(
                "--worktree starts a new session and cannot be combined with reopening",
            ));
        }
        if tui && self.prompts.len() > 1 {
            return Err(conflict("multiple prompts require print mode"));
        }
        if self.timeout.is_some() && !headless {
            return Err(conflict("--timeout requires print mode"));
        }
        if self.json
            && (tui
                || matches!(
                    self.cmd,
                    Some(
                        Command::Rpc
                            | Command::Acp(AcpArgs { cmd: None })
                            | Command::Login(_)
                            | Command::Logout(_)
                    )
                ))
        {
            return Err(conflict(
                "--json applies to print mode, ACP connect, inspect, models, use, and config",
            ));
        }
        if self.session.is_some() && matches!(self.cmd, Some(Command::Acp(AcpArgs { cmd: None }))) {
            return Err(conflict(
                "ACP stores sessions by ID and does not accept --session",
            ));
        }
        if matches!(
            self.cmd,
            Some(
                Command::Inspect { .. }
                    | Command::Models
                    | Command::Use(_)
                    | Command::Config(_)
                    | Command::Login(_)
                    | Command::Logout(_)
            )
        ) {
            for (set, flag) in self.tuning.flags().into_iter().chain([
                (self.read_only, "--read-only"),
                (self.code_mode, "--code-mode"),
                (self.worktree, "--worktree"),
                (self.worktree_dir.is_some(), "--worktree-dir"),
                (self.session.is_some(), "--session"),
                (self.no_session, "--no-session"),
                (self.model.is_some(), "--model"),
                (self.cwd.is_some(), "--cwd"),
                (self.no_instructions, "--no-instructions"),
            ]) {
                if set && !(flag == "--context-window" && matches!(self.cmd, Some(Command::Use(_))))
                {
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

#[derive(Args, Clone, Default)]
pub struct Tuning {
    /// Built-in tool allowlist or signed deltas (e.g. +subagent), comma-separated.
    #[arg(
        short,
        long,
        global = true,
        value_name = "LIST",
        allow_hyphen_values = true
    )]
    pub tools: Option<String>,
    /// Built-in tool denylist, separated by commas.
    #[arg(long, global = true, value_name = "LIST")]
    pub exclude_tools: Option<String>,
    /// Disable all model-callable tools.
    #[arg(long, global = true, conflicts_with_all = ["tools", "exclude_tools", "read_only", "code_mode", "compaction_hints"])]
    pub no_tools: bool,
    /// Set model reasoning effort.
    #[arg(
        long,
        visible_alias = "effort",
        global = true,
        value_enum,
        value_name = "LEVEL"
    )]
    pub thinking: Option<Thinking>,
    /// Limit model steps per turn.
    #[arg(long, global = true, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub max_steps: Option<u64>,
    /// Limit output tokens per model request.
    #[arg(long, global = true, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_output: Option<u32>,
    /// Replace the built-in system prompt with text or a file.
    #[arg(long, global = true, value_name = "TEXT_OR_PATH")]
    pub system_prompt: Option<String>,
    /// Append text or file contents to the system prompt.
    #[arg(long, global = true, value_name = "TEXT_OR_PATH")]
    pub append_system_prompt: Option<String>,
    /// Discover a skill from this file or directory.
    #[arg(long, global = true, value_name = "PATH")]
    pub skill: Vec<PathBuf>,
    /// Skip skill discovery.
    #[arg(long, global = true, conflicts_with = "skill")]
    pub no_skills: bool,
    /// Include informational context usage reminders.
    #[arg(long, global = true, conflicts_with_all = ["no_compaction_hints", "no_compaction"])]
    pub compaction_hints: bool,
    /// Suppress context usage reminders.
    #[arg(long, global = true)]
    pub no_compaction_hints: bool,
    /// Disable automatic compaction and the compact tool.
    #[arg(long, global = true)]
    pub no_compaction: bool,
    /// Use this route to summarize old conversation context.
    #[arg(long, global = true, value_name = "PROVIDER/MODEL")]
    pub compaction_model: Option<String>,
    /// Set the context window used for compaction, or save it with `ion use`.
    #[arg(long, global = true, value_name = "TOKENS", value_parser = clap::value_parser!(u64).range(1..))]
    pub context_window: Option<u64>,
}

impl Tuning {
    fn flags(&self) -> [(bool, &'static str); 15] {
        [
            (self.tools.is_some(), "--tools"),
            (self.exclude_tools.is_some(), "--exclude-tools"),
            (self.no_tools, "--no-tools"),
            (self.thinking.is_some(), "--thinking"),
            (self.max_steps.is_some(), "--max-steps"),
            (self.max_output.is_some(), "--max-output"),
            (self.system_prompt.is_some(), "--system-prompt"),
            (
                self.append_system_prompt.is_some(),
                "--append-system-prompt",
            ),
            (!self.skill.is_empty(), "--skill"),
            (self.no_skills, "--no-skills"),
            (self.compaction_hints, "--compaction-hints"),
            (self.no_compaction_hints, "--no-compaction-hints"),
            (self.no_compaction, "--no-compaction"),
            (self.compaction_model.is_some(), "--compaction-model"),
            (self.context_window.is_some(), "--context-window"),
        ]
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Thinking {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    #[value(name = "xhigh")]
    XHigh,
}

impl Thinking {
    pub fn effort(self) -> Option<ion_wire::Effort> {
        use ion_wire::Effort;

        match self {
            Self::Off => None,
            Self::Minimal => Some(Effort::Minimal),
            Self::Low => Some(Effort::Low),
            Self::Medium => Some(Effort::Medium),
            Self::High => Some(Effort::High),
            Self::XHigh => Some(Effort::XHigh),
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Serve JSONL RPC over stdio.
    Rpc,
    /// Serve ACP v1 over stdio, or connect to an ACP agent.
    Acp(AcpArgs),
    /// Read a saved session by journal path or ID.
    Inspect {
        #[arg(value_name = "PATH_OR_ID")]
        path: PathBuf,
    },
    /// List provider defaults and saved routes.
    Models,
    /// Save a route and make it active.
    Use(RouteArgs),
    /// Show or change saved configuration without exposing credentials.
    Config(ConfigArgs),
    /// Sign in to a provider or save an API key.
    Login(LoginArgs),
    /// Remove stored credentials from auth.json.
    Logout(LogoutArgs),
}

#[derive(Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub cmd: Option<ConfigCommand>,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Change a saved preference for future sessions.
    Set {
        #[arg(value_enum)]
        key: ConfigKey,
        #[arg(value_enum)]
        value: Toggle,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ConfigKey {
    Subagents,
    AgentCompaction,
    AutoCompaction,
    CompactionHints,
    Fullscreen,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Toggle {
    On,
    Off,
}

#[derive(Args)]
pub struct AcpArgs {
    #[command(subcommand)]
    pub cmd: Option<AcpCommand>,
}

#[derive(Subcommand)]
pub enum AcpCommand {
    /// Run prompts against a spawned ACP v1 agent.
    Connect(AcpConnectArgs),
}

#[derive(Args)]
pub struct AcpConnectArgs {
    /// Send a prompt. Repeat to send multiple prompts in order.
    /// Piped stdin is prepended to the first prompt, or sent on its own.
    #[arg(long, value_name = "TEXT")]
    pub prompt: Vec<String>,
    /// Resume this session on the peer.
    #[arg(long, value_name = "ID")]
    pub session_id: Option<String>,
    /// Authenticate with this method after initialization.
    #[arg(long, value_name = "METHOD_ID")]
    pub auth: Option<String>,
    /// Respond to peer permission requests with this policy.
    #[arg(long, value_enum, default_value = "cancel", value_name = "POLICY")]
    pub permission: Permission,
    /// Limit the wall-clock duration, in seconds.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=u32::MAX as u64))]
    pub timeout: Option<u64>,
    /// Peer executable (use -- to separate the peer command from Ion options).
    pub program: PathBuf,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Permission {
    Cancel,
    Reject,
    AllowOnce,
    AllowAlways,
}

impl From<Permission> for ion_proto::acp::client::PermissionPolicy {
    fn from(policy: Permission) -> Self {
        match policy {
            Permission::Cancel => Self::Cancel,
            Permission::Reject => Self::Reject,
            Permission::AllowOnce => Self::AllowOnce,
            Permission::AllowAlways => Self::AllowAlways,
        }
    }
}

#[derive(Args)]
pub struct LoginArgs {
    pub provider: Option<String>,
    /// Print the browser URL without opening it.
    #[arg(long, conflicts_with = "device_auth")]
    pub no_browser: bool,
    /// Sign in with a one-time device code instead of a local callback.
    #[arg(long)]
    pub device_auth: bool,
}

#[derive(Args)]
pub struct LogoutArgs {
    pub provider: Option<String>,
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
    Codex,
    Anthropic,
    Gemini,
    Chat,
}

impl From<Wire> for WireFormat {
    fn from(wire: Wire) -> Self {
        match wire {
            Wire::Responses => Self::Responses,
            Wire::Codex => Self::CodexResponses,
            Wire::Anthropic => Self::Anthropic,
            Wire::Gemini => Self::Gemini,
            Wire::Chat => Self::ChatCompletions,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn print_switch_and_terminator_leave_prompts_positional() {
        Cli::command().debug_assert();
        for (args, prompts) in [
            (&["ion", "-p"][..], &[][..]),
            (&["ion", "--print", "first", "second"], &["first", "second"]),
            (&["ion", "-p", "--", "inspect", "-x"], &["inspect", "-x"]),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli.print && cli.cmd.is_none());
            assert_eq!(cli.prompts, prompts);
            cli.validate(true).unwrap();
        }
    }
}
