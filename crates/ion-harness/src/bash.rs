#[cfg(unix)]
mod capture;
#[cfg(unix)]
pub(crate) mod guard;
#[cfg(unix)]
mod process;

use regex::RegexSet;
use std::{path::PathBuf, sync::LazyLock, time::Duration};

use ion_ai::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(not(unix))]
use ion_agent::ToolOutput;
use ion_agent::{Policy, Tool, ToolContext, ToolError, ToolFuture};

use super::{args, path, spec};

#[derive(Debug, Clone, Default)]
pub struct BashTool {
    root: PathBuf,
    env: crate::ChildEnv,
}

// Capture and compact display prefer the first concrete cause over a
// runner banner or trailing summary. A higher index is more specific.
const RULES: [&str; 3] = [
    r"(?i-u)^\s*(?:fail(?:ed)?(?:\s|:|$)|--- FAIL:|traceback \()|\.\.\. FAILED\s*$",
    r"(?i-u)^\s*(?:\[error\]|(?:fatal )?error:|fatal:)|: (?:command not found|no such file or directory|permission denied)\b",
    r"(?ix-u)
        \berror\[[a-z]\d+\] | \bpanicked\ at\b | \bpanic:
        | \bassertion(?:error|\ failed)\b | \b\w+(?:error|exception):
        | :\d+(?::\d+)?:\ (?:fatal\ )?error\b | \berror\ (?:ts|cs)\d+:",
];

fn diagnostic_rank(line: &str, best: usize) -> usize {
    #[expect(clippy::expect_used, reason = "fixed diagnostic patterns")]
    static PATTERNS: LazyLock<RegexSet> =
        LazyLock::new(|| RegexSet::new(RULES).expect("valid diagnostic patterns"));
    if best == RULES.len() {
        return best;
    }
    PATTERNS
        .matches(line)
        .iter()
        .next_back()
        .map_or(0, |i| i + 1)
}

impl BashTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self::with_scrub_env(cwd, Vec::new())
    }

    pub fn with_scrub_env(cwd: PathBuf, scrub_env: Vec<String>) -> Self {
        Self::with_env(cwd, crate::ChildEnv::new(Vec::new(), scrub_env))
    }

    pub fn with_env(root: PathBuf, env: crate::ChildEnv) -> Self {
        Self { root, env }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: Option<String>,
    command_id: Option<String>,
    yield_ms: Option<u64>,
    stdin: Option<String>,
    stop: Option<bool>,
    timeout_secs: Option<f64>,
}

const STDIN_LIMIT: usize = 65_536;

fn yield_wait(ms: u64) -> Duration {
    Duration::from_millis(ms.min(60_000))
}

#[test]
fn yield_wait_caps_only_long_waits() {
    for (requested, actual) in [(0, 0), (59_999, 59_999), (60_000, 60_000), (70_000, 60_000)] {
        assert_eq!(yield_wait(requested), Duration::from_millis(actual));
    }
}

impl Tool for BashTool {
    fn command_controls(&self) -> bool {
        true
    }

    fn facts(&self, args: &Value) -> ion_session::ToolFacts {
        use ion_session::{ToolFacts, transcript::bounded_target};
        let Some(id) = args.get("command_id").and_then(Value::as_str) else {
            return args
                .get("command")
                .and_then(Value::as_str)
                .map_or(ToolFacts::Other, |cmd| ToolFacts::Command(cmd.into()));
        };
        // Job control isn't a replayable draft. Keep stdin out of history and search labels.
        let (action, verb) = if args["stop"] == true {
            ("stop", "request stop")
        } else if let Some(input) = args["stdin"].as_str() {
            let action = if input.is_empty() {
                "close input"
            } else {
                "send input"
            };
            (action, action)
        } else if args["yield_ms"].as_u64() == Some(0) {
            ("poll", "collect")
        } else {
            ("wait for", "collect")
        };
        ToolFacts::Control {
            id: id.into(),
            target: format!(
                "{action} {}",
                bounded_target(id.trim()).replace(['\r', '\n'], "↵")
            ),
            operator_label: format!("Command {id} · {verb}"),
        }
    }

    // Every spawn goes through the sandbox launch seam, which enforces
    // the requested policy or hard-refuses; never a silent downgrade.
    fn supports_policy(&self, _: &Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        let mut id = crate::root_identity("ion-coding:bash:v3", &self.root);
        if let Some(hash) = self.env.fingerprint() {
            id.push_str(":env:");
            id.push_str(&hash);
        }
        id
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "bash",
            "Run a shell command. Nonzero exit fails. If still running, collect by command_id. Send stdin with newline (empty closes) or stop:true to request cancellation. Session close stops jobs. Limits: 8 active, 16 handles.",
            json!({
                "command": {"type": ["string","null"]},
                "command_id": {"type": ["string","null"]},
                "yield_ms": {"type": ["integer","null"], "minimum":0, "description":"Wait up to 60000 ms; 0 polls. On launch, omit to wait for exit with stdin from /dev/null (immediate EOF). Setting yield_ms keeps an interactive stdin pipe open: readers wait for input or EOF sent via command_id and stdin. Follow-ups default to 1s."},
                "stdin": {"type": ["string","null"], "description":format!("Send up to {STDIN_LIMIT} UTF-8 bytes per call. An empty string closes stdin.")},
                "stop": {"type": ["boolean","null"]},
                "timeout_secs": {"type": ["number", "null"], "exclusiveMinimum": 0, "description":"Runtime limit in seconds, set at launch. No default."}
            }),
            &[],
        )
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "cmd", "command");
        crate::rename_arg(args, "timeout", "timeout_secs");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            if a.stdin.as_ref().is_some_and(|s| s.len() > STDIN_LIMIT) {
                return Err(ToolError::InvalidArgs(format!(
                    "stdin exceeds {STDIN_LIMIT} UTF-8 bytes"
                )));
            }
            let wait = a.yield_ms.map(yield_wait);
            if let Some(id) = a.command_id {
                let stop = a.stop.unwrap_or(false);
                if a.command.is_some() || a.timeout_secs.is_some() {
                    return Err(ToolError::InvalidArgs(
                        r#"Omit command and timeout_secs. To wait, send only {"command_id":"<id>"}."#.into(),
                    ));
                }
                if stop && a.stdin.is_some() {
                    return Err(ToolError::InvalidArgs(
                        "Cannot send stdin and stop a command together".into(),
                    ));
                }
                return ctx
                    .interact_command(&id, a.stdin, stop, wait.unwrap_or(Duration::from_secs(1)))
                    .await;
            }
            if a.stdin.is_some() || a.stop.unwrap_or(false) {
                return Err(ToolError::InvalidArgs(
                    "stdin and stop require a command_id. Launch with command and yield_ms first."
                        .into(),
                ));
            }
            let command = a.command.ok_or_else(|| {
                ToolError::InvalidArgs("Supply command to launch or command_id to interact.".into())
            })?;
            let timeout = a
                .timeout_secs
                .map(|n| {
                    Duration::try_from_secs_f64(n)
                        .ok()
                        .filter(|t| !t.is_zero())
                        .ok_or_else(|| {
                            ToolError::InvalidArgs(
                                "timeout_secs must be a positive, representable duration in seconds".into(),
                            )
                        })
                })
                .transpose()?;
            let cwd = path(&self.root, &ctx, std::path::Path::new(""));
            run(command, cwd, timeout, ctx, &self.env, wait).await
        })
    }
}

#[cfg(unix)]
use process::run;

#[cfg(not(unix))]
async fn run(
    _: String,
    _: PathBuf,
    _: Option<Duration>,
    _: ToolContext,
    _: &crate::ChildEnv,
    _: Option<Duration>,
) -> Result<ToolOutput, ToolError> {
    Err(ToolError::Failed(
        "bash requires Unix process groups".into(),
    ))
}
