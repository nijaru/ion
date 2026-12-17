use crate::display::{content_width, margin};
use std::io::Write;

use ion_session::{Item, ItemKind};

use crate::view::{Compact, Detail, ItemGroup, Row, item_group, render_group, tool_run};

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

fn tools(items: &[Item]) -> Vec<&Item> {
    items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::Tool { .. }))
        .collect()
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

    // Native scrollback cannot be rewritten. Keep only a short run mutable
    // for grouping instead of holding an entire turn until the answer starts.
    fn open_group(&self, end: usize) -> bool {
        end == self.transcript.items().len()
            && self.active.is_some()
            && self.transcript.live().text.is_empty()
    }

    pub(super) fn seal_open_group(&mut self) {
        if let Some(end) = self.open_group_end() {
            self.flush_group = Some(end);
        }
    }

    fn open_group_end(&self) -> Option<usize> {
        let items = self.transcript.items();
        if !self.tool_display.grouped
            || self.flush_group.is_some()
            || self.publication.is_some()
            || item_group(items.get(self.next_item)?, self.thinking) != Some(ItemGroup::Tool)
        {
            return None;
        }
        let end = tool_run(items, self.next_item, self.thinking);
        self.open_group(end).then_some(end)
    }

    pub(super) fn open_group_rows(&self, cap: usize) -> Vec<Row> {
        let Some(end) = self.open_group_end() else {
            return Vec::new();
        };
        let run = tools(&self.transcript.items()[self.next_item..end]);
        let lead = ItemGroup::Tool.lead_blank(Some(self.prev_visible_group));
        render_group(
            &run,
            content_width(self.size.0),
            lead,
            self.tool_display.inline_diffs,
            &self.viewport.artifacts,
            cap,
        )
        .rows
    }

    fn stage_publication(&mut self, group: ItemGroup) -> bool {
        let items = self.transcript.items();
        let item = &items[self.next_item];
        let w = content_width(self.size.0);
        let lead = group.lead_blank(Some(self.prev_visible_group));
        let grouped =
            group == ItemGroup::Tool && (self.tool_display.grouped || self.flush_group.is_some());
        let diffs = self.tool_display.inline_diffs;
        let (rows, end) = if grouped {
            let end = tool_run(items, self.next_item, self.thinking);
            let end = self.flush_group.map_or(end, |sealed| sealed.min(end));
            let run = tools(&items[self.next_item..end]);
            let mut waiting = false;
            // Bound prefetch so a long run cannot evict its own previews before sealing.
            let detail = Detail::Branch { last: false, diffs };
            for req in run.iter().filter_map(|item| detail.request(item)).take(32) {
                waiting |= self.viewport.artifacts.request(req);
            }
            if self.flush_group.is_none() && run.len() < 4 && self.open_group(end) {
                return false;
            }
            self.flush_group = Some(end);
            if waiting {
                return false;
            }
            self.flush_group = None;
            (
                Compact::from_rows(
                    render_group(&run, w, lead, diffs, &self.viewport.artifacts, usize::MAX),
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

        let tool = |app: &mut TuiApp, turn, seq, name: &str| {
            app.notice(Notice::Committed(Record {
                seq: Seq(seq),
                entry: Entry::ToolResult {
                    turn: TurnId(turn),
                    occ: OccurrenceId {
                        seq: Seq(seq),
                        idx: 0,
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
        tool(&mut app, 1, 1, "read");
        app.render(now, &mut out).unwrap();
        tool(&mut app, 1, 2, "write");
        app.render(now, &mut out).unwrap();
        let frame: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
        assert!(frame.contains("• 2 tool calls"), "{frame}");
        assert_eq!(app.next_item, 0);
        assert!(app.publication.is_none());

        app.notice(Notice::Committed(Record {
            seq: Seq(3),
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
        assert_eq!(app.next_item, 2);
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
        assert_eq!(app.next_item, 4);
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
