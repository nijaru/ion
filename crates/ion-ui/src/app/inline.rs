use crate::display::{content_width, margin};
use std::{collections::VecDeque, io::Write};

use ion_session::{Item, ItemKind};
use ion_tui::screen::{InlineMark, PublicationUnit};

use crate::view::{
    Compact, Detail, GroupRows, ItemGroup, item_group, publication_prefix, render_group, tool_batch,
};

use super::{PublicationStatus, ShadowDiff, TuiApp, TuiError, WriteStatus, footer};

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
pub(super) enum PendingUnit {
    LeadBlank,
    Header,
    Item,
}

pub(super) struct Publication {
    rows: Compact,
    pub(super) end: usize,
    group: ItemGroup,
}

// Reclaim only from a known source boundary still owned by the writer.
// A visible row count cannot identify a suffix after regrouping or resize.
struct Cut {
    mark: InlineMark,
    start: usize,
    previous: ItemGroup,
}

#[derive(Default)]
pub(super) struct Recent {
    cuts: VecDeque<Cut>,
    tools: crate::ToolDisplay,
    expanded: bool,
    pub(super) releasing: bool,
}

impl TuiApp {
    fn remember_cut(&mut self, mark: InlineMark) {
        let items = self.session.transcript.items();
        let start = self.session.next_item;
        let relevant = matches!(
            &items[start].kind,
            ItemKind::Tool { .. } | ItemKind::Compaction { .. } | ItemKind::Handoff(_)
        );
        if !relevant
            || self
                .session
                .recent
                .cuts
                .back()
                .is_some_and(|cut| cut.start == start)
        {
            return;
        }
        while self.session.recent.cuts.len() >= usize::from(self.ui.size.1.max(1)) {
            self.session.recent.cuts.pop_front();
        }
        self.session.recent.cuts.push_back(Cut {
            mark,
            start,
            previous: self.session.prev_visible_group,
        });
    }

    fn batch_has_diff(&self, start: usize) -> bool {
        let items = self.session.transcript.items();
        let batch = if self.ui.tool_display.grouped {
            publication_prefix(tool_batch(items, start))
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
        let grouping = self.ui.tool_display.grouped != self.session.recent.tools.grouped;
        let diffs = self.ui.tool_display.inline_diffs != self.session.recent.tools.inline_diffs;
        let disclosure = self.session.expanded != self.session.recent.expanded;
        if !grouping && !diffs && !disclosure {
            return false;
        }
        self.session.recent.tools = self.ui.tool_display;
        self.session.recent.expanded = self.session.expanded;
        for (index, cut) in self.session.recent.cuts.iter().enumerate() {
            let affected = match &self.session.transcript.items()[cut.start].kind {
                ItemKind::Compaction { .. } | ItemKind::Handoff(_) => {
                    disclosure && self.session.expanded
                }
                ItemKind::Tool { .. } => {
                    disclosure && self.session.expanded
                        || grouping
                        || diffs && self.batch_has_diff(cut.start)
                }
                _ => false,
            };
            if affected && out.reclaim_inline(cut.mark) {
                self.session.next_item = cut.start;
                self.session.prev_visible_group = cut.previous;
                self.session.publication = None;
                self.session.recent.cuts.truncate(index);
                self.session.scheduler.immediate();
                return true;
            }
        }
        false
    }

    pub(super) fn finish_publication<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> bool {
        let Some(status) = out.take_publication() else {
            return true;
        };
        let kind = self.session.pending_unit.take();
        // Only a proven cancellation authorizes replay. A partial paragraph
        // can escape into history before its delimiter reaches the tty.
        if status == PublicationStatus::Cancelled {
            return false;
        }
        if let Some(kind) = kind {
            match kind {
                PendingUnit::LeadBlank => self.ui.inline_start = Start::Header,
                PendingUnit::Header => self.ui.inline_start = Start::HeaderOnly,
                PendingUnit::Item => {
                    self.ui.inline_start = Start::Transcript;
                    if let Some(publication) = &mut self.session.publication {
                        publication
                            .rows
                            .advance(&self.session.transcript.items()[self.session.next_item]);
                    }
                }
            }
        }
        status == PublicationStatus::Published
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
            let kind = match self.ui.inline_start {
                Start::LeadBlank => PendingUnit::LeadBlank,
                Start::Header => PendingUnit::Header,
                Start::Picker | Start::HeaderOnly | Start::Transcript => PendingUnit::Item,
            };
            if matches!(kind, PendingUnit::Item) {
                if self
                    .session
                    .publication
                    .as_ref()
                    .is_some_and(|p| p.rows.done())
                    && let Some(p) = self.session.publication.take()
                {
                    self.session.next_item = p.end;
                    self.session.prev_visible_group = p.group;
                }
                if self.session.publication.is_none() {
                    if hold == Some(self.session.next_item) {
                        return Ok(true);
                    }
                    if self.session.next_item < self.session.transcript.items().len() {
                        self.remember_cut(out.inline_mark());
                    }
                    let Some(item) = self.session.transcript.items().get(self.session.next_item)
                    else {
                        return Ok(true);
                    };
                    let Some(group) = item_group(item) else {
                        self.session.next_item += 1;
                        self.session.scheduler.immediate();
                        continue;
                    };
                    if !self.stage_publication(group) {
                        return Ok(true);
                    }
                }
                if let Some(p) = &mut self.session.publication {
                    p.rows.resize(
                        &self.session.transcript.items()[self.session.next_item..p.end],
                        self.ui.terminal_size,
                    );
                }
            }
            let startup;
            let unit = match kind {
                PendingUnit::LeadBlank => Some(PublicationUnit::Fixed(&[])),
                PendingUnit::Header => {
                    startup = footer::header();
                    Some(PublicationUnit::Fixed(&startup.spans))
                }
                PendingUnit::Item => self
                    .session
                    .publication
                    .as_ref()
                    .and_then(|p| p.rows.unit()),
            };
            let Some(unit) = unit else {
                self.session.scheduler.immediate();
                continue;
            };
            let Some(status) = out.publish(unit, margin(self.ui.size.0))? else {
                break;
            };
            self.session.pending_unit = Some(kind);
            self.session.scheduler.immediate();
            if status == WriteStatus::Accepted || out.needs_rollback() {
                return Ok(false);
            }
            if !self.finish_publication(out) {
                return Ok(false);
            }
        }
        // Draining a previous write can spend this tick's row or byte budget
        // before we submit another unit. Paint the dock, then resume publication.
        self.session.scheduler.immediate();
        Ok(true)
    }

    fn pending_batch(&self, batch: &[Item]) -> bool {
        // Hold an unfinished trailing group until every declared sibling has
        // landed, even if an interrupt acknowledgement arrived before the
        // remaining committed tool results were drained from the observer.
        self.session.next_item + batch.len() == self.session.transcript.items().len()
            && self.session.transcript.has_pending_tools()
    }

    pub(super) fn open_group_rows(&self, cap: usize) -> GroupRows {
        if self.session.expanded
            || !self.ui.tool_display.grouped
            || self.session.publication.is_some()
        {
            return GroupRows::default();
        }
        let batch = tool_batch(self.session.transcript.items(), self.session.next_item);
        // Layout is planned before publication. A completed batch belongs to
        // scrollback in this frame and must not also appear in the live dock.
        if batch.is_empty() || !self.pending_batch(batch) {
            return GroupRows::default();
        }
        let lead = ItemGroup::Tool.lead_blank(Some(self.session.prev_visible_group), false);
        render_group(
            batch,
            content_width(self.ui.size.0),
            lead,
            self.ui.tool_display.inline_diffs,
            &self.session.viewport.artifacts,
            cap,
            self.session.viewport.open_batch.as_ref(),
        )
    }

    fn stage_publication(&mut self, group: ItemGroup) -> bool {
        let items = self.session.transcript.items();
        let item = &items[self.session.next_item];
        let lead = group.lead_blank(Some(self.session.prev_visible_group), false);
        let diffs = self.ui.tool_display.inline_diffs;
        let (rows, end) = if group == ItemGroup::Tool && self.ui.tool_display.grouped {
            let batch = tool_batch(items, self.session.next_item);
            // Check the entire group before taking a bounded prefix: later
            // results can still change the order of siblings.
            let pending = self.pending_batch(batch);
            let batch = publication_prefix(batch);
            let end = self.session.next_item + batch.len();
            let mut waiting = false;
            // Bound outstanding reads independently of the preview cache.
            let detail = Detail::Branch { last: false, diffs };
            let mut in_flight = 0usize;
            for req in batch.iter().filter_map(|item| detail.request(item)) {
                if self.session.viewport.artifacts.request(req) {
                    waiting = true;
                    in_flight += 1;
                    if in_flight == 32 {
                        break;
                    }
                }
            }
            if pending || waiting {
                return false;
            }
            (
                Compact::batch(
                    batch,
                    self.ui.terminal_size,
                    lead,
                    diffs,
                    &self.session.viewport.artifacts,
                ),
                end,
            )
        } else {
            // Only the dock may contain temporary disclosure.
            let detail = Detail::Inline(diffs);
            let req = detail.request(item);
            if let Some(req) = &req
                && self.session.viewport.artifacts.request(req.clone())
            {
                return false;
            }
            let preview = req
                .as_ref()
                .and_then(|req| self.session.viewport.artifacts.get(&req.item));
            (
                Compact::new(item, self.ui.terminal_size, lead, detail, preview),
                self.session.next_item + 1,
            )
        };
        self.session.publication = Some(Publication { rows, end, group });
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
            facts: vec![],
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
    mod batch;
    mod resize;

    use std::time::Instant;

    use ion_agent::Notice;
    use ion_session::{Entry, OccurrenceId, Record, Seq, ToolStatus, TurnId, TurnOutcome, WallMs};

    use super::*;
    use crate::{Action, Decoder, ToolDisplay, view::Row};

    fn tool(app: &mut TuiApp, turn: u64, call: u64, name: &str) {
        app.notice(Notice::Committed(Record {
            seq: Seq(app.transcript().rev().0 + 1),
            entry: Entry::ToolResult {
                evidence: Default::default(),
                turn: TurnId(turn),
                occ: OccurrenceId {
                    seq: Seq(1),
                    idx: call as u16 - 1,
                },
                call_id: call.to_string(),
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
        assert_eq!(app.session.next_item, names.len() + 1);
        for grouped in [false, true] {
            use super::super::commands::{Preference, Setting};
            app.change_setting(Setting::Ui(Preference::GroupTools), Some(grouped));
            app.session.scheduler.immediate();
            app.render(now, &mut out).unwrap();
            assert_eq!(
                app.session.next_item,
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
        assert_eq!(app.ui.tool_display, ToolDisplay::default());
        assert_eq!(app.next_action(), None);

        app.notice(Notice::Committed(batch_record(
            TurnId(1),
            &["read", "write"],
        )))
        .unwrap();
        tool(&mut app, 1, 1, "read");
        app.render(now, &mut out).unwrap();
        assert_eq!(app.session.next_item, 1);
        assert!(app.session.publication.is_none());
        assert!(
            app.open_group_rows(6)
                .rows
                .iter()
                .any(|row| row.text().contains("Read"))
        );
        tool(&mut app, 1, 2, "write");
        for _ in 0..2 {
            app.render(now, &mut out).unwrap();
        }
        assert_eq!(app.session.next_item, 3, "publish before the turn settles");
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
        assert_eq!(app.session.next_item, 3);
        assert!(app.open_group_rows(6).rows.is_empty());

        burst(&mut app, b"/settings\r");
        burst(&mut app, b"group");
        app.render(now, &mut out).unwrap();
        burst(&mut app, b"\r");
        assert_eq!(
            app.ui.tool_display,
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
        assert_eq!(app.session.active, Some(TurnId(2)));
        assert_eq!(app.session.next_item, 5);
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
