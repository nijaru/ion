use std::io::Write;

use crate::view::artifact::Request;

use super::{
    Compact, Mode, RowStatus, ShadowDiff, TuiApp, TuiError, WriteStatus, frame::ComposerLayout,
};

impl TuiApp {
    pub(super) fn sync_surface<W: Write>(
        &mut self,
        out: &mut ShadowDiff<W>,
        layout: &ComposerLayout,
    ) -> Result<bool, TuiError> {
        let rows = if self.mode == Mode::Inline {
            self.dock_rows(layout)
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
        Ok(status == WriteStatus::Drained && out.clear_resized_dock()? == WriteStatus::Drained)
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
            } else if let Some(item) = &mut self.compact {
                item.advance();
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
                if self.compact.as_ref().is_some_and(Compact::done) {
                    self.compact = None;
                    self.next_item += 1;
                }
                let Some(item) = self.transcript.items().get(self.next_item) else {
                    break;
                };
                let req = Request::for_item(item);
                if self.compact.is_none()
                    && let Some(req) = &req
                    && self.viewport.artifacts.request(req.clone())
                {
                    break;
                }
                let preview = req
                    .as_ref()
                    .and_then(|req| self.viewport.artifacts.get(&req.artifact.id));
                let (w, thinking, first) = (self.size.0, self.thinking, self.next_item == 0);
                let compact = self
                    .compact
                    .get_or_insert_with(|| Compact::new(item, w, thinking, first, preview));
                compact.resize(w);
            }
            let startup;
            let row = if header {
                startup = self.footer.header();
                Some(&startup)
            } else {
                self.compact.as_ref().and_then(Compact::row)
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
}
