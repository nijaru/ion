use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use ion_ai::http::WireFormat;
use url::Url;

#[derive(Parser)]
#[command(
    version,
    defer(scope_options),
    about = "Run ion in a terminal to start an interactive coding session.\nTools run on the host without an OS sandbox by default."
)]
pub struct Cli {
    /// Set the working directory for instructions and coding tools.
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
    /// Open or create a session by file path, or reopen one by ID.
    #[arg(help_heading = "Sessions", long, value_name = "PATH_OR_ID")]
    pub session: Option<PathBuf>,
    /// Keep the session in memory.
    #[arg(help_heading = "Sessions", long, conflicts_with = "session")]
    pub no_session: bool,
    /// Reopen the latest session in this folder without restarting interrupted work.
    #[arg(help_heading = "Sessions", short = 'c', long = "continue", conflicts_with_all = ["session", "no_session", "resume"])]
    pub continue_session: bool,
    /// Choose a saved session to reopen.
    #[arg(help_heading = "Sessions", short, long, conflicts_with_all = ["session", "no_session"])]
    pub resume: bool,
    /// Resume interrupted work before running a print-mode prompt.
    #[arg(help_heading = "Sessions", long)]
    pub recover_turn: bool,
    /// Select read-only tools. This does not enforce OS isolation.
    #[arg(help_heading = "Workspace", long)]
    pub read_only: bool,
    /// Scope writes to the workspace and sandbox shell commands. Native reads retain host access.
    #[arg(help_heading = "Workspace", long, conflicts_with_all = ["read_only", "no_tools"])]
    pub workspace_write: bool,
    /// Run enabled tools with host permissions for this launch, overriding saved access.
    #[arg(help_heading = "Workspace", long, conflicts_with_all = ["read_only", "workspace_write", "no_tools"])]
    pub full_access: bool,
    /// Start a new session in a managed git worktree (not available for ACP).
    #[arg(help_heading = "Workspace", long, conflicts_with = "no_worktree")]
    pub worktree: bool,
    /// Do not use a managed git worktree for this launch, overriding saved settings.
    #[arg(help_heading = "Workspace", long)]
    pub no_worktree: bool,
    /// Parent directory for --worktree (default: ION_HOME/worktrees).
    #[arg(help_heading = "Workspace", long, value_name = "DIR")]
    pub worktree_dir: Option<PathBuf>,
    /// Emit JSON for local commands and JSONL in print mode or ACP connect.
    #[arg(long)]
    pub json: bool,
    /// Print the answer and exit. Also used automatically when stdout is redirected.
    #[arg(short, long)]
    pub print: bool,
    /// Submit a prompt in print mode. Repeat for successive turns.
    #[arg(long = "prompt", value_name = "TEXT", conflicts_with = "prompts")]
    pub print_prompts: Vec<String>,
    /// Prompts to submit. Use -- before a prompt that starts with a hyphen.
    #[arg(value_name = "PROMPT")]
    pub prompts: Vec<String>,
    /// Request cancellation after SECS in print mode. Cleanup can take longer.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=u32::MAX as u64))]
    pub timeout: Option<u64>,
    #[command(flatten)]
    pub tuning: Tuning,
    /// Connect --tools +message to a trusted local group (same OS user).
    #[arg(help_heading = "Tools", long, value_name = "NAME")]
    pub peer_group: Option<String>,
    /// Ask before each agent Bash call, not commands you type with !.
    #[arg(help_heading = "Tools", long)]
    pub review_bash: bool,
    /// Skip workspace and agent-home instructions.
    #[arg(help_heading = "Instructions", long)]
    pub no_instructions: bool,
    /// Choose the built-in ion agent or a configured ACP peer. Use --model to override its model.
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,
    /// Choose a model by provider/model, ID or substring. --thinking overrides :effort.
    #[arg(id = "route_override", long = "model", value_name = "MODEL")]
    pub model: Option<String>,
    /// Share a settled journal with a changed destination. Requires --session and exact --model.
    #[arg(long, requires_all = ["session", "route_override"])]
    pub allow_destination_change: bool,
    /// Start the terminal in fullscreen mode.
    #[arg(help_heading = "Terminal", long, conflicts_with = "inline")]
    pub fullscreen: bool,
    /// Start the terminal with native scrollback, overriding saved preferences.
    #[arg(help_heading = "Terminal", long)]
    pub inline: bool,
    /// Scope model cycling to comma-separated model IDs or '*' patterns.
    #[arg(
        help_heading = "Terminal",
        long,
        value_delimiter = ',',
        value_name = "LIST"
    )]
    pub models: Vec<String>,
    #[command(subcommand)]
    pub cmd: Option<Command>,
}

// Only propagate shared flags to commands that consume them. Clap also
// propagates global flags to nested commands, including ACP's client.
fn scope_options(cmd: clap::Command) -> clap::Command {
    let args: Vec<_> = cmd.get_arguments().cloned().collect();
    cmd.mut_subcommands(|mut sub| {
        for arg in &args {
            let id = arg.get_id().as_str();
            let name = sub.get_name();
            let shared = match id {
                "json" => matches!(
                    name,
                    "use" | "config" | "access" | "models" | "inspect" | "acp" | "sessions"
                ),
                "context_window" => matches!(name, "use" | "rpc" | "acp"),
                "print" | "print_prompts" | "prompts" | "timeout" | "fullscreen" | "inline"
                | "review_bash" | "models" => false,
                _ => matches!(name, "rpc" | "acp"),
            };
            if !shared {
                continue;
            }
            // Keep conflicting options registered for cross-boundary diagnostics.
            let acp = name == "acp";
            let hidden = matches!(
                id,
                "continue_session" | "resume" | "recover_turn" | "allow_destination_change"
            ) || acp && matches!(id, "session" | "worktree" | "worktree_dir" | "json");
            sub = sub.arg(arg.clone().global(true).hide(hidden));
            if acp {
                sub = sub.mut_subcommands(|connect| {
                    connect.arg(arg.clone().global(true).hide(!matches!(id, "cwd" | "json")))
                });
            }
        }
        sub
    })
}

impl Cli {
    pub fn validate(&self, headless: bool) -> Result<(), clap::Error> {
        let conflict = |msg| Cli::command().error(ErrorKind::ArgumentConflict, msg);
        if self.allow_destination_change && (self.cmd.is_some() || self.recover_turn) {
            return Err(conflict(
                "--allow-destination-change requires a normal terminal or print launch",
            ));
        }
        if self.review_bash && (headless || self.cmd.is_some()) {
            return Err(conflict(
                "--review-bash requires an interactive terminal session",
            ));
        }
        if self.session.is_some() && self.no_session {
            return Err(conflict("--session cannot be used with --no-session"));
        }
        // Clap validates each side of a subcommand separately. Check the
        // merged launch flags before resolving a saved access preference.
        if [
            self.full_access,
            self.workspace_write,
            self.read_only,
            self.tuning.no_tools,
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
            > 1
        {
            return Err(conflict(
                "choose only one of --full-access, --workspace-write, --read-only, or --no-tools",
            ));
        }
        if self.worktree && self.no_worktree {
            return Err(conflict("--worktree cannot be used with --no-worktree"));
        }
        if self.worktree_dir.is_some() && !self.worktree {
            return Err(conflict("--worktree-dir requires --worktree"));
        }
        if self.cmd.is_some() && (self.print || !self.prompts.is_empty()) {
            return Err(conflict(
                "--print and positional prompts are used without a subcommand",
            ));
        }
        let connect = matches!(self.cmd, Some(Command::Acp(AcpArgs { cmd: Some(_) })));
        if !matches!(
            self.cmd,
            None | Some(Command::Rpc | Command::Acp(AcpArgs { cmd: None }))
        ) {
            for (set, flag) in self.tuning.flags().into_iter().chain([
                (self.model.is_some(), "--model"),
                (self.agent.is_some(), "--agent"),
                (self.peer_group.is_some(), "--peer-group"),
                (self.session.is_some(), "--session"),
                (self.no_session, "--no-session"),
                (self.continue_session, "--continue"),
                (self.resume, "--resume"),
                (self.recover_turn, "--recover-turn"),
                (self.read_only, "--read-only"),
                (self.workspace_write, "--workspace-write"),
                (self.full_access, "--full-access"),
                (self.worktree, "--worktree"),
                (self.no_worktree, "--no-worktree"),
                (self.worktree_dir.is_some(), "--worktree-dir"),
                (self.no_instructions, "--no-instructions"),
                (self.cwd.is_some() && !connect, "--cwd"),
            ]) {
                if !set || (flag == "--context-window" && matches!(self.cmd, Some(Command::Use(_))))
                {
                    continue;
                }
                let reason = if connect {
                    "cannot be used with ion acp connect"
                } else {
                    "requires a session command"
                };
                return Err(
                    Cli::command().error(ErrorKind::ArgumentConflict, format!("{flag} {reason}"))
                );
            }
        }
        if self.tuning.no_compaction
            && self.tuning.tools.as_deref().is_some_and(|raw| {
                raw.split(',')
                    .any(|s| matches!(s.trim(), "compact" | "+compact"))
            })
        {
            return Err(conflict(
                "remove compact from --tools or omit --no-compaction",
            ));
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
                "--json applies to print mode, ACP connect, inspect, models, use, config, and access",
            ));
        }
        if matches!(self.cmd, Some(Command::Acp(AcpArgs { cmd: None }))) {
            if self.session.is_some() {
                return Err(conflict(
                    "ACP stores sessions by ID and does not accept --session",
                ));
            }
            if self.worktree {
                return Err(conflict(
                    "ACP uses the client workspace and does not support --worktree",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Args, Clone, Default)]
pub struct Tuning {
    /// Tool allowlist (omits MCP) or signed built-in changes (e.g. +subagent,-codemode).
    #[arg(
        help_heading = "Tools",
        short,
        long,
        value_name = "LIST",
        allow_hyphen_values = true
    )]
    pub tools: Option<String>,
    /// Built-in tool denylist, separated by commas.
    #[arg(help_heading = "Tools", long, value_name = "LIST")]
    pub exclude_tools: Option<String>,
    /// Disable all model-callable tools.
    #[arg(help_heading = "Tools", long, conflicts_with_all = ["tools", "exclude_tools", "read_only", "compaction_hints"])]
    pub no_tools: bool,
    /// Set model reasoning effort.
    #[arg(
        help_heading = "Model and context",
        long,
        visible_alias = "effort",
        value_enum,
        value_name = "LEVEL"
    )]
    pub thinking: Option<Thinking>,
    /// Set provider prompt cache retention (default: short).
    #[arg(help_heading = "Model and context", long, value_name = "none|short|long", value_parser = cache_retention)]
    pub cache_retention: Option<ion_ai::CacheRetention>,
    /// Limit output tokens per model request.
    #[arg(help_heading = "Model and context", long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_output: Option<u32>,
    /// Replace the built-in system prompt with text or a file.
    #[arg(help_heading = "Instructions", long, value_name = "TEXT_OR_PATH")]
    pub system_prompt: Option<String>,
    /// Append text or file contents to the system prompt.
    #[arg(help_heading = "Instructions", long, value_name = "TEXT_OR_PATH")]
    pub append_system_prompt: Option<String>,
    /// Discover a skill from this file or directory.
    #[arg(help_heading = "Instructions", long, value_name = "PATH")]
    pub skill: Vec<PathBuf>,
    /// Skip automatic discovery; still load explicit --skill paths.
    #[arg(help_heading = "Instructions", long)]
    pub no_skills: bool,
    /// Include informational context usage reminders.
    #[arg(help_heading = "Model and context", long, conflicts_with_all = ["no_compaction_hints", "no_compaction"])]
    pub compaction_hints: bool,
    /// Suppress context usage reminders.
    #[arg(help_heading = "Model and context", long)]
    pub no_compaction_hints: bool,
    /// Disable automatic compaction and the compact tool.
    #[arg(help_heading = "Model and context", long)]
    pub no_compaction: bool,
    /// Use this model to summarize earlier messages.
    #[arg(
        help_heading = "Model and context",
        long,
        value_name = "PROVIDER/MODEL"
    )]
    pub compaction_model: Option<String>,
    /// Set the context window used for compaction, or save it with `ion use`.
    #[arg(help_heading = "Model and context", long, value_name = "TOKENS", value_parser = clap::value_parser!(u64).range(1..))]
    pub context_window: Option<u64>,
}

impl Tuning {
    pub(crate) fn flags(&self) -> impl IntoIterator<Item = (bool, &'static str)> {
        [
            (self.tools.is_some(), "--tools"),
            (self.exclude_tools.is_some(), "--exclude-tools"),
            (self.no_tools, "--no-tools"),
            (self.thinking.is_some(), "--thinking"),
            (self.cache_retention.is_some(), "--cache-retention"),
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
    Max,
}

impl Thinking {
    pub fn effort(self) -> ion_ai::Effort {
        use ion_ai::Effort;

        match self {
            Self::Off => Effort::Off,
            Self::Minimal => Effort::Minimal,
            Self::Low => Effort::Low,
            Self::Medium => Effort::Medium,
            Self::High => Effort::High,
            Self::XHigh => Effort::XHigh,
            Self::Max => Effort::Max,
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Use `ion --resume` to choose a session, or `ion -- sessions` for a literal prompt.
    #[command(hide = true)]
    Sessions,
    /// Read a saved session by file path or ID.
    Inspect {
        #[arg(value_name = "PATH_OR_ID")]
        path: PathBuf,
        /// List delegated sessions and their file paths instead of the transcript.
        #[arg(long)]
        children: bool,
    },
    /// List providers and available models (offline by default).
    Models {
        /// Run ACP model discovery commands or open discovery sessions without prompting.
        #[arg(long)]
        refresh_acp: bool,
    },
    /// Save a provider and model as the default.
    Use(RouteArgs),
    /// Show or save default tool access for future launches.
    Access {
        /// full-access, workspace-write, or read-only.
        #[arg(value_name = "MODE")]
        mode: Option<ion_harness::Access>,
    },
    /// Show saved configuration, effective tools and context window without credentials.
    Config,
    /// Sign in to a provider or save an API key.
    Login(LoginArgs),
    /// Remove stored credentials from auth.json.
    Logout(LogoutArgs),
    /// Serve JSONL RPC over stdio.
    Rpc,
    /// Serve ACP v1 over stdio, or connect to an ACP agent.
    Acp(AcpArgs),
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
    /// Attach a PNG, JPEG, GIF or WebP to the first prompt. Repeat for multiple images (2 MiB total).
    #[arg(long, value_name = "PATH")]
    pub image: Vec<PathBuf>,
    /// Show the peer session's config options as JSON without sending a prompt.
    #[arg(long, conflicts_with_all = ["prompt", "image"])]
    pub list_options: bool,
    /// Select a peer session option. Repeat in order (model before thinking).
    #[arg(long, value_name = "ID=VALUE", value_parser = peer_option)]
    pub set: Vec<(String, String)>,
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
    /// Provider ID (openai-codex uses OAuth; others use an API key).
    pub provider: Option<String>,
    /// Print the Codex sign-in URL without opening it.
    #[arg(long, conflicts_with = "device_auth")]
    pub no_browser: bool,
    /// Sign in to Codex with a device code instead of a local callback.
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
    /// API format. New custom connections default to OpenAI Chat.
    #[arg(long, value_enum)]
    pub wire: Option<Wire>,
    /// API base URL, e.g. http://localhost:8080/v1. Omit to reuse a saved connection.
    #[arg(long, value_name = "URL", value_parser = endpoint)]
    pub endpoint: Option<String>,
    /// Environment variable name, not the key itself.
    #[arg(long, value_name = "VAR")]
    pub api_key_env: Option<String>,
    /// Override the output token limit field for Chat APIs.
    #[arg(long, value_name = "FIELD")]
    pub chat_token_field: Option<String>,
}

fn peer_option(s: &str) -> Result<(String, String), &'static str> {
    s.split_once('=')
        .filter(|(key, value)| {
            !key.is_empty() && !value.is_empty() && !s.contains(char::is_control)
        })
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .ok_or("expected ID=VALUE")
}

fn cache_retention(s: &str) -> Result<ion_ai::CacheRetention, serde_json::Error> {
    serde_json::from_value(s.into())
}

fn endpoint(s: &str) -> Result<String, &'static str> {
    Url::parse(s).map_err(|_| "invalid endpoint URL")?;
    Ok(s.into())
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Wire {
    Responses,
    #[value(hide = true)]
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
    fn json_diagnostic_includes_access() {
        let cli = Cli::try_parse_from(["ion", "--json"]).unwrap();
        assert!(
            cli.validate(false)
                .unwrap_err()
                .to_string()
                .contains("access")
        );
        Cli::try_parse_from(["ion", "access", "--json"])
            .unwrap()
            .validate(false)
            .unwrap();
    }

    #[test]
    fn shared_options_work_on_either_side_of_the_command() {
        for args in [
            [
                "ion",
                "--json",
                "use",
                "local",
                "test",
                "--context-window",
                "8192",
            ],
            [
                "ion",
                "--context-window",
                "8192",
                "use",
                "local",
                "test",
                "--json",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            cli.validate(true).unwrap();
            assert!(cli.json);
            assert_eq!(cli.tuning.context_window, Some(8192));
        }
    }

    fn advertises(help: &str, flag: &str) -> bool {
        help.lines().any(|line| {
            line.trim_start().starts_with('-') && line.split_whitespace().any(|word| word == flag)
        })
    }

    fn help(args: &[&str]) -> String {
        let err = Cli::try_parse_from(args).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        err.to_string()
    }

    #[test]
    fn local_help_only_lists_supported_options() {
        for name in ["use", "login", "logout", "models", "config", "inspect"] {
            let help = help(&["ion", name, "--help"]);
            for flag in [
                "--worktree",
                "--no-worktree",
                "--session",
                "--tools",
                "--model",
                "--cwd",
            ] {
                assert!(!advertises(&help, flag), "{name}: {help}");
            }
            assert_eq!(
                advertises(&help, "--json"),
                !matches!(name, "login" | "logout")
            );
            assert_eq!(advertises(&help, "--context-window"), name == "use");
        }
    }

    #[test]
    fn protocol_help_only_lists_supported_options() {
        let rpc = help(&["ion", "rpc", "--help"]);
        let acp = help(&["ion", "acp", "--help"]);
        let connect = help(&["ion", "acp", "connect", "--help"]);
        for flag in [
            "--continue",
            "--resume",
            "--recover-turn",
            "--allow-destination-change",
            "--models",
            "--fullscreen",
            "--review-bash",
        ] {
            for text in [&rpc, &acp, &connect] {
                assert!(!advertises(text, flag), "{flag}: {text}");
            }
        }
        for (flag, expected) in [
            ("--session", [true, false, false]),
            ("--worktree", [true, false, false]),
            ("--no-worktree", [true, true, false]),
            ("--tools", [true, true, false]),
            ("--model", [true, true, false]),
            ("--json", [false, false, true]),
            ("--cwd", [true, true, true]),
        ] {
            assert_eq!(
                [&rpc, &acp, &connect].map(|h| advertises(h, flag)),
                expected,
                "{flag}"
            );
        }
    }

    #[test]
    fn shared_protocol_options_parse_on_either_side_of_the_command() {
        for args in [
            &[
                "ion",
                "rpc",
                "--no-session",
                "--no-worktree",
                "--tools",
                "read",
            ][..],
            &[
                "ion",
                "--no-worktree",
                "--tools",
                "read",
                "rpc",
                "--no-session",
            ],
            &["ion", "acp", "--no-session", "--no-worktree", "--read-only"],
            &["ion", "--no-session", "--read-only", "acp", "--no-worktree"],
            &[
                "ion", "acp", "connect", "--json", "--cwd", ".", "--", "peer",
            ],
            &[
                "ion", "acp", "--cwd", ".", "connect", "--json", "--", "peer",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            cli.validate(false).unwrap();
        }
    }

    #[test]
    fn print_switch_and_terminator_leave_prompts_positional() {
        Cli::command().debug_assert();
        for (args, prompts) in [
            (&["ion", "-p"][..], &[][..]),
            (&["ion", "--print", "first", "second"], &["first", "second"]),
            (&["ion", "-p", "--", "inspect", "-x"], &["inspect", "-x"]),
            (&["ion", "-p", "--", "sessions"], &["sessions"]),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli.print && cli.cmd.is_none());
            assert_eq!(cli.prompts, prompts);
            cli.validate(true).unwrap();
        }
    }
}
