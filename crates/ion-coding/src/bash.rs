#[cfg(unix)]
mod capture;
#[cfg(unix)]
mod process;

use std::{path::PathBuf, time::Duration};

use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(not(unix))]
use ion_runtime::ToolOutput;
use ion_runtime::{Policy, Tool, ToolContext, ToolError, ToolFuture};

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
    command: String,
    timeout_secs: Option<f64>,
}

impl Tool for BashTool {
    // Every spawn goes through the sandbox launch seam, which enforces
    // the requested policy or hard-refuses; never a silent downgrade.
    fn supports_policy(&self, _: &Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        let mut id = crate::root_identity("ion-coding:bash:v1", &self.root);
        if let Some(hash) = self.env.fingerprint() {
            id.push_str(":env:");
            id.push_str(&hash);
        }
        id
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "bash",
            "Run a shell command and capture its stdout, stderr, and exit status. Host permissions follow the session execution policy; any sandbox is enforced at launch.",
            json!({
                "command": {"type": "string"},
                "timeout_secs": {"type": ["number", "null"], "exclusiveMinimum": 0}
            }),
            &["command"],
        )
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "timeout", "timeout_secs");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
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
            run(a.command, cwd, timeout, ctx, &self.env).await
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
) -> Result<ToolOutput, ToolError> {
    Err(ToolError::Failed(
        "bash requires Unix process groups".into(),
    ))
}
