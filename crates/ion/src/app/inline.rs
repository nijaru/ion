use crate::display::{content_width, margin};
use std::io::Write;

use ion_session::Item;

use crate::view::{Compact, Detail, ItemGroup, Row, item_group, render_group, tool_batch};

use super::{Mode, RowStatus, ShadowDiff, TuiApp, TuiError, WriteStatus, footer};

#[derive(Clone, Copy)]
pub(super) enum PendingRow {
    LeadBlank,
    Header,
    Item,
}

pub(super) struct Publication {
    rows: Compact,
    end: usize,
    group: ItemGroup,
}

impl TuiApp {
    pub(super) fn finish_row<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> bool {
        let Some(status) = out.take_row() else {
            return true;
        };
        if let Some(kind) = self.pending_row.take()
            && !matches!(status, RowStatus::Cancelled)
        {
            // A row may already be in history even if the terminal resized during the write.
            match kind {
                PendingRow::LeadBlank => self.header_lead_blank = false,
                PendingRow::Header => self.header_consumed = true,
                PendingRow::Item => {
                    if let Some(publication) = &mut self.publication {
                        publication.rows.advance();
                    }
                }
            }
        }
        matches!(status, RowStatus::Published)
    }

    pub(super) fn publish<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> Result<bool, TuiError> {
        if self.mode != Mode::Inline {
            return Ok(true);
        }
        for _ in 0..8 {
            let kind = if self.header_lead_blank {
                PendingRow::LeadBlank
            } else if !self.header_consumed {
                PendingRow::Header
            } else {
                PendingRow::Item
            };
            if matches!(kind, PendingRow::Item) {
                if self.publication.as_ref().is_some_and(|p| p.rows.done())
                    && let Some(p) = self.publication.take()
                {
                    self.next_item = p.end;
                    self.prev_visible_group = p.group;
                }
                if self.publication.is_none() {
                    let Some(item) = self.transcript.items().get(self.next_item) else {
                        break;
                    };
                    let Some(group) = item_group(item, self.thinking) else {
                        self.next_item += 1;
                        self.scheduler.immediate();
                        continue;
                    };
                    if !self.stage_publication(group) {
                        break;
                    }
                }
                if let Some(p) = &mut self.publication {
                    p.rows.resize(content_width(self.size.0));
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
        if !self.tool_display.grouped || self.publication.is_some() {
            return Vec::new();
        }
        let batch = tool_batch(self.transcript.items(), self.next_item);
        // Layout is planned before publication. A completed batch belongs to
        // scrollback in this frame and must not also appear in the live dock.
        if batch.is_empty() || !self.pending_batch(batch) {
            return Vec::new();
        }
        let lead = ItemGroup::Tool.lead_blank(Some(self.prev_visible_group));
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
        let lead = group.lead_blank(Some(self.prev_visible_group));
        let diffs = self.tool_display.inline_diffs;
        let (rows, end) = if group == ItemGroup::Tool && self.tool_display.grouped {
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
                Compact::new(item, w, self.thinking, lead, detail, preview),
                self.next_item + 1,
            )
        };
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

        let tool = |app: &mut TuiApp, turn, seq: u64, name: &str| {
            app.notice(Notice::Committed(Record {
                seq: Seq(seq + 1),
                entry: Entry::ToolResult {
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
                    images: vec![],
                },
            }))
            .unwrap();
        };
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
        app.render(now, &mut out).unwrap();
        burst(&mut app, b"\r\x1b");
        assert_eq!(
            app.tool_display,
            ToolDisplay {
                grouped: false,
                inline_diffs: true
            }
        );
        assert_eq!(app.next_action(), Some(Action::SaveUiPrefs(app.ui_prefs())));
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
        assert_eq!(published.len(), 7, "{published:?}");
        assert!(published[0].contains("ion"));
        assert!(published[1].is_ascii());
        assert_eq!(published[2].matches("2 tool calls").count(), 1);
        for (row, text) in published[3..].iter().zip(["├", "└", "•", "•"]) {
            assert!(row.contains(text), "{row:?}");
        }
    }
}
