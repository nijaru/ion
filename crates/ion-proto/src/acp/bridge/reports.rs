//! ACP IDs do not identify MCP requests. Match at most one peer report per
//! committed local result, preferring named echoes over abbreviated ones.
use super::super::client::{SessionUpdate, ToolPhase};
use ion_agent::ToolFacts;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
};

pub(super) fn key(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

#[derive(Default)]
pub(super) struct Calls {
    // A full-input match and a target-only match spend the same occurrence.
    inputs: HashMap<u64, Vec<usize>>,
    targets: HashMap<u64, Vec<usize>>,
    outcomes: Vec<bool>,
}

impl Calls {
    pub fn observed(&mut self, tool: &str, args: u64, facts: &ToolFacts, success: bool) {
        let index = self.outcomes.len();
        self.outcomes.push(success);
        self.inputs
            .entry(key((tool, args)))
            .or_default()
            .push(index);
        let target = match facts {
            ToolFacts::Change(paths) | ToolFacts::Read { paths, .. } if paths.len() == 1 => {
                &paths[0]
            }
            ToolFacts::Command(cmd) => cmd,
            _ => return,
        };
        self.targets
            .entry(key((tool, target)))
            .or_default()
            .push(index);
    }
}

#[derive(Default)]
struct Report<'a> {
    kind: Option<&'a str>,
    name: Option<&'a str>,
    input: Option<&'a Value>,
    success: Option<bool>,
}

fn ion_name(name: &str) -> Option<&str> {
    name.strip_prefix("mcp__ion__")
        .or_else(|| name.strip_prefix("ion/"))
        .or_else(|| super::workspace(name).then_some(name))
}

impl Report<'_> {
    fn candidates<'a>(&self, calls: &'a Calls) -> Option<(bool, bool, &'a [usize])> {
        let input = self.input?;
        let args = input.get("arguments").unwrap_or(input);
        let fields = args.as_object()?;
        // An explicit MCP name from another server rules out an Ion echo,
        // even if the ACP kind and arguments happen to agree.
        let named = match (input.get("arguments"), input["name"].as_str()) {
            (Some(_), Some(name)) => Some(ion_name(name)?),
            _ => self.name,
        };
        let tool = match (named, self.kind) {
            (Some(name), _) => name,
            (_, Some("execute")) => "bash",
            (_, Some(kind @ ("edit" | "read" | "write"))) => kind,
            _ => return None,
        };
        if fields.is_empty() && named.is_none() {
            return None;
        }
        if let Some(indices) = calls.inputs.get(&key((tool, key(args)))) {
            return Some((named.is_some(), true, indices));
        }
        // Never collapse two distinct edits merely because they share a path.
        if fields.len() != 1 {
            return None;
        }
        let field = if tool == "bash" { "command" } else { "path" };
        let target = args[field].as_str()?;
        Some((
            named.is_some(),
            false,
            calls.targets.get(&key((tool, target)))?,
        ))
    }
}

#[derive(Default)]
pub(super) struct Reports {
    updates: Vec<SessionUpdate>,
    bytes: usize,
}

impl Reports {
    pub fn push(&mut self, update: SessionUpdate) -> bool {
        self.bytes = self
            .bytes
            .saturating_add(ion_ai::json_len(&update).unwrap_or(usize::MAX));
        if self.bytes > 8 * 1024 * 1024 || self.updates.len() >= 8192 {
            return false;
        }
        self.updates.push(update);
        true
    }

    pub fn unmatched(&mut self, calls: &Calls) -> Vec<SessionUpdate> {
        // A status-only update can contradict an otherwise plausible echo.
        let mut reports = Vec::new();
        let mut by_id = HashMap::new();
        for ev in self.updates.iter().filter_map(SessionUpdate::tool) {
            let index = *by_id.entry(ev.id).or_insert_with(|| {
                reports.push((ev.id, Report::default()));
                reports.len() - 1
            });
            let report = &mut reports[index].1;
            report.kind = ev.kind.or(report.kind);
            // Later progress titles often describe status instead of the tool.
            report.name = report.name.or_else(|| ev.title.and_then(ion_name));
            report.input = ev.input.or(report.input);
            match ev.phase {
                ToolPhase::Completed => report.success = Some(true),
                ToolPhase::Failed => report.success = Some(false),
                _ => (),
            }
        }
        let mut candidates: Vec<_> = reports
            .into_iter()
            .filter_map(|(id, report)| {
                let (named, exact, indices) = report.candidates(calls)?;
                Some((
                    (!named, !exact, report.success.is_none()),
                    id,
                    report.success,
                    indices,
                ))
            })
            .collect();
        candidates.sort_by_key(|c| c.0);
        let mut used = vec![false; calls.outcomes.len()];
        let mut echoes = HashSet::new();
        for (_, id, success, indices) in candidates {
            if let Some(&i) = indices
                .iter()
                .find(|&&i| !used[i] && success.is_none_or(|ok| ok == calls.outcomes[i]))
            {
                used[i] = true;
                echoes.insert(id.to_owned());
            }
        }
        self.updates
            .retain(|u| u.tool().is_none_or(|ev| !echoes.contains(ev.id)));
        std::mem::take(&mut self.updates)
    }
}
