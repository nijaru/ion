use crate::display::{content_width, margin};
use std::{collections::VecDeque, io::Write};

use ion_session::{Item, ItemKind};
use ion_tui::screen::InlineMark;

use crate::view::{Compact, Detail, ItemGroup, Row, item_group, render_group, tool_batch};

use super::{RowStatus, ShadowDiff, TuiApp, TuiError, WriteStatus, footer};

// Track what actually reached scrollback, not how many journal items
// were visited: some items are invisible, others span multiple rows.
#[derive(Clone, Copy)]
pub(super) enum Start {
    Picker,
    LeadBlank,
    Header,
    HeaderOnly,
    Transcript,
}

impl Start {
    pub(super) fn next_session(self) -> Self {
        match self {
            Self::Picker => Self::Header,
            Self::Transcript => Self::LeadBlank,
            other => other,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PendingRow {
    LeadBlank,
    Header,
    Item,
}

pub(super) struct Publication {
    rows: Compact,
    pub(super) end: usize,
    group: ItemGroup,
}

// One cut per mutable publication, not per row. The writer knows which
// prefix has left the screen. Keep the staged height (including rows still
// in flight) so a mid-write toggle never discards the unpublished answer.
struct Cut {
    mark: InlineMark,
    start: usize,
    previous: ItemGroup,
    height: usize,
}

#[derive(Default)]
pub(super) struct Recent {
    cuts: VecDeque<Cut>,
    tools: crate::ToolDisplay,
    expanded: bool,
    pub(super) releasing: bool,
    partial: Option<usize>,
}

impl TuiApp {
    fn remember_cut(&mut self, mark: InlineMark) {
        let items = self.transcript.items();
        let start = self.next_item;
        let relevant = matches!(
            &items[start].kind,
            ItemKind::Tool { .. } | ItemKind::Compaction { .. }
        );
        if !relevant
            || self
                .recent
                .cuts
                .back()
                .is_some_and(|cut| cut.start == start)
        {
            return;
        }
        while self.recent.cuts.len() >= usize::from(self.size.1.max(1)) {
            self.recent.cuts.pop_front();
        }
        self.recent.cuts.push_back(Cut {
            mark,
            start,
            previous: self.prev_visible_group,
            height: 0,
        });
    }

    fn batch_has_diff(&self, start: usize) -> bool {
        let items = self.transcript.items();
        let batch = if self.tool_display.grouped {
            tool_batch(items, start)
        } else {
            &items[start..=start]
        };
        batch.iter().any(|item| {
            matches!(
                &item.kind, ItemKind::Tool { tool, .. } if matches!(tool.as_str(), "edit" | "write")
            )
        })
    }

    pub(super) fn refresh_inline<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> bool {
        let grouping = self.tool_display.grouped != self.recent.tools.grouped;
        let diffs = self.tool_display.inline_diffs != self.recent.tools.inline_diffs;
        let disclosure = self.expanded != self.recent.expanded;
        if !grouping && !diffs && !disclosure {
            return false;
        }
        self.recent.tools = self.tool_display;
        self.recent.expanded = self.expanded;
        for (index, cut) in self.recent.cuts.iter().enumerate() {
            let affected = match &self.transcript.items()[cut.start].kind {
                ItemKind::Compaction { .. } => disclosure && self.expanded,
                ItemKind::Tool { .. } => {
                    disclosure && self.expanded
                        || grouping
                        || diffs && self.batch_has_diff(cut.start)
                }
                _ => false,
            };
            // Disclosure can borrow a whole visible block, never a suffix of
            // one whose heading is already in scrollback.
            let height = if disclosure { 0 } else { cut.height };
            if affected && let Some(skipped) = out.reclaim_visible(cut.mark, height) {
                self.recent.partial = (skipped != 0).then(|| cut.height - skipped);
                self.next_item = cut.start;
                self.prev_visible_group = cut.previous;
                self.publication = None;
                self.recent.cuts.truncate(index);
                self.scheduler.immediate();
                return true;
            }
        }
        false
    }

    pub(super) fn finish_row<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> bool {
        let Some(status) = out.take_row() else {
            return true;
        };
        if let Some(kind) = self.pending_row.take()
            && !matches!(status, RowStatus::Cancelled)
        {
            // A row may already be in history even if the terminal resized during the write.
            match kind {
                PendingRow::LeadBlank => self.inline_start = Start::Header,
                PendingRow::Header => self.inline_start = Start::HeaderOnly,
                PendingRow::Item => {
                    self.inline_start = Start::Transcript;
                    if let Some(publication) = &mut self.publication {
                        publication
                            .rows
                            .advance(&self.transcript.items()[self.next_item]);
                    }
                }
            }
        }
        matches!(status, RowStatus::Published)
    }

    pub(super) fn publish<W: Write>(
        &mut self,
        out: &mut ShadowDiff<W>,
        hold: Option<usize>,
    ) -> Result<bool, TuiError> {
        if !self.inline() {
            return Ok(true);
        }
        for _ in 0..out.remaining_rows() {
            let kind = match self.inline_start {
                Start::LeadBlank => PendingRow::LeadBlank,
                Start::Header => PendingRow::Header,
                Start::Picker | Start::HeaderOnly | Start::Transcript => PendingRow::Item,
            };
            if matches!(kind, PendingRow::Item) {
                if self.publication.as_ref().is_some_and(|p| p.rows.done())
                    && let Some(p) = self.publication.take()
                {
                    self.next_item = p.end;
                    self.prev_visible_group = p.group;
                }
                if self.publication.is_none() {
                    if hold == Some(self.next_item) {
                        break;
                    }
                    if self.next_item < self.transcript.items().len() {
                        self.remember_cut(out.inline_mark());
                    }
                    let Some(item) = self.transcript.items().get(self.next_item) else {
                        break;
                    };
                    let Some(group) = item_group(item) else {
                        self.next_item += 1;
                        self.scheduler.immediate();
                        continue;
                    };
                    if !self.stage_publication(group) {
                        break;
                    }
                }
                if let Some(p) = &mut self.publication {
                    p.rows.resize(
                        &self.transcript.items()[self.next_item],
                        content_width(self.size.0),
                    );
                }
            }
            let blank = Row::default();
            let startup;
            let row = match kind {
                PendingRow::LeadBlank => Some(&blank),
                PendingRow::Header => {
                    startup = footer::header();
                    Some(&startup)
                }
                PendingRow::Item => self.publication.as_ref().and_then(|p| p.rows.row()),
            };
            let Some(row) = row else {
                self.scheduler.immediate();
                continue;
            };
            let Some(status) = out.commit_row(&row.spans, margin(self.size.0))? else {
                break;
            };
            self.pending_row = Some(kind);
            self.scheduler.immediate();
            if status == WriteStatus::Accepted {
                return Ok(false);
            }
            if !self.finish_row(out) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn pending_batch(&self, batch: &[Item]) -> bool {
        self.active.is_some()
            && self.next_item + batch.len() == self.transcript.items().len()
            && self.transcript.has_pending_tools()
    }

    pub(super) fn open_group_rows(&self, cap: usize) -> Vec<Row> {
        if self.expanded || !self.tool_display.grouped || self.publication.is_some() {
            return Vec::new();
        }
        let batch = tool_batch(self.transcript.items(), self.next_item);
        // Layout is planned before publication. A completed batch belongs to
        // scrollback in this frame and must not also appear in the live dock.
        if batch.is_empty() || !self.pending_batch(batch) {
            return Vec::new();
        }
        let lead = ItemGroup::Tool.lead_blank(Some(self.prev_visible_group), false);
        render_group(
            batch,
            content_width(self.size.0),
            lead,
            self.tool_display.inline_diffs,
            &self.viewport.artifacts,
            cap,
            self.viewport.open_batch.as_ref(),
        )
        .rows
    }

    fn stage_publication(&mut self, group: ItemGroup) -> bool {
        let items = self.transcript.items();
        let item = &items[self.next_item];
        let w = content_width(self.size.0);
        let lead = group.lead_blank(Some(self.prev_visible_group), false);
        let diffs = self.tool_display.inline_diffs;
        let (mut rows, end) = if group == ItemGroup::Tool && self.tool_display.grouped {
            let batch = tool_batch(items, self.next_item);
            let end = self.next_item + batch.len();
            let mut waiting = false;
            // A large batch must not evict its own previews while loading.
            let detail = Detail::Branch { last: false, diffs };
            for req in batch
                .iter()
                .filter_map(|item| detail.request(item))
                .take(32)
            {
                waiting |= self.viewport.artifacts.request(req);
            }
            if self.pending_batch(batch) || waiting {
                return false;
            }
            (
                Compact::from_rows(
                    render_group(
                        batch,
                        w,
                        lead,
                        diffs,
                        &self.viewport.artifacts,
                        usize::MAX,
                        None,
                    ),
                    w,
                ),
                end,
            )
        } else {
            // Only the dock may contain temporary disclosure.
            let detail = Detail::Inline(diffs);
            let req = detail.request(item);
            if let Some(req) = &req
                && self.viewport.artifacts.request(req.clone())
            {
                return false;
            }
            let preview = req
                .as_ref()
                .and_then(|req| self.viewport.artifacts.get(&req.artifact.id));
            (
                Compact::new(item, w, lead, detail, preview),
                self.next_item + 1,
            )
        };
        if let Some(limit) = self.recent.partial.take() {
            rows.keep_tail(limit);
        }
        if let Some(cut) = self.recent.cuts.back_mut()
            && cut.start == self.next_item
        {
            cut.height = rows.staged_len();
        }
        self.publication = Some(Publication { rows, end, group });
        true
    }
}

#[cfg(test)]
pub(super) fn batch_record(turn: ion_session::TurnId, names: &[&str]) -> ion_session::Record {
    use ion_ai::{ContentPart, Message, Role, StopReason};
    use ion_session::{AttemptId, Entry, Record, Seq};
    Record {
        seq: Seq(1),
        entry: Entry::AssistantCommitted {
            turn,
            attempt: AttemptId(1),
            input_rev: Seq(0),
            msg: Message {
                role: Role::Assistant,
                parts: names
                    .iter()
                    .enumerate()
                    .map(|(idx, name)| ContentPart::ToolCall {
                        id: (idx + 1).to_string(),
                        name: (*name).into(),
                        args: serde_json::json!({}),
                        replay: None,
                    })
                    .collect(),
            },
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ion_agent::Notice;
    use ion_session::{Entry, OccurrenceId, Record, Seq, ToolStatus, TurnId, TurnOutcome, WallMs};

    use super::*;
    use crate::{Action, Decoder, ToolDisplay};

    fn tool(app: &mut TuiApp, turn: u64, seq: u64, name: &str) {
        app.notice(Notice::Committed(Record {
            seq: Seq(seq + 1),
            entry: Entry::ToolResult {
                evidence: Default::default(),
                turn: TurnId(turn),
                occ: OccurrenceId {
                    seq: Seq(1),
                    idx: seq as u16 - 1,
                },
                call_id: seq.to_string(),
                tool: name.into(),
                status: ToolStatus::Ok,
                model_view: String::new(),
                artifact: None,
                compact: None,
                scratch: None,
                images: vec![],
            },
        }))
        .unwrap();
    }

    #[test]
    fn regrouping_a_visible_batch_does_not_show_a_partial_transcript() {
        let mut app = TuiApp::new(80, 36);
        let mut out = ShadowDiff::new(Vec::new());
        let now = Instant::now();
        app.render(now, &mut out).unwrap();
        let names = ["read"; 12];
        app.notice(Notice::Committed(batch_record(TurnId(1), &names)))
            .unwrap();
        for (i, name) in names.iter().enumerate() {
            tool(&mut app, 1, i as u64 + 1, name);
        }
        for _ in 0..4 {
            app.render(now, &mut out).unwrap();
        }
        assert_eq!(app.next_item, names.len() + 1);
        for grouped in [false, true] {
            use super::super::commands::{Preference, Setting};
            app.change_setting(Setting::Ui(Preference::GroupTools), Some(grouped));
            app.scheduler.immediate();
            app.render(now, &mut out).unwrap();
            assert_eq!(
                app.next_item,
                names.len() + 1,
                "partial repaint: grouped={grouped}"
            );
        }
        let ansi = String::from_utf8(out.into_inner()).unwrap();
        let mut updates = ansi.rsplit_terminator("\x1b[?2026l");
        for _ in 0..2 {
            let update = updates.next().unwrap();
            assert_eq!(update.matches("Read").count(), names.len(), "{update:?}");
        }
    }

    #[test]
    fn tools_command_holds_and_publishes_one_group_then_restores_compact_rows() {
        let mut app = TuiApp::new(80, 24);
        let mut out = ShadowDiff::new(Vec::new());
        let now = Instant::now();
        let burst = |app: &mut TuiApp, bytes: &[u8]| {
            app.input(&mut Decoder::default().feed(bytes).into())
                .unwrap();
        };
        app.render(now, &mut out).unwrap();
        assert_eq!(app.tool_display, ToolDisplay::default());
        assert_eq!(app.next_action(), None);

        app.notice(Notice::Committed(batch_record(
            TurnId(1),
            &["read", "write"],
        )))
        .unwrap();
        tool(&mut app, 1, 1, "read");
        app.render(now, &mut out).unwrap();
        assert_eq!(app.next_item, 1);
        assert!(app.publication.is_none());
        assert!(
            app.open_group_rows(6)
                .iter()
                .any(|row| row.text().contains("Read"))
        );
        tool(&mut app, 1, 2, "write");
        for _ in 0..2 {
            app.render(now, &mut out).unwrap();
        }
        assert_eq!(app.next_item, 3, "publish before the turn settles");
        app.notice(Notice::Committed(Record {
            seq: Seq(4),
            entry: Entry::TurnEnded {
                turn: TurnId(1),
                outcome: TurnOutcome::Completed,
                wall_ms: WallMs(1),
            },
        }))
        .unwrap();
        app.notice(Notice::TurnSettled {
            continuation: None,
            rev: ion_session::Seq(0),
            turn: TurnId(1),
            outcome: TurnOutcome::Completed,
        })
        .unwrap();
        for _ in 0..2 {
            app.render(now, &mut out).unwrap();
        }
        assert_eq!(app.next_item, 3);
        assert!(app.open_group_rows(6).is_empty());

        burst(&mut app, b"/settings\r");
        burst(&mut app, b"group");
        app.render(now, &mut out).unwrap();
        burst(&mut app, b"\r");
        assert_eq!(
            app.tool_display,
            ToolDisplay {
                grouped: false,
                inline_diffs: false
            }
        );
        assert_eq!(app.next_action(), Some(Action::SaveUiPrefs(app.ui_prefs())));
        // Host actions end the input batch. Return to inline before publishing.
        burst(&mut app, b"\x03");
        assert!(app.inline());
        tool(&mut app, 2, 4, "read");
        tool(&mut app, 2, 5, "write");
        for _ in 0..2 {
            app.render(now, &mut out).unwrap();
        }
        assert_eq!(app.active, Some(TurnId(2)));
        assert_eq!(app.next_item, 5);
        let ansi = String::from_utf8(out.into_inner()).unwrap();
        let published: Vec<_> = ansi
            .split("\x1b[?25l\x1b[?7l\x1b[0m")
            .skip(1)
            .map(|s| s.split_once("\x1b[?7h").unwrap().0)
            .collect();
        assert_eq!(published.len(), 10, "{published:?}");
        assert!(published[0].contains("ion"));
        assert!(published[1].is_ascii());
        // The terminal may reposition the cursor between the two counts.
        for count in ["1 read", "1 write"] {
            assert_eq!(published[2].matches(count).count(), 1, "{:?}", published[2]);
        }
        // The first batch is redrawn without its heading, before the new calls.
        assert!(published[5].is_ascii());
        for (row, text) in published[3..5]
            .iter()
            .chain(&published[6..])
            .zip(["├", "└", "•", "•", "•", "•"])
        {
            assert!(row.contains(text), "{row:?}");
        }
    }
}
