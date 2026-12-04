//! Paged inspection of canonical saved facts and the current live transcript.
mod document;

use crate::keybindings::KeyAction;
use crate::presentation_style::Theme;
use crate::tool_output::delegation::{TaskTarget, detail_target};
use crate::transcript_render::{
    ContentRoot,
    activity::{kind_label, state_label},
};
use document::{Anchor, Document, Field};
use ion_core::{
    AgentEvent, ArtifactRef, LiveTranscript, ToolActivityKind, ToolOccurrence, TranscriptActivity,
    TranscriptActivityIdentity, TranscriptItem, TranscriptSource,
};
use ratatui::text::Line;
use std::{collections::BTreeMap, num::NonZeroUsize};

const PAGE_ENTRIES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKey {
    Fact(TranscriptSource),
    Tool(TranscriptActivityIdentity),
    // There is one removable response overlay. Its identity is retired at
    // restart/gap boundaries, before a new response can occupy that overlay.
    Provisional,
    Heading,
    Notice(usize),
}

#[derive(Clone, Copy)]
struct Boundary {
    entry: EntryKey,
    previous: Option<EntryKey>,
}

type ToolSelection = (NonZeroUsize, TranscriptActivityIdentity);

#[derive(Clone, Copy, Default)]
enum Target {
    #[default]
    Conversation,
    Tool(ToolSelection),
    Shell(TranscriptSource),
}

#[derive(Default)]
pub struct DetailView {
    target: Target,
    through: Option<Boundary>,
    anchor: Option<Anchor>,
    hunk_aligned: bool,
    initial_target: Option<EntryKey>,
    viewport: usize,
    page: Option<Page>,
}

struct Page {
    revision: u64,
    width: usize,
    theme: Theme,
    end: usize,
    total: usize,
    before: Option<Boundary>,
    later: Option<Boundary>,
    last: Option<Boundary>,
    document: Document,
    evidence: Option<String>,
    adjacent_tools: [Option<ToolSelection>; 2],
    child_task: Option<TaskTarget>,
    capture_tool: Option<ToolOccurrence>,
}

impl Page {
    fn single(revision: u64, width: usize, theme: &Theme, document: Document) -> Self {
        Self {
            revision,
            width,
            theme: theme.clone(),
            end: 1,
            total: 1,
            before: None,
            later: None,
            last: None,
            document,
            evidence: None,
            adjacent_tools: [None, None],
            child_task: None,
            capture_tool: None,
        }
    }
}

enum Entry<'a> {
    Item(&'a TranscriptItem),
    Tool(&'a TranscriptActivity),
    Thinking(&'a ion_core::GroupThinking),
}

impl Entry<'_> {
    fn key(&self) -> EntryKey {
        match self {
            Self::Item(item) => item.source().map_or(EntryKey::Provisional, EntryKey::Fact),
            Self::Tool(activity) => EntryKey::Tool(activity.identity),
            Self::Thinking(note) => EntryKey::Fact(note.source),
        }
    }

    fn contains(&self, key: EntryKey) -> bool {
        fn contains(activity: &TranscriptActivity, identity: TranscriptActivityIdentity) -> bool {
            activity.identity == identity
                || activity
                    .children
                    .iter()
                    .any(|child| contains(child, identity))
        }
        self.key() == key
            || matches!((self, key), (Self::Tool(activity), EntryKey::Tool(identity)) if contains(activity, identity))
    }
}

impl DetailView {
    pub fn new(tool: Option<ToolSelection>) -> Self {
        Self {
            target: tool.map_or(Target::Conversation, Target::Tool),
            ..Self::default()
        }
    }

    pub(crate) fn shell(source: TranscriptSource) -> Self {
        Self {
            target: Target::Shell(source),
            ..Self::default()
        }
    }

    pub(crate) fn at_source(source: TranscriptSource) -> Self {
        Self {
            initial_target: Some(EntryKey::Fact(source)),
            ..Self::default()
        }
    }

    pub(crate) fn at_activity(activity: TranscriptActivityIdentity) -> Self {
        Self {
            initial_target: Some(EntryKey::Tool(activity)),
            ..Self::default()
        }
    }

    /// Prepare one committed result without enumerating the surrounding transcript.
    pub(crate) fn prepare_recorded(
        &mut self,
        evidence: &ion_core::ToolEvidence,
        width: usize,
        theme: &Theme,
    ) {
        let width = width.max(1);
        if self
            .page
            .as_ref()
            .is_some_and(|page| page.width == width && &page.theme == theme)
        {
            return;
        }
        self.target = Target::Tool((evidence.number, evidence.activity.identity));
        let mut document = Document::new(theme);
        let number = evidence.number.to_string();
        document.activity(&evidence.activity, &number, width);
        let mut page = Page::single(0, width, theme, document);
        page.evidence = Some(format_activity(&number, &evidence.activity));
        page.child_task = detail_target(&evidence.activity);
        self.page = Some(page);
    }

    /// Canonical refresh invalidates measurement, not the reader's source point.
    pub fn invalidate(&mut self) {
        self.page = None;
    }

    pub(crate) fn commit_response(&mut self, live: &LiveTranscript, event: &AgentEvent) {
        if let Some(boundary) = &mut self.through
            && boundary.entry == EntryKey::Provisional
        {
            let source = live.provisional_item_index().and_then(|index| {
                let TranscriptItem::Assistant(message) = &live.projection().items[index] else {
                    unreachable!("the provisional response is an assistant message")
                };
                live.committed_part_source(event, message.parts.len().checked_sub(1)?)
            });
            if let Some(source) = source {
                boundary.entry = EntryKey::Fact(source);
            } else {
                self.through = boundary.previous.map(|entry| Boundary {
                    entry,
                    previous: None,
                });
            }
        }
        if let Some(anchor) = &mut self.anchor
            && anchor.entry == EntryKey::Provisional
        {
            let part = match anchor.point.map(|point| point.root) {
                Some(ContentRoot::Part(part)) => part,
                _ => 0,
            };
            if let Some(source) = live.committed_part_source(event, part) {
                anchor.entry = EntryKey::Fact(source);
                if let Some(point) = &mut anchor.point
                    && matches!(point.root, ContentRoot::Part(_))
                {
                    point.root = ContentRoot::Part(0);
                }
            } else {
                self.discard_provisional();
            }
        }
    }

    pub(crate) fn discard_provisional(&mut self) {
        if let Some(boundary) = self.through
            && boundary.entry == EntryKey::Provisional
        {
            self.through = boundary.previous.map(|entry| Boundary {
                entry,
                previous: None,
            });
        }
        if let Some(anchor) = &mut self.anchor
            && anchor.entry == EntryKey::Provisional
        {
            anchor.entry = anchor.previous.unwrap_or(EntryKey::Heading);
            anchor.field = Field::Heading;
            anchor.point = None;
            anchor.previous = None;
        }
    }

    pub(crate) fn navigate(&mut self, action: KeyAction) {
        let Some(page) = &self.page else { return };
        match action {
            KeyAction::DetailUp => self.scroll_by(-1),
            KeyAction::DetailDown => self.scroll_by(1),
            KeyAction::PageUp => self.scroll_by(-(self.viewport.saturating_sub(2).max(1) as isize)),
            KeyAction::PageDown => self.scroll_by(self.viewport.saturating_sub(2).max(1) as isize),
            KeyAction::DetailStart => self.scroll_by(isize::MIN),
            KeyAction::DetailEnd => self.scroll_by(isize::MAX),
            KeyAction::PreviousHunk | KeyAction::NextHunk => {
                self.jump_hunk(action == KeyAction::NextHunk);
            }
            KeyAction::Earlier | KeyAction::Later if matches!(self.target, Target::Tool(_)) => {
                if let Some(tool) = page.adjacent_tools[usize::from(action == KeyAction::Later)] {
                    *self = Self::new(Some(tool));
                }
            }
            KeyAction::Earlier if page.before.is_some() => {
                self.through = page.before;
                self.anchor = None;
                self.hunk_aligned = false;
                self.invalidate();
            }
            KeyAction::Later if matches!(self.target, Target::Conversation) => {
                self.through = page.later;
                self.anchor = None;
                self.hunk_aligned = false;
                self.invalidate();
            }
            _ => {}
        }
    }

    fn jump_hunk(&mut self, forward: bool) {
        let Some(page) = &self.page else { return };
        let top = self.top(page, self.viewport);
        let hunks = &page.document.hunks;
        let target = if forward {
            hunks.get(hunks.partition_point(|row| *row <= top))
        } else {
            hunks[..hunks.partition_point(|row| *row < top)].last()
        };
        if let Some(&row) = target {
            self.anchor = Some(page.document.anchor(row));
            self.hunk_aligned = true;
            if matches!(self.target, Target::Conversation) {
                self.through = page.last;
            }
        }
    }

    pub(crate) fn at_page_edge(&self, later: bool) -> bool {
        self.page.as_ref().is_some_and(|page| {
            if later {
                page.end == page.total
            } else {
                page.before.is_none()
            }
        })
    }

    pub(crate) fn top_source(&self) -> Option<TranscriptSource> {
        let page = self.page.as_ref()?;
        match page.document.anchor(self.top(page, self.viewport)).entry {
            EntryKey::Fact(source) => Some(source),
            _ => None,
        }
    }

    fn top(&self, page: &Page, height: usize) -> usize {
        // Put an explicit hunk jump at the top even when a short patch fits
        // on one screen or the final hunk has little content after it.
        let limit = if self.hunk_aligned {
            page.document.len.saturating_sub(1)
        } else {
            page.document.len.saturating_sub(height.max(1))
        };
        // Single results start at their heading. Only the unfocused
        // conversation view follows the tail until the reader moves away.
        self.anchor.as_ref().map_or_else(
            || {
                if matches!(self.target, Target::Conversation) {
                    limit
                } else {
                    0
                }
            },
            |anchor| page.document.locate(anchor).min(limit),
        )
    }

    pub(crate) fn hunk_aligned(&self) -> bool {
        self.hunk_aligned
    }

    /// Positive movement reads newer rows; only deliberate navigation replaces
    /// the source point. Measurement/clamping never accumulates reflow drift.
    pub(crate) fn scroll_by(&mut self, movement: isize) {
        let Some(page) = &self.page else { return };
        let top = self.top(page, self.viewport);
        let limit = page.document.len.saturating_sub(self.viewport.max(1));
        // When a hunk starts below the normal scroll limit, scroll up from
        // that row without snapping. End explicitly restores the bottom view.
        let ceiling = if movement == isize::MAX {
            limit
        } else {
            limit.max(top)
        };
        let next = top.saturating_add_signed(movement).min(ceiling);
        if movement > 0
            && next == limit
            && matches!(self.target, Target::Conversation)
            && page.end == page.total
        {
            self.anchor = None;
            self.through = None;
            self.hunk_aligned = false;
        } else if next != top {
            self.anchor = Some(page.document.anchor(next));
            self.hunk_aligned = next > limit;
            if movement < 0 && matches!(self.target, Target::Conversation) {
                self.through = page.last;
            }
        }
    }

    /// Bounded extraction and navigation share the measured source layout.
    pub(crate) fn window_rows(&mut self, height: usize) -> impl Iterator<Item = &Line<'static>> {
        self.viewport = height;
        let page = self.page.as_ref().expect("prepare precedes display");
        page.document.window(self.top(page, height), height)
    }

    #[cfg(test)]
    pub(crate) fn window(&mut self, height: usize) -> Vec<String> {
        self.window_rows(height).map(ToString::to_string).collect()
    }

    #[cfg(test)]
    pub fn prepare<'a>(
        &mut self,
        items: impl Iterator<Item = &'a TranscriptItem>,
        notices: &[String],
        revision: u64,
        width: usize,
    ) {
        self.prepare_themed(items, notices, revision, width, &Theme::default());
    }

    pub(crate) fn prepare_themed<'a>(
        &mut self,
        items: impl Iterator<Item = &'a TranscriptItem>,
        notices: &[String],
        revision: u64,
        width: usize,
        theme: &Theme,
    ) {
        self.prepare_source(items, notices, revision, width, theme, None);
    }

    pub(crate) fn prepare_committed_page<'a>(
        &mut self,
        items: impl Iterator<Item = &'a TranscriptItem>,
        tool_starts: &BTreeMap<u64, usize>,
        width: usize,
        theme: &Theme,
    ) {
        self.prepare_source(items, &[], 0, width, theme, Some(tool_starts));
    }

    fn prepare_source<'a>(
        &mut self,
        mut items: impl Iterator<Item = &'a TranscriptItem>,
        notices: &[String],
        revision: u64,
        width: usize,
        theme: &Theme,
        tool_starts: Option<&BTreeMap<u64, usize>>,
    ) {
        let width = width.max(1);
        if self.page.as_ref().is_some_and(|page| {
            page.revision == revision && page.width == width && &page.theme == theme
        }) {
            return;
        }
        if let Target::Shell(source) = self.target {
            let mut document = Document::new(theme);
            let shell = items.find_map(|item| match item {
                TranscriptItem::UserShell(shell) if shell.source == source => Some(shell),
                _ => None,
            });
            if let Some(shell) = shell {
                document.shell(shell, width);
            } else {
                document.generated(
                    EntryKey::Fact(source),
                    Field::Heading,
                    "Shell result not found",
                    width,
                );
            }
            self.page = Some(Page::single(revision, width, theme, document));
            return;
        }
        // Build a layout from references into the inspector's source document.
        let entries = entries(items).collect::<Vec<_>>();
        let total = entries.len();
        if let Some(target) = self.initial_target.take() {
            let entry = entries
                .iter()
                .find(|entry| entry.key() == target)
                .or_else(|| {
                    entries.iter().find(|entry| match (target, entry.key()) {
                        (
                            EntryKey::Fact(source),
                            EntryKey::Tool(TranscriptActivityIdentity::Tool(tool)),
                        ) => tool.assistant_entry == source.entry,
                        (EntryKey::Fact(source), EntryKey::Fact(fact)) => {
                            fact.entry == source.entry
                        }
                        (
                            EntryKey::Tool(TranscriptActivityIdentity::Child { parent, .. }),
                            EntryKey::Tool(TranscriptActivityIdentity::Tool(tool)),
                        ) => parent == tool,
                        _ => false,
                    })
                });
            let key = entry.map(Entry::key);
            if let Some(entry) = key {
                self.anchor = Some(Anchor {
                    entry,
                    field: Field::Heading,
                    point: None,
                    previous: None,
                });
            }
        }
        if (self
            .anchor
            .as_ref()
            .is_some_and(|anchor| anchor.entry == EntryKey::Provisional)
            || self
                .through
                .is_some_and(|boundary| boundary.entry == EntryKey::Provisional))
            && !entries
                .iter()
                .any(|entry| entry.key() == EntryKey::Provisional)
        {
            self.discard_provisional();
        }
        let mut end = self
            .through
            .and_then(|boundary| {
                entries
                    .iter()
                    .position(|entry| entry.key() == boundary.entry)
                    .map(|index| index + 1)
            })
            .unwrap_or(total);
        let mut start = end.saturating_sub(PAGE_ENTRIES);
        if let Some(anchor) = &self.anchor
            && let Some(index) = entries
                .iter()
                .position(|entry| entry.contains(anchor.entry))
            && !(start..end).contains(&index)
        {
            // Appending to an earlier open group can move the selected entry
            // out of a numeric page. Keep its identity inside a bounded page.
            end = (index + PAGE_ENTRIES).min(total);
            start = end.saturating_sub(PAGE_ENTRIES);
        }
        let boundary = |index: usize| Boundary {
            entry: entries[index].key(),
            previous: index.checked_sub(1).map(|index| entries[index].key()),
        };
        let before = start.checked_sub(1).map(boundary);
        let later_end = end.saturating_add(PAGE_ENTRIES).min(total);
        let later = (later_end < total).then(|| boundary(later_end - 1));
        let last = end.checked_sub(1).map(boundary);
        let mut document = Document::new(theme);
        let mut evidence = None;
        let mut adjacent_tools = [None, None];
        let mut child_task = None;
        let mut capture_tool = None;
        if let Target::Tool((number, identity)) = &mut self.target {
            let mut previous = None;
            let mut tool_entries = entries
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Tool(activity) => Some(*activity),
                    Entry::Item(..) | Entry::Thinking(..) => None,
                })
                .enumerate()
                .map(|(index, activity)| {
                    (
                        (
                            NonZeroUsize::new(index + 1).expect("one-based tool number"),
                            activity.identity,
                        ),
                        activity,
                    )
                });
            let selected = tool_entries.by_ref().find(|(selection, _)| {
                if selection.1 == *identity {
                    true
                } else {
                    previous = Some(*selection);
                    false
                }
            });
            if let Some(((ordinal, _), activity)) = selected {
                *number = ordinal;
                adjacent_tools = [
                    previous,
                    tool_entries.next().map(|(selection, _)| selection),
                ];
                let number = number.to_string();
                document.activity(activity, &number, width);
                evidence = Some(format_activity(&number, activity));
                child_task = detail_target(activity);
                if !command_captures(activity).is_empty()
                    && let TranscriptActivityIdentity::Tool(occurrence) = activity.identity
                {
                    capture_tool = Some(occurrence);
                }
            } else {
                document.generated(
                    EntryKey::Tool(*identity),
                    Field::Heading,
                    "Tool result not found",
                    width,
                );
            }
        } else {
            document.generated(
                entries.get(start).map_or(EntryKey::Heading, Entry::key),
                Field::PageHeading,
                &format!(
                    "Conversation · entries {}–{end} of {total}",
                    if total == 0 { 0 } else { start + 1 }
                ),
                width,
            );
            let mut number = 0;
            for (index, entry) in entries.iter().enumerate().take(end) {
                if let Entry::Tool(activity) = entry {
                    number = if let Some(starts) = tool_starts {
                        let TranscriptActivityIdentity::Tool(tool) = activity.identity else {
                            unreachable!("conversation entries list top-level tools");
                        };
                        starts[&tool.assistant_entry] + tool.ordinal
                    } else {
                        number + 1
                    };
                }
                if index >= start {
                    document.entry(
                        entry.key(),
                        index.checked_sub(1).map(|previous| entries[previous].key()),
                        entry,
                        number,
                        width,
                    );
                }
            }
            if end == total {
                for (index, notice) in notices.iter().enumerate() {
                    document.generated(
                        EntryKey::Notice(index),
                        Field::Heading,
                        &format!("Notice: {notice}"),
                        width,
                    );
                }
            }
        }
        self.page = Some(Page {
            revision,
            width,
            theme: theme.clone(),
            end,
            total,
            before,
            later,
            last,
            document,
            evidence,
            adjacent_tools,
            child_task,
            capture_tool,
        });
    }

    #[cfg(test)]
    pub(crate) fn rows(&self) -> Vec<String> {
        let document = &self
            .page
            .as_ref()
            .expect("prepare precedes display")
            .document;
        document
            .window(0, document.len)
            .map(ToString::to_string)
            .collect()
    }

    pub fn copy_evidence(&self) -> Option<(NonZeroUsize, &str)> {
        let Target::Tool((number, _)) = self.target else {
            return None;
        };
        Some((number, self.page.as_ref()?.evidence.as_deref()?))
    }

    pub(crate) fn child_task(&self) -> Option<TaskTarget> {
        self.page.as_ref()?.child_task
    }

    pub(crate) fn selected_tool(&self) -> Option<ToolOccurrence> {
        match self.target {
            Target::Tool((_, TranscriptActivityIdentity::Tool(occurrence))) => Some(occurrence),
            _ => None,
        }
    }

    pub(crate) fn capture_tool(&self) -> Option<ToolOccurrence> {
        self.page.as_ref()?.capture_tool
    }

    pub(crate) fn visible_captures(&self) -> Option<&[ion_core::ArtifactRef]> {
        let page = self.page.as_ref()?;
        page.document
            .visible_captures(self.top(page, self.viewport), self.viewport)
    }

    pub(crate) fn controls(&self, keys: &crate::keybindings::KeyBindings) -> String {
        let hunks = self.hunk_controls(keys);
        let title = match self.target {
            Target::Conversation => format!(
                "Conversation{hunks} · {} older / {} newer",
                keys.hint(KeyAction::Earlier),
                keys.hint(KeyAction::Later)
            ),
            Target::Tool((number, _)) => format!(
                "Tool {number}{hunks} · {}/{} prev/next · {} copy",
                keys.hint(KeyAction::Earlier),
                keys.hint(KeyAction::Later),
                keys.hint(KeyAction::Copy)
            ),
            Target::Shell(_) => "Shell output".into(),
        };
        let save = self.visible_captures().map_or_else(String::new, |_| {
            format!("{} save output · ", keys.hint(KeyAction::SaveOutput))
        });
        format!(
            "{save}{title} · {} / {} scroll · {} or {} closes",
            keys.hint(KeyAction::DetailUp),
            keys.hint(KeyAction::DetailDown),
            keys.hint(KeyAction::Cancel),
            keys.hint(KeyAction::InspectOutput)
        )
    }

    fn hunk_controls(&self, keys: &crate::keybindings::KeyBindings) -> String {
        let Some(page) = &self.page else {
            return String::new();
        };
        let count = page.document.hunks.len();
        if count == 0 {
            return String::new();
        }
        let shortcut = match (
            keys.bound_hint(KeyAction::PreviousHunk),
            keys.bound_hint(KeyAction::NextHunk),
        ) {
            (Some(previous), Some(next)) => format!("{previous}/{next} hunk"),
            (Some(previous), None) => format!("{previous} prev hunk"),
            (None, Some(next)) => format!("{next} next hunk"),
            (None, None) => return String::new(),
        };
        page.document
            .hunk_position(self.top(page, self.viewport))
            .map_or_else(
                || format!(" · {shortcut}"),
                |position| format!(" · {shortcut} {position}/{count}"),
            )
    }
}

fn entries<'a>(items: impl Iterator<Item = &'a TranscriptItem>) -> impl Iterator<Item = Entry<'a>> {
    items.flat_map(|item| {
        let mut activity = 0;
        let mut thinking = 0;
        let mut single = Some(item);
        std::iter::from_fn(move || {
            let TranscriptItem::ActivityGroup(group) = item else {
                return single.take().map(Entry::Item);
            };
            if let Some(note) = group.thinking.get(thinking)
                && note.before == activity
            {
                thinking += 1;
                return Some(Entry::Thinking(note));
            }
            let next = group.activities.get(activity)?;
            activity += 1;
            Some(Entry::Tool(next))
        })
    })
}

pub(crate) fn command_captures(activity: &TranscriptActivity) -> &[ArtifactRef] {
    if activity.activity.kind == ToolActivityKind::Command {
        activity
            .result
            .as_ref()
            .map_or(&[], |result| &result.artifacts)
    } else {
        &[]
    }
}

pub fn tools<'a>(
    items: impl IntoIterator<Item = &'a TranscriptItem>,
) -> impl Iterator<Item = &'a TranscriptActivity> {
    entries(items.into_iter()).filter_map(|entry| match entry {
        Entry::Tool(activity) => Some(activity),
        Entry::Item(..) | Entry::Thinking(..) => None,
    })
}

/// Search the recorded text, not JSON escapes, property names, or raw captures.
pub(crate) fn result_contains(value: &serde_json::Value, query: &str) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains(query),
        serde_json::Value::Array(items) => items.iter().any(|value| result_contains(value, query)),
        serde_json::Value::Object(fields) => {
            fields.values().any(|value| result_contains(value, query))
        }
        _ => false,
    }
}

fn format_activity(number: &str, activity: &TranscriptActivity) -> String {
    let mut text = String::new();
    append_activity(&mut text, number, activity);
    text
}

fn append_activity(text: &mut String, number: &str, activity: &TranscriptActivity) {
    push_field(
        text,
        &format!(
            "Tool {number}: {} · {} · {}",
            activity.name,
            kind_label(activity.activity.kind),
            state_label(activity.state)
        ),
    );
    push_field(text, &format!("Call ID: {}", activity.call_id));
    if let Some(subject) = &activity.activity.subject {
        push_field(text, &format!("Subject: {subject}"));
    }
    push_field(text, "Arguments");
    push_field(text, &json_text(&activity.arguments));
    push_field(text, "Result");
    if let Some(result) = &activity.result {
        if let Some(notice) = result
            .projection
            .as_ref()
            .and_then(ion_core::ToolResultProjection::notice)
        {
            push_field(text, notice.message());
        }
        if let Some(diff) = crate::edit_diff::recorded(activity) {
            for (key, value) in diff.fields {
                if key != "diff" {
                    push_field(text, &format!("{key}: {value}"));
                }
            }
            push_field(text, &diff.heading());
            if diff.text.is_empty() {
                push_field(text, "No text changes");
            } else {
                push_field(text, diff.text);
            }
        } else {
            push_field(text, &json_text(&result.value));
        }
        for metadata in crate::tool_output::artifact_metadata(&result.artifacts) {
            push_field(text, &metadata);
        }
        for mime in &result.image_mime_types {
            push_field(text, &format!("[image: {mime}]"));
        }
    } else {
        push_field(text, "[no committed result]");
    }
    for (child, activity) in activity.children.iter().enumerate() {
        push_field(text, "Child activity · not included in model context");
        append_activity(text, &format!("{number}.{}", child + 1), activity);
    }
}

fn json_text(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).expect("JSON values are serializable")
}

fn push_field(text: &mut String, field: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(field);
}

#[cfg(test)]
mod tests;
