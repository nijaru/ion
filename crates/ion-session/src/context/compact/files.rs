use std::collections::{BTreeMap, BTreeSet};

use crate::{Entry, Record, ToolStatus, journal::tool_calls};

const READ: &str = "Read Files";
const MODIFIED: &str = "Modified Files";

pub(super) fn collect(records: &[Record], prior: Option<&str>) -> (Vec<String>, Vec<String>) {
    let (mut read, mut modified) = lists(prior.unwrap_or_default());
    let mut pending = BTreeMap::new();
    for rec in records {
        match &rec.entry {
            Entry::AssistantCommitted { msg, .. } => {
                for (occ, _, name, args) in tool_calls(rec.seq, msg) {
                    let write = match name {
                        "read" | "grep" | "find" | "ls" => false,
                        "edit" | "write" => true,
                        _ => continue,
                    };
                    if let Some(path) = args
                        .get("path")
                        .and_then(|p| p.as_str())
                        .filter(|p| !p.is_empty())
                    {
                        pending.insert(occ, (write, path));
                    }
                }
            }
            Entry::ToolResult { occ, status, .. } => {
                if let Some((write, path)) = pending.remove(occ)
                    && *status == ToolStatus::Ok
                {
                    let paths = if write { &mut modified } else { &mut read };
                    paths.insert(path.to_owned());
                }
            }
            _ => {}
        }
    }
    (read.into_iter().collect(), modified.into_iter().collect())
}

fn lists(summary: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut read = BTreeSet::new();
    let mut modified = BTreeSet::new();
    let mut files = None;
    for line in summary.lines().map(str::trim) {
        match heading(line) {
            h if h.eq_ignore_ascii_case(READ) => files = Some(&mut read),
            h if h.eq_ignore_ascii_case(MODIFIED) => files = Some(&mut modified),
            _ if line.is_empty() => {}
            _ => {
                if let (Some(paths), Some(path)) = (files.as_deref_mut(), bullet(line)) {
                    let path = path.trim().trim_matches('`');
                    if !path.is_empty()
                        && !["none", "(none)", "n/a"]
                            .iter()
                            .any(|s| path.eq_ignore_ascii_case(s))
                    {
                        paths
                            .insert(serde_json::from_str(path).unwrap_or_else(|_| path.to_owned()));
                    }
                } else {
                    files = None;
                }
            }
        }
    }
    (read, modified)
}

fn heading(line: &str) -> &str {
    line.trim_matches(['#', '*', ':', ' '])
}

fn bullet(line: &str) -> Option<&str> {
    line.strip_prefix("- ").or_else(|| line.strip_prefix("* "))
}

pub(super) fn append(summary: &mut String, read: &[String], modified: &[String]) {
    let (seen_read, seen_modified) = lists(summary);
    for (header, paths, seen) in [(READ, read, seen_read), (MODIFIED, modified, seen_modified)] {
        let mut missing = String::new();
        for path in paths.iter().filter(|path| !seen.contains(*path)) {
            if let Ok(path) = serde_json::to_string(path) {
                missing.push_str("\n- ");
                missing.push_str(&path);
            }
        }
        if missing.is_empty() {
            continue;
        }
        let mut lines = summary.split_inclusive('\n');
        let mut end = 0;
        let found = lines.by_ref().any(|line| {
            end += line.len();
            heading(line.trim()).eq_ignore_ascii_case(header)
        });
        if found {
            end += lines
                .take_while(|line| bullet(line.trim()).is_some())
                .map(str::len)
                .sum::<usize>();
            end = summary[..end].trim_end_matches(['\r', '\n']).len();
            summary.insert_str(end, &missing);
        } else {
            summary.push_str("\n\n## ");
            summary.push_str(header);
            summary.push_str(&missing);
        }
    }
}
