#[cfg(unix)]
mod capture;
#[cfg(unix)]
mod process;

use std::{path::PathBuf, time::Duration};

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

impl Tool for BashTool {
    // Every spawn goes through the sandbox launch seam, which enforces
    // the requested policy or hard-refuses; never a silent downgrade.
    fn supports_policy(&self, _: &Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        let mut id = crate::root_identity("ion-coding:bash:v2", &self.root);
        if let Some(hash) = self.env.fingerprint() {
            id.push_str(":env:");
            id.push_str(&hash);
        }
        id
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "bash",
            "Run a command. Nonzero exit status is reported as failure. Run checks directly; appending echo $? masks failure. Set yield_ms (0–60000) to get a command_id if still running. Wait with {\"command_id\":\"<id>\"} (default 1000ms); add yield_ms:0 to poll, stdin for input (include newline; empty closes), or stop:true to request cancellation. Omit command and timeout_secs on follow-ups. Collect the final result; Running/Stopping are not verdicts. Up to eight outstanding; session close stops them.",
            json!({
                "command": {"type": ["string","null"]},
                "command_id": {"type": ["string","null"]},
                "yield_ms": {"type": ["integer","null"], "minimum":0,"maximum":60000},
                "stdin": {"type": ["string","null"], "maxLength":65536},
                "stop": {"type": ["boolean","null"]},
                "timeout_secs": {"type": ["number", "null"], "exclusiveMinimum": 0}
            }),
            &[],
        )
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "timeout", "timeout_secs");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            if a.yield_ms.is_some_and(|ms| ms > 60000)
                || a.stdin.as_ref().is_some_and(|s| s.len() > 65536)
            {
                return Err(ToolError::InvalidArgs(
                    "yield_ms exceeds 60000 or stdin exceeds 65536 bytes".into(),
                ));
            }
            let wait = a.yield_ms.map(Duration::from_millis);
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
            let command = a
                .command
                .filter(|_| a.stdin.is_none() && !a.stop.unwrap_or(false))
                .ok_or_else(|| {
                    ToolError::InvalidArgs(
                        "supply command to launch or command_id to interact".into(),
                    )
                })?;
            let timeout = a
                .timeout_secs
                .map(|n| {
                    Duration::try_from_secs_f64(n)
                        .ok()
                        .filter(|t| !t.is_zero())
                        .ok_or_else(|| {
                            ToolError::InvalidArgs(
                                "timeout must be positive and representable".into(),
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
