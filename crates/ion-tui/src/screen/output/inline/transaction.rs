use super::super::{Dock, DockRow, Pending, Phase, PublicationStatus, ansi};

/// Offsets into the immutable publication bytes. Only the writer's accepted
/// byte count advances a phase; an acknowledgement may lag a complete write.
#[derive(Clone, Copy)]
pub(in crate::screen::output) struct Transaction {
    pub(super) anchor: usize,
    pub(super) payload: usize,
    pub(super) delimiter: usize,
    pub(super) layout: Layout,
    // Freeze the exposure before CAN and mode restoration change the offset.
    pub(super) interrupted: Option<usize>,
}

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Fixed { width: u16, slack: bool },
    Prose { rows: usize },
}

impl Transaction {
    fn writing_native_text(self, off: usize) -> bool {
        matches!(self.layout, Layout::Prose { .. }) && off > self.payload && off < self.committed()
    }

    pub(in crate::screen::output) fn rows(self) -> usize {
        match self.layout {
            Layout::Fixed { .. } => 1,
            Layout::Prose { rows } => rows,
        }
    }

    fn committed(self) -> usize {
        self.delimiter
            + match self.layout {
                Layout::Fixed { slack: false, .. } => 1, // LF
                _ => 2,                                  // IND or LF/CR
            }
    }

    fn phase(self, off: usize) -> Phase {
        if off < self.payload {
            Phase::Preparing
        } else if off < self.delimiter {
            Phase::Payload
        } else if off < self.committed() {
            Phase::Delimiter
        } else {
            Phase::ReservingDock
        }
    }

    pub(in crate::screen::output) fn finish(
        self,
        dock: Option<&mut Dock>,
        min_width: u16,
        min_height: Option<u16>,
    ) -> PublicationStatus {
        use PublicationStatus::*;
        let Some(dock) = dock else { return Uncertain };
        let Some(off) = self.interrupted else {
            match self.layout {
                Layout::Fixed { slack: true, .. } => {
                    dock.top += 1;
                    dock.cursor = dock.top;
                }
                Layout::Prose { rows } => {
                    dock.top = (usize::from(dock.top) + rows)
                        .min(usize::from(dock.size.1 - dock.rows))
                        as u16;
                    dock.cursor = dock.top + dock.rows - 1;
                }
                _ => {}
            }
            return if min_height.is_none() {
                Published
            } else {
                Uncertain
            };
        };
        if off >= self.committed() {
            // The delimiter is irreversible. The cursor is now in the blank
            // reservation, not in the paragraph. Without a cursor report we
            // must reserve afresh: the old dock's top no longer applies.
            dock.parked = true;
            return Uncertain;
        }
        if off <= self.payload {
            return Cancelled;
        }
        let Layout::Fixed { width, .. } = self.layout else {
            unreachable!("started prose always drains through its delimiter")
        };
        let h = min_height.unwrap_or(dock.size.1);
        // Fixed publication can leave the old composer below the
        // tentative row. It, too, can push that row into scrollback.
        let fits = if min_width != 0 {
            let rows = |w: u16| usize::from(w.max(1).div_ceil(min_width));
            // Only occupied lines and the cursor can displace the
            // prefix. Empty reservation below them is disposable.
            let occupied = dock
                .lines
                .iter()
                .rposition(|line| line.width != 0)
                .map_or(0, |i| i + 1);
            let suffix = dock.lines[..occupied]
                .iter()
                .map(|line| rows(line.width))
                .sum::<usize>();
            let below = usize::from(dock.cursor.saturating_sub(dock.top));
            rows(width) + suffix + below.saturating_sub(occupied) <= usize::from(h)
        } else {
            false
        };
        if off >= self.delimiter {
            dock.lines.insert(
                0,
                DockRow {
                    width,
                    prior_width: 0,
                    entered: 0,
                },
            );
        }
        if fits {
            dock.rollback = true;
            return Cancelled;
        }
        dock.position_lost = true;
        Uncertain
    }
}

impl Pending {
    pub(in crate::screen::output) fn writing_native_text(&self) -> bool {
        self.publication
            .is_some_and(|tx| tx.interrupted.is_none() && tx.writing_native_text(self.off))
    }

    pub(in crate::screen::output) fn publication_boundary(
        &mut self,
        previous: &Option<Dock>,
        sync_open: bool,
    ) -> usize {
        let Some(tx) = self.publication else {
            return self.buf.len();
        };
        if tx.interrupted.is_some() {
            return self.buf.len();
        }
        let phase = tx.phase(self.off);
        // Once the dock is erased and the first payload byte is accepted,
        // native prose is just text and SGR under autowrap. Finish through
        // LF/CR at the terminal's current width: stopping would drop the suffix,
        // and replaying could duplicate a prefix already in scrollback.
        // The old dock reservation, unlike the text, depends on geometry.
        let finish = tx.writing_native_text(self.off)
            || matches!(tx.layout, Layout::Fixed { .. }) && phase == Phase::ReservingDock;
        if self.min_height.is_some() && !finish {
            if self.off < tx.anchor {
                self.dock.clone_from(previous);
            } else if let Some(dock) = &mut self.dock {
                if phase == Phase::ReservingDock {
                    dock.cursor = dock.top + (self.off - tx.committed()) as u16;
                } else if self.off < tx.delimiter {
                    dock.cursor = dock.top;
                    dock.x =
                        ansi::interrupted_column(&self.buf[..self.off], tx.anchor, dock.size.0);
                }
            }
            self.publication = Some(Transaction {
                interrupted: Some(self.off),
                ..tx
            });
            self.abandon_paint(sync_open);
            return self.buf.len();
        }
        match phase {
            Phase::Preparing => tx.payload,
            Phase::Payload => tx.delimiter,
            Phase::Delimiter => tx.committed(),
            _ => self.buf.len(),
        }
    }
}
