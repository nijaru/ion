use std::collections::BTreeSet;

use crate::{
    CheckpointFiles, Entry, Record, ToolStatus, journal::tool_calls, transcript::call_paths,
};

use super::size;

const MODIFIED: &str = "\n\nRecorded edits and writes (recent successful calls):";
const READ: &str = "\n\nRecorded reads and searches (recent successful calls):";

// Only successful, paired calls count. A path quoted by the model, a private
// operator command or a rejected edit is not evidence of a file change.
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
        let current = records
            .iter()
            .rev()
            .filter_map(|record| {
                let Entry::ToolResult {
                    occ,
                    status: ToolStatus::Ok,
                    tool,
                    ..
                } = &record.entry
                else {
                    return None;
                };
                match tool.as_str() {
                    "write" | "edit" if modified => (),
                    "read" | "grep" | "find" | "ls" if !modified => (),
                    _ => return None,
                }
                let i = records.binary_search_by_key(&occ.seq, |r| r.seq).ok()?;
                let Entry::AssistantCommitted { msg, .. } = &records[i].entry else {
                    return None;
                };
                let (_, _, name, args) = tool_calls(occ.seq, msg).nth(usize::from(occ.idx))?;
                (name == tool).then(|| call_paths(name, args))
            })
            .flatten();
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
