use std::io::Write;

use super::{Compact, Frame, Mode, RowStatus, ShadowDiff, TuiApp, TuiError, WriteStatus};

impl TuiApp {
    pub(super) fn sync_surface<W: Write>(
        &mut self,
        out: &mut ShadowDiff<W>,
    ) -> Result<bool, TuiError> {
        let rows = self.size.1.min(8);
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

    pub(super) fn finish_row<W: Write>(&mut self, out: &mut ShadowDiff<W>) {
        if let Some(status) = out.take_row()
            && let Some((header, next)) = self.pending_row.take()
            && !matches!(status, RowStatus::Cancelled)
        {
            // Once LF may have reached the terminal, replay would duplicate the row.
            if header {
                self.header_consumed = true;
            } else if let Some(item) = &mut self.compact {
                item.advance(next);
            }
        }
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
                self.compact.get_or_insert_with(|| Compact::new(item));
            }
            let row = if header {
                Some(("Ion", None))
            } else {
                self.compact.as_ref().and_then(|item| item.row(self.size.0))
            };
            let Some((line, next)) = row else { continue };
            if out.shadow().is_none() {
                out.paint(Frame::new(self.size.0, self.size.1))?;
                if out.shadow().is_none() {
                    return Ok(false);
                }
            }
            let Some(status) = out.commit_row(line)? else {
                break;
            };
            self.pending_row = Some((header, next));
            self.scheduler.immediate();
            if status == WriteStatus::Accepted {
                return Ok(false);
            }
            self.finish_row(out);
            if out.shadow().is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
