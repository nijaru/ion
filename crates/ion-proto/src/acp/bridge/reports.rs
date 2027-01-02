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

#[derive(Default, Clone, Copy)]
enum Identity<'a> {
    #[default]
    Unspecified,
    Ion(&'a str),
    Mcp(&'a str),
    Foreign,
}

#[derive(Default)]
struct Report<'a> {
    kind: Option<&'a str>,
    identity: Identity<'a>,
    input: Option<&'a Value>,
    success: Option<bool>,
}

fn ion_name(name: &str) -> Option<&str> {
    name.strip_prefix("mcp__ion__")
        .or_else(|| name.strip_prefix("ion/"))
        .or_else(|| super::workspace(name).then_some(name))
}

fn title_identity(title: &str) -> Identity<'_> {
    if let Some(name) = title.strip_prefix("MCP Tool ") {
        return if super::workspace(name) {
            Identity::Mcp(name)
        } else {
            ion_name(name).map_or(Identity::Foreign, Identity::Ion)
        };
    }
    if let Some(name) = ion_name(title) {
        return Identity::Ion(name);
    }
    if title.starts_with("mcp__")
        || title.split_once('/').is_some_and(|(server, tool)| {
            !server.is_empty() && !tool.is_empty() && !server.contains(char::is_whitespace)
        })
    {
        return Identity::Foreign;
    }
    Identity::Unspecified
}

impl Report<'_> {
    fn candidates<'a>(&self, calls: &'a Calls) -> Option<(bool, bool, &'a [usize])> {
        let input = self.input?;
        let args = input.get("arguments").unwrap_or(input);
        let fields = args.as_object()?;
        if matches!(self.identity, Identity::Foreign) {
            return None;
        }
        let named = match (input.get("arguments"), input["name"].as_str()) {
            (Some(_), Some(name)) => Some(ion_name(name)?),
            _ => match self.identity {
                Identity::Ion(name) => Some(name),
                // A generic MCP title names an operation but no server. Never
                // infer bash from `execute` or spend a path-only match here.
                Identity::Mcp(name) => {
                    self.success?;
                    return Some((false, true, calls.inputs.get(&key((name, key(args))))?));
                }
                Identity::Foreign => return None,
                Identity::Unspecified => None,
            },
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
            // Later progress titles often describe status instead of the tool,
            // but an explicit foreign server name always rules out an Ion echo.
            if let Some(title) = ev.title {
                match (report.identity, title_identity(title)) {
                    (_, Identity::Foreign) => report.identity = Identity::Foreign,
                    (Identity::Unspecified, id) | (Identity::Mcp(_), id @ Identity::Ion(_)) => {
                        report.identity = id
                    }
                    _ => {}
                }
            }
            if let Some(input) = ev.input {
                // A later rawInput may contain only the arguments, dropping the
                // original server or qualified name. Never forget that evidence.
                if ["server", "serverName", "server_name"]
                    .iter()
                    .any(|field| input.get(field).is_some_and(|server| server != "ion"))
                    || input["name"].as_str().is_some_and(|name| {
                        matches!(title_identity(name), Identity::Foreign)
                            || (input.get("arguments").is_some() && ion_name(name).is_none())
                    })
                {
                    report.identity = Identity::Foreign;
                }
                report.input = Some(input);
            }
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
