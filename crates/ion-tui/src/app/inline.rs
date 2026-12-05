use std::io::Write;

use ion_core::{Item, ItemKind};

use crate::{
    ToolDisplay,
    view::{Compact, ItemGroup, Row, artifact::Request, item_group, render_group, tool_run},
};

use super::{Mode, RowStatus, ShadowDiff, TuiApp, TuiError, WriteStatus, dock::DockLayout};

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
    pub(super) fn sync_surface<W: Write>(
        &mut self,
        out: &mut ShadowDiff<W>,
        layout: &DockLayout,
    ) -> Result<bool, TuiError> {
        let rows = if self.mode == Mode::Inline {
            self.size.1 - layout.live.start
        } else {
            0
        };
        let status = match (self.surface, self.mode) {
            (Some(Mode::Inline), Mode::Inline) if rows == self.dock => WriteStatus::Drained,
            (None | Some(Mode::Inline), Mode::Inline) => out.enter_inline(rows)?,
            (None | Some(Mode::Inline), _) => out.enter_alt()?,
            (Some(_), Mode::Inline) => out.leave_alt(rows)?,
            _ => WriteStatus::Drained,
        };
        self.surface = Some(self.mode);
        self.dock = rows;
        Ok(status == WriteStatus::Drained)
    }

    pub(super) fn finish_row<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> bool {
        let Some(status) = out.take_row() else {
            return true;
        };
        if let Some(header) = self.pending_row.take()
            && !matches!(status, RowStatus::Cancelled)
        {
            // A row may already be in history even if the terminal resized during the write.
            if header {
                self.header_consumed = true;
            } else if let Some(publication) = &mut self.publication {
                publication.rows.advance();
            }
        }
        matches!(status, RowStatus::Published)
    }

    pub(super) fn publish<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> Result<bool, TuiError> {
        if self.mode != Mode::Inline {
            return Ok(true);
        }
        for _ in 0..8 {
            let header = !self.header_consumed;
            if !header {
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
                    p.rows.resize(self.size.0);
                }
            }
            let startup;
            let row = if header {
                startup = self.footer.header();
                Some(&startup)
            } else {
                self.publication.as_ref().and_then(|p| p.rows.row())
            };
            let Some(row) = row else {
                self.scheduler.immediate();
                continue;
            };
            let Some(status) = out.commit_row(&row.spans)? else {
                break;
            };
            self.pending_row = Some(header);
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
        if self.tool_display != ToolDisplay::Grouped
            || self.flush_group.is_some()
            || self.publication.is_some()
            || item_group(items.get(self.next_item)?, self.thinking) != Some(ItemGroup::Tool)
        {
            return None;
        }
        let end = tool_run(items, self.next_item, self.thinking);
        self.open_group(end).then_some(end)
    }

    pub(super) fn open_group_rows(&self) -> Vec<Row> {
        let Some(end) = self.open_group_end() else {
            return Vec::new();
        };
        let run = tools(&self.transcript.items()[self.next_item..end]);
        let lead = ItemGroup::Tool.lead_blank(Some(self.prev_visible_group));
        render_group(&run, self.size.0, lead, &self.viewport.artifacts).rows
    }

    fn stage_publication(&mut self, group: ItemGroup) -> bool {
        let items = self.transcript.items();
        let item = &items[self.next_item];
        let w = self.size.0;
        let lead = group.lead_blank(Some(self.prev_visible_group));
        let grouped = group == ItemGroup::Tool
            && (self.tool_display == ToolDisplay::Grouped || self.flush_group.is_some());
        let (rows, end) = if grouped {
            let end = tool_run(items, self.next_item, self.thinking);
            let end = self.flush_group.map_or(end, |sealed| sealed.min(end));
            let run = tools(&items[self.next_item..end]);
            let mut waiting = false;
            // Bound prefetch so a long run cannot evict its own previews before sealing.
            for req in run
                .iter()
                .filter(|item| Request::is_edit(item))
                .filter_map(|item| Request::for_item(item))
                .take(32)
            {
                waiting |= self.viewport.artifacts.request(req);
            }
            if self.flush_group.is_none() && self.open_group(end) {
                return false;
            }
            self.flush_group = Some(end);
            if waiting {
                return false;
            }
            self.flush_group = None;
            (
                Compact::from_rows(render_group(&run, w, lead, &self.viewport.artifacts), w),
                end,
            )
        } else {
            let req = Request::for_item(item);
            if let Some(req) = &req
                && self.viewport.artifacts.request(req.clone())
            {
                return false;
            }
            let preview = req
                .as_ref()
                .and_then(|req| self.viewport.artifacts.get(&req.artifact.id));
            (
                Compact::new(item, w, self.thinking, lead, preview),
                self.next_item + 1,
            )
        };
        self.publication = Some(Publication { rows, end, group });
        true
    }
}
