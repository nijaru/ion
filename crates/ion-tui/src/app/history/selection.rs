use std::ops::Range;

use crate::{Frame, Pointer, app::TuiApp, screen::CLIPBOARD_LIMIT};

pub(in crate::app) struct Drag {
    frame: Frame,
    live: Range<u16>,
    anchor: usize,
    focus: usize,
}

impl Drag {
    fn cell(&self, x: u16, y: u16) -> usize {
        let w = self.frame.size().0;
        let y = y.clamp(self.live.start, self.live.end - 1);
        let mut i = usize::from(y) * usize::from(w) + usize::from(x.min(w - 1));
        while self.frame.cells()[i].width == 0 {
            i -= 1;
        }
        i
    }

    pub(in crate::app) fn matches(&self, frame: &Frame, live: &Range<u16>) -> bool {
        self.live == *live && self.frame.same_rows(frame, live.clone())
    }

    pub(in crate::app) fn range(&self) -> Range<usize> {
        if self.anchor == self.focus {
            return 0..0;
        }
        let end = self.anchor.max(self.focus);
        self.anchor.min(self.focus)..end + usize::from(self.frame.cells()[end].width)
    }

    fn text(&self) -> Result<String, ()> {
        let w = usize::from(self.frame.size().0);
        let mut text = String::new();
        let mut spaces = 0;
        let range = self.range();
        let start = range.start;
        for i in range {
            if i % w == 0 && i != start {
                spaces = 0;
                text.push('\n');
            }
            let cell = &self.frame.cells()[i];
            if cell.width == 0 {
                continue;
            }
            if cell.ch == ' ' {
                spaces += 1;
                continue;
            }
            text.extend(std::iter::repeat_n(' ', spaces));
            spaces = 0;
            self.frame.push_cell(i, &mut text);
            if text.len() > CLIPBOARD_LIMIT {
                return Err(());
            }
        }
        text.truncate(text.trim_end().len());
        Ok(text)
    }
}

impl TuiApp {
    pub(in crate::app) fn transcript_pointer(&mut self, kind: Pointer, x: u16, y: u16) -> bool {
        if kind == Pointer::Down {
            self.drag = None;
            let layout = self.dock_layout();
            if !layout.live.contains(&y) || x >= self.size.0 {
                return false;
            }
            // Snapshot only on press, not on every streamed frame. A changed
            // transcript cancels the drag rather than copying different cells.
            let frame = self.frame_into(&layout, Frame::new(self.size.0, self.size.1));
            let mut drag = Drag {
                frame,
                live: layout.live,
                anchor: 0,
                focus: 0,
            };
            drag.anchor = drag.cell(x, y);
            drag.focus = drag.anchor;
            self.drag = Some(drag);
            return true;
        }
        let Some(drag) = &mut self.drag else {
            return false;
        };
        drag.focus = drag.cell(x, y);
        if kind == Pointer::Up {
            self.copy_notice = match drag.text() {
                Ok(text) if text.is_empty() => None,
                Ok(text) => {
                    self.copy = Some(text);
                    Some("Clipboard copy requested · Selection")
                }
                Err(()) => Some("Selection exceeds 64 KiB clipboard limit"),
            };
            self.drag = None;
        }
        true
    }
}
