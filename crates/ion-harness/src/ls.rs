use std::{collections::BinaryHeap, fs, path::PathBuf};

use ion_agent::{Tool, ToolContext, ToolFuture, spawn_blocking};
use ion_ai::ToolSpec;
use ion_session::ReplayPolicy;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{args, file, paths, search::Output, spec};

#[derive(Debug, Clone, Default)]
pub struct LsTool {
    root: PathBuf,
}

impl LsTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self { root: cwd }
    }
}

#[derive(Deserialize)]
struct Args {
    path: Option<String>,
    limit: Option<usize>,
}

impl Tool for LsTool {
    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:ls:v2", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "ls",
            "List directory entries, including dotfiles.",
            json!({
                "path": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1}
            }),
            &[],
        )
    }

    fn parallel_group(&self) -> Option<&'static str> {
        Some(crate::FILE_READS)
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Idempotent
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let root = self.root.clone();
            spawn_blocking(move || {
                let path = paths::resolve_read(&root, &ctx.cwd, a.path.as_deref().unwrap_or("."))?;
                let mut out = Output::new(ctx.byte_budget, a.limit, 500)?;
                let max = a.limit.unwrap_or(500).min(ctx.byte_budget.min(crate::CAP));
                let mut entries = BinaryHeap::new();
                for entry in fs::read_dir(path)?.filter_map(Result::ok) {
                    file::check_cancel(&ctx.cancel)?;
                    if let Ok(meta) = entry.path().metadata() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        entries.push((name.to_lowercase(), name, meta.is_dir()));
                        if entries.len() > max + 1 {
                            entries.pop();
                        }
                    }
                }
                for (_, mut entry, dir) in entries.into_sorted_vec() {
                    if dir {
                        entry.push('/');
                    }
                    if !out.push(&entry) {
                        break;
                    }
                }
                Ok(out.finish("(empty directory)"))
            })
            .await
        })
    }
}
