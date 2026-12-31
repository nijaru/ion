use std::collections::BTreeSet;

use crate::{CheckpointFiles, Entry, Record, ToolFacts, ToolStatus};

use super::size;

const MODIFIED: &str = "\n\nRecorded edits and writes (published paths):";
const READ: &str = "\n\nRecorded reads and searches (recent successful calls):";

// A spelling substitution supersedes the requested scope. Modification requires a
// publication receipt, and a failed batch can have a published prefix.
pub(super) fn collect(
    records: &[Record],
    prior: Option<&Record>,
    mut room: usize,
) -> CheckpointFiles {
    let prior = match prior.map(|r| &r.entry) {
        Some(Entry::Compaction { files, .. }) => Some(files),
        _ => None,
    };
    let mut files = CheckpointFiles::default();
    for (modified, heading, paths) in [
        (true, MODIFIED, &mut files.modified),
        (false, READ, &mut files.read),
    ] {
        let mut seen = BTreeSet::new();
        let mut add = |path: &str| {
            if path.len() > room || seen.contains(path) {
                return;
            }
            // Charge escaped JSON bytes, including the heading only once.
            let header = if paths.is_empty() { heading } else { "" };
            let cost = size(&format!("{header}{}", bullet(path))).saturating_sub(2);
            if cost <= room {
                room -= cost;
                seen.insert(path.to_owned());
                paths.push(path.to_owned());
            }
        };
        for call in super::evidence::observed(records) {
            let scope = if modified {
                call.evidence.published()
            } else if call.status == ToolStatus::Ok
                && let ToolFacts::Read { paths, .. } = call.facts.as_ref()
            {
                call.evidence.read_paths(paths)
            } else {
                continue;
            };
            for path in scope {
                add(path);
            }
        }
        if let Some(prior) = prior {
            for path in if modified {
                &prior.modified
            } else {
                &prior.read
            } {
                add(path);
            }
        }
    }
    files
}

fn bullet(path: &str) -> String {
    format!("\n- {}", serde_json::Value::String(path.to_owned()))
}

impl CheckpointFiles {
    pub(super) fn render(&self) -> String {
        let mut out = String::new();
        for (heading, paths) in [(MODIFIED, &self.modified), (READ, &self.read)] {
            if !paths.is_empty() {
                out.push_str(heading);
                for path in paths {
                    out.push_str(&bullet(path));
                }
            }
        }
        out
    }
}
