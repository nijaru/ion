use std::collections::BTreeSet;

use crate::{CheckpointFiles, Entry, Record, ToolStatus, transcript::call_paths};

use super::size;

const MODIFIED: &str = "\n\nRecorded edits and writes (published paths):";
const READ: &str = "\n\nRecorded reads and searches (recent successful calls):";

// Successful reads use their requested scope. Modification requires a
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
        let current = super::evidence::observed(records).flat_map(|call| {
            let writes = call
                .evidence
                .published()
                .iter()
                .filter(move |_| modified)
                .map(String::as_str);
            let read = !modified
                && call.status == ToolStatus::Ok
                && matches!(call.tool, "read" | "grep" | "find" | "ls");
            writes.chain(call_paths(call.tool, call.args).filter(move |_| read))
        });
        let older = prior
            .into_iter()
            .flat_map(|p| if modified { &p.modified } else { &p.read });
        for path in current.chain(older.map(String::as_str)) {
            if path.len() > room || seen.contains(path) {
                continue;
            }
            // Charge escaped JSON bytes, including the heading only once.
            let header = if paths.is_empty() { heading } else { "" };
            let cost = size(&format!("{header}{}", bullet(path))).saturating_sub(2);
            if cost <= room {
                room -= cost;
                seen.insert(path);
                paths.push(path.to_owned());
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
