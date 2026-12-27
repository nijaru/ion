use ion_ai::{ImageData, Message};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::{ArtifactRef, Entry, OccurrenceId, OperatorCall, Record, Seq, ToolStatus};

mod output;
pub use output::OutputText;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId {
    pub seq: Seq,
    /// Zero for the primary item, admission sequence for a deferred steer,
    /// or the end sequence for a turn notice following those steers.
    pub sub: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    User(Message),
    Operator(String),
    Steer(Message),
    Peer {
        mail: crate::Mail,
        text: String,
    },
    Assistant(Message),
    Tool {
        call_id: String,
        evidence: crate::ToolEvidence,
        tool: String,
        operator: bool,
        target: Option<String>,
        status: ToolStatus,
        preview: String,
        artifact: Option<ArtifactRef>,
        images: Vec<ImageInfo>,
        children: Vec<ChildTool>,
    },
    Compaction {
        local_fallback: bool,
        covered_through: Seq,
        summary: String,
        pinned: Vec<String>,
    },
    Notice(String),
}

/// Total nested calls per root tool, across all depths.
pub const MAX_CHILDREN: usize = 128;
const MAX_CHILD_PREVIEW: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildTool {
    pub occ: OccurrenceId,
    pub tool: String,
    pub target: Option<String>,
    pub status: ToolStatus,
    pub preview: String,
}

/// Lowercase search text independently of layout and storage boundaries.
/// Both Greek sigma forms must compare alike even if a wrap splits a word.
pub fn search_case(c: char) -> std::char::ToLowercase {
    if c == 'ς' { 'σ' } else { c }.to_lowercase()
}

fn bounded_preview(text: &str) -> String {
    if text.len() <= MAX_CHILD_PREVIEW {
        return text.to_owned();
    }
    format!("{}…", &text[..text.floor_char_boundary(MAX_CHILD_PREVIEW)])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub media_type: String,
    pub bytes: usize,
}

impl From<&ImageData> for ImageInfo {
    fn from(img: &ImageData) -> Self {
        let bytes = img.data_b64.trim_end_matches('=').len().saturating_mul(3) / 4;
        Self {
            media_type: img.media_type.clone(),
            bytes,
        }
    }
}

pub(crate) fn operator_label(call: &OperatorCall) -> String {
    let prefix = if call.include_in_context { "!" } else { "!!" };
    // Job control is not a replayable shell draft. Keep stdin out of
    // history/search labels, even though the journal records the exact intent.
    if call.tool == "bash"
        && let Some(id) = call.args.get("command_id").and_then(Value::as_str)
    {
        let verb = match call.args.get("stdin").and_then(Value::as_str) {
            Some("") => "close input",
            Some(_) => "send input",
            None if call.args["stop"] == true => "request stop",
            None => "collect",
        };
        return format!("Command {id} · {verb}");
    }
    if call.tool == "bash"
        && let Some(command) = call.args.get("command").and_then(Value::as_str)
    {
        // A leading bang in a shared command must not become the local-only !! prefix.
        let space = if call.include_in_context && command.starts_with('!') {
            " "
        } else {
            ""
        };
        format!("{prefix}{space}{command}")
    } else {
        format!("{prefix}{} {}", call.tool, call.args)
    }
}

pub(crate) fn call_paths<'a>(tool: &str, args: &'a Value) -> impl Iterator<Item = &'a str> {
    let extra = (tool == "edit")
        .then(|| args.get("additional_files")?.as_array())
        .flatten();
    std::iter::once(args)
        .chain(extra.into_iter().flatten())
        .filter_map(|a| a.get("path")?.as_str())
        .filter(|s| !s.is_empty())
}

pub fn tool_target(tool: &str, args: &Value, cwd: Option<&std::path::Path>) -> Option<String> {
    let keys: &[&str] = match tool {
        "bash" if args.get("command").and_then(Value::as_str).is_none() => {
            let id = args.get("command_id")?.as_str()?.trim();
            let action = if args.get("stop").and_then(Value::as_bool) == Some(true) {
                "stop"
            } else if args.get("stdin").is_some_and(Value::is_string) {
                "send input"
            } else if args.get("yield_ms").and_then(Value::as_u64) == Some(0) {
                "poll"
            } else {
                "wait for"
            };
            return Some(format!(
                "{action} {}",
                bounded_target(id).replace(['\r', '\n'], "↵")
            ));
        }
        "grep" | "find" => {
            let pattern = args.get("pattern")?.as_str()?;
            return Some(match args.get("path").and_then(Value::as_str) {
                None | Some("" | ".") => single_line_target(pattern),
                Some(path) => single_line_target(&format!(
                    "{} in {}",
                    bounded_target(pattern),
                    bounded_target(path)
                )),
            });
        }
        "bash" => &["command"],
        "read" | "edit" | "write" | "ls" => {
            let mut paths = call_paths(tool, args).map(|path| path_target(path, cwd));
            let mut names = paths.next()?;
            let mut count = 1;
            for path in paths {
                count += 1;
                names.push_str(", ");
                names.push_str(&path);
                names = bounded_target(&names);
            }
            // Put the scope first so it survives clipping even on narrow screens.
            return Some(if count == 1 {
                names
            } else {
                bounded_target(&format!("{count} files: {names}"))
            });
        }
        "subagent" => &["action", "label", "prompt", "resume"],
        _ => &["path", "file_path", "command", "query", "url", "name"],
    };
    let text = keys
        .iter()
        .filter_map(|key| args.get(*key)?.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())?;
    // Shell scripts often begin with identical setup lines. Keep the final
    // command visible in both transcript rows and live reminders.
    if tool == "bash" {
        return Some(single_line_target(text));
    }
    Some(bounded_target(text.lines().next()?))
}

/// Display one path without using its shortened form for a later edit.
pub fn path_target(path: &str, cwd: Option<&std::path::Path>) -> String {
    let relative = cwd
        .and_then(|dir| std::path::Path::new(path).strip_prefix(dir).ok())
        .and_then(std::path::Path::to_str)
        .unwrap_or(path);
    single_line_target(if relative.is_empty() { "." } else { relative })
}

fn single_line_target(text: &str) -> String {
    let target = bounded_target(text);
    if target.contains(['\r', '\n']) {
        target.replace("\r\n", "\n").replace(['\r', '\n'], "↵")
    } else {
        target
    }
}

// Scan from both ends before flattening even a very large script.
fn bounded_target(text: &str) -> String {
    let Some((head, _)) = text.char_indices().nth(96) else {
        return text.to_owned();
    };
    let Some((last, ch)) = text[head..].char_indices().nth_back(64) else {
        return text.to_owned();
    };
    let tail = head + last + ch.len_utf8();
    format!("{}…{}", &text[..head], &text[tail..])
}

fn tool_preview(tool: &str, view: &str) -> String {
    if tool == "subagent"
        && let Ok(out) = serde_json::from_str::<Value>(view)
        && let Some(text) = out.get("text").and_then(Value::as_str)
    {
        return [
            out.get("error").and_then(Value::as_str),
            Some(text),
            out.get("outcome").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    }
    view.to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: ItemId,
    pub kind: ItemKind,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LiveTail {
    /// Transient only: never project a retry as assistant text or a tool call.
    pub retry: Option<RetryProgress>,
    /// The provisional text or reasoning hit its display cap, not a model stop.
    pub preview_limited: bool,
    pub text: String,
    pub reasoning: String,
    pub active_tools: Vec<ActiveTool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetryProgress {
    pub number: u8,
    pub limit: u8,
    pub refused: bool,
}

impl LiveTail {
    /// A result replaces only its own preview, even when sibling labels match.
    pub fn finish_tool(live: &mut Arc<Self>, occ: OccurrenceId) -> bool {
        let Some(i) = live
            .active_tools
            .iter()
            .position(|tool| tool.occ == Some(occ))
        else {
            return false;
        };
        if live.active_tools.len() == 1 && live.text.is_empty() && live.reasoning.is_empty() {
            *live = Arc::default();
        } else {
            Arc::make_mut(live).active_tools.remove(i);
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTool {
    /// Absent while the model is still generating the call.
    pub occ: Option<OccurrenceId>,
    pub label: String,
    pub output: String,
}

impl ActiveTool {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            occ: None,
            label: label.into(),
            output: String::new(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Transcript {
    items: Vec<Item>,
    reply: Option<usize>,
    live: Arc<LiveTail>,
    rev: Seq,
    steers: Vec<(Seq, Message)>,
    outstanding: usize,
    operator_sources: BTreeMap<ItemId, Seq>,
    pending_children: BTreeMap<OccurrenceId, Vec<ChildTool>>,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    /// The command that owns this result, even if both are separated by notices.
    pub fn operator_source(&self, result: ItemId) -> Option<ItemId> {
        self.operator_sources
            .get(&result)
            .map(|&seq| ItemId { seq, sub: 0 })
    }

    /// Original operator input, including the ! or !! marker, for a recorded result.
    pub fn operator_input(&self, result: ItemId) -> Option<&str> {
        let id = self.operator_source(result)?;
        let i = self.items.binary_search_by_key(&id, |item| item.id).ok()?;
        match &self.items[i].kind {
            ItemKind::Operator(input) => Some(input),
            _ => None,
        }
    }

    /// Paths actually published, even for a partial batch or a failed wrapper.
    pub fn change_paths(&self, result: ItemId) -> Option<&[String]> {
        let i = self
            .items
            .binary_search_by_key(&result, |item| item.id)
            .ok()?;
        match &self.items[i].kind {
            ItemKind::Tool { evidence, .. } if !evidence.published().is_empty() => {
                Some(evidence.published())
            }
            _ => None,
        }
    }

    fn pending_child(&mut self, occ: OccurrenceId) -> Option<(OccurrenceId, &mut ChildTool)> {
        self.pending_children.iter_mut().find_map(|(&root, calls)| {
            let i = calls.binary_search_by_key(&occ, |call| call.occ).ok()?;
            Some((root, &mut calls[i]))
        })
    }

    /// True until every call in the latest assistant step has a result.
    /// A live tool list can be empty between sequential calls in the same step.
    pub fn has_pending_tools(&self) -> bool {
        self.outstanding != 0
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Latest committed assistant reply, excluding textless intermediate steps.
    pub fn last_reply(&self) -> Option<&Message> {
        match &self.items[self.reply?].kind {
            ItemKind::Assistant(msg) => Some(msg),
            _ => unreachable!("only assistant commits set the reply index"),
        }
    }

    /// Durable instructions waiting for the next model input boundary.
    pub fn queued_steers(&self) -> impl ExactSizeIterator<Item = &Message> {
        self.steers.iter().map(|(_, msg)| msg)
    }

    pub fn live(&self) -> &LiveTail {
        &self.live
    }

    pub fn rev(&self) -> Seq {
        self.rev
    }

    pub fn set_live(&mut self, live: impl Into<Arc<LiveTail>>) {
        self.live = live.into();
    }

    pub fn apply(&mut self, rec: &Record) -> bool {
        self.apply_in(rec, None)
    }

    /// Shorten file targets for display without changing the recorded arguments.
    pub fn apply_in(&mut self, rec: &Record, cwd: Option<&std::path::Path>) -> bool {
        if rec.seq <= self.rev {
            return true;
        }
        if self.rev.0.checked_add(1) != Some(rec.seq.0) {
            return false;
        }

        if matches!(
            rec.entry,
            Entry::TurnStarted { .. } | Entry::TurnEnded { .. }
        ) {
            self.pending_children.clear();
            self.outstanding = 0;
        }

        // A deferred steer can share this revision, but never the result's evidence.
        let mut primary = ItemId {
            seq: rec.seq,
            sub: 0,
        };
        let kind = match &rec.entry {
            Entry::TurnStarted {
                origin: crate::PromptOrigin::Continuation,
                ..
            } => Some(ItemKind::Notice("Automatic task continuation".into())),
            Entry::TurnStarted { input, .. } => Some(ItemKind::User(input.clone())),
            Entry::OperatorStarted { call, .. } => Some(ItemKind::Operator(operator_label(call))),
            Entry::SteerAdmitted { input, .. } => {
                self.steers.push((rec.seq, input.clone()));
                None
            }
            Entry::AssistantCommitted { msg, stop, .. } => {
                self.outstanding = crate::journal::tool_calls(rec.seq, msg).count();
                self.live = Arc::default();
                // An empty final reply supersedes the previous answer; a tool-only step does not.
                if (self.outstanding == 0 && *stop == ion_ai::StopReason::EndTurn)
                    || msg
                        .parts
                        .iter()
                        .any(|p| p.text().is_some_and(|s| !s.trim().is_empty()))
                {
                    self.reply = Some(self.items.len());
                }
                Some(ItemKind::Assistant(msg.clone()))
            }
            Entry::ToolResult {
                call_id,
                evidence,
                tool,
                status,
                model_view,
                artifact,
                images,
                occ,
                ..
            } => {
                LiveTail::finish_tool(&mut self.live, *occ);
                self.outstanding = self.outstanding.saturating_sub(1);
                let source = self
                    .items
                    .binary_search_by_key(
                        &ItemId {
                            seq: occ.seq,
                            sub: 0,
                        },
                        |item| item.id,
                    )
                    .ok()
                    .map(|i| &self.items[i].kind);
                let target = match source {
                    Some(ItemKind::Assistant(msg)) => crate::journal::tool_calls(occ.seq, msg)
                        .nth(usize::from(occ.idx))
                        .and_then(|(_, _, _, args)| tool_target(tool, args, cwd)),
                    _ => None,
                };
                let operator = matches!(source, Some(ItemKind::Operator(_)));
                if operator {
                    self.operator_sources.insert(primary, occ.seq);
                }
                let children = self.pending_children.remove(occ).unwrap_or_default();
                Some(ItemKind::Tool {
                    call_id: call_id.clone(),
                    evidence: evidence.clone(),
                    tool: tool.clone(),
                    operator,
                    target,
                    status: *status,
                    preview: tool_preview(tool, model_view),
                    artifact: artifact.clone(),
                    images: images.iter().map(ImageInfo::from).collect(),
                    children,
                })
            }
            Entry::Compaction {
                local_fallback,
                covered_through,
                pinned,
                ..
            } => Some(ItemKind::Compaction {
                local_fallback: *local_fallback,
                covered_through: *covered_through,
                summary: rec.entry.checkpoint_text().unwrap_or_default(),
                pinned: pinned.clone(),
            }),
            Entry::TurnStopRequested { .. } => None,
            Entry::TurnEnded { outcome, .. } => {
                self.live = Arc::default();
                // A stop or failure can settle without a reply. Show accepted input
                // inside that turn, before its notice, in ascending ItemId order.
                if !self.steers.is_empty() {
                    self.flush_steers(rec.seq);
                    primary.sub = rec.seq.0;
                }
                match outcome {
                    crate::TurnOutcome::Completed => None,
                    crate::TurnOutcome::Stopped => Some(ItemKind::Notice("Turn stopped".into())),
                    crate::TurnOutcome::Failed(err) => Some(ItemKind::Notice(err.clone())),
                    crate::TurnOutcome::MaxTokens => {
                        Some(ItemKind::Notice("Output limit reached".into()))
                    }
                }
            }
            Entry::TurnResumed { .. } => {
                self.live = Arc::default();
                None
            }
            Entry::ChildToolIntent {
                parent, tool, args, ..
            } => {
                let root = self
                    .pending_child(*parent)
                    .map_or(*parent, |(root, _)| root);
                let calls = self.pending_children.entry(root).or_default();
                if calls.len() < MAX_CHILDREN {
                    calls.push(ChildTool {
                        occ: OccurrenceId {
                            seq: rec.seq,
                            idx: 0,
                        },
                        tool: tool.clone(),
                        target: tool_target(tool, args, cwd),
                        status: ToolStatus::Unknown,
                        preview: String::new(),
                    });
                }
                None
            }
            Entry::ChildToolObserved {
                occ,
                status,
                model_view,
                evidence,
                artifact,
                ..
            } => {
                self.pending_child(*occ).and_then(|(_, call)| {
                    call.status = *status;
                    call.preview = bounded_preview(model_view);
                    // A child publication owns a separate artifact and result
                    // revision. A wrapper can fail, omit it, or never return.
                    (!evidence.published().is_empty()).then(|| ItemKind::Tool {
                        call_id: format!("child:{}", occ.seq.0),
                        evidence: evidence.clone(),
                        tool: call.tool.clone(),
                        operator: false,
                        target: call.target.clone(),
                        status: *status,
                        preview: call.preview.clone(),
                        artifact: artifact.clone(),
                        images: vec![],
                        children: vec![],
                    })
                })
            }
            Entry::AgentMessage { mail, input, .. } => Some(ItemKind::Peer {
                mail: mail.clone(),
                text: input
                    .parts
                    .last()
                    .and_then(|p| p.text())
                    .unwrap_or_default()
                    .to_owned(),
            }),
            Entry::AgentReport {
                run,
                session,
                status,
                input,
                ..
            } => {
                let view = input
                    .parts
                    .last()
                    .and_then(|p| p.text())
                    .unwrap_or_default();
                Some(ItemKind::Tool {
                    call_id: run.clone(),
                    evidence: Default::default(),
                    tool: "subagent".into(),
                    operator: false,
                    target: Some(format!(
                        "Report · run {} · session {}",
                        &run[run.floor_char_boundary(run.len().saturating_sub(8))..],
                        session.short()
                    )),
                    status: *status,
                    preview: tool_preview("subagent", view),
                    artifact: None,
                    images: Vec::new(),
                    children: Vec::new(),
                })
            }
            Entry::OpenQuestions { .. }
            | Entry::MessageIntent { .. }
            | Entry::Delegated { .. }
            | Entry::TurnJoining { .. }
            | Entry::ToolIntent { .. }
            | Entry::AuthorityUpdated { .. }
            | Entry::SteeringApplied { .. }
            | Entry::ModelContext { .. }
            | Entry::ContextPruned { .. }
            | Entry::ModelSelected { .. }
            | Entry::ModelAborted { .. } => None,
        };
        if let Some(kind) = kind {
            self.items.push(Item { id: primary, kind });
        }
        // Pre-dispatch guidance precedes the reply. Later steering must not
        // split the reply or tool batch it interrupted.
        if self.outstanding == 0
            && matches!(
                rec.entry,
                Entry::AssistantCommitted {
                    stop: ion_ai::StopReason::EndTurn,
                    ..
                } | Entry::ToolResult { .. }
                    | Entry::SteeringApplied { .. }
                    | Entry::TurnResumed { .. }
            )
        {
            self.flush_steers(rec.seq);
        }
        self.rev = rec.seq;
        true
    }

    fn flush_steers(&mut self, seq: Seq) {
        self.items
            .extend(self.steers.drain(..).map(|(admitted, msg)| Item {
                id: ItemId {
                    seq,
                    sub: admitted.0,
                },
                kind: ItemKind::Steer(msg),
            }));
    }
}
