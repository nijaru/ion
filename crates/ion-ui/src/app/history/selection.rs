use std::{
    ops::Range,
    sync::{Arc, Weak},
};

use crate::{
    Frame, Pointer,
    app::{Surface, TuiApp},
    screen::CLIPBOARD_LIMIT,
};

pub(in crate::app) struct PointerFrame {
    frame: Weak<Frame>,
    surface: Surface,
    live: Range<u16>,
    log: Option<(super::log::Request, usize)>,
}

pub(in crate::app) struct Drag {
    frame: Arc<Frame>,
    live: Range<u16>,
    anchor: usize,
    focus: usize,
}

impl Drag {
    fn cell(&self, x: u16, y: u16) -> usize {
        let w = self.frame.size().0;
        let y = y.clamp(self.live.start, self.live.end - 1);
        usize::from(y) * usize::from(w) + usize::from(x.min(w - 1))
    }

    fn lead(&self, mut i: usize) -> usize {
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
        let end = self.lead(self.anchor.max(self.focus));
        self.lead(self.anchor.min(self.focus))..end + usize::from(self.frame.cells()[end].width)
    }

    fn text(&self) -> Result<String, ()> {
        let w = usize::from(self.frame.size().0);
        let mut text = String::new();
        let mut spaces = 0;
        let range = self.range();
        let start = range.start;
        let mut body = start.max(start / w * w + usize::from(crate::display::margin(w as u16)));
        for i in range {
            if i % w == 0 && i != start {
                let next = self.frame.continuation(i / w);
                body = i + usize::from(next.indent);
                if let Some(gap) = next.gap {
                    spaces = gap;
                } else {
                    spaces = 0;
                    text.push('\n');
                }
            }
            if i < body {
                continue;
            }
            let cell = &self.frame.cells()[i];
            if cell.width == 0 {
                continue;
            }
            if cell.ch == ' ' {
                spaces += 1;
                continue;
            }
            if text.len() + spaces >= CLIPBOARD_LIMIT {
                return Err(());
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
    pub(in crate::app) fn stage_pointer(&mut self, live: Range<u16>) {
        let surface = self.surface();
        self.session.pointer_frame =
            (!self.inline() && surface != Surface::Picker).then(|| PointerFrame {
                frame: Weak::new(),
                surface,
                live,
                log: self
                    .session
                    .log
                    .as_ref()
                    .and_then(super::log::Log::source)
                    .map(|(req, top)| (req.clone(), top)),
            });
    }

    pub(in crate::app) fn acknowledge_pointer<W: std::io::Write>(
        &mut self,
        out: &crate::ShadowDiff<W>,
    ) {
        // Until the submitted paint drains, shadow() can still be the previous
        // frame. Never pair those cells with the new frame's row mapping.
        if let Some(source) = &mut self.session.pointer_frame {
            source.frame = out.snapshot().unwrap_or_default();
        }
    }

    pub(in crate::app) fn pointer(&mut self, kind: Pointer, x: u16, y: u16) -> bool {
        let Some((source, frame)) = self
            .session
            .pointer_frame
            .as_ref()
            .filter(|source| source.surface == self.surface() && !self.inline())
            .and_then(|source| Some((source, source.frame.upgrade()?)))
            .filter(|(_, frame)| frame.size() == self.ui.size)
        else {
            self.session.drag = None;
            if let Some(log) = &mut self.session.log {
                log.cancel_drag();
            }
            return false;
        };
        if let Some(log) = &mut self.session.log {
            if source.log.as_ref().map(|(req, top)| (req, *top)) != log.source() {
                log.cancel_drag();
                return false;
            }
            return log.pointer(kind, x, y, frame.size());
        }
        if kind == Pointer::Down {
            self.session.drag = None;
            if !source.live.contains(&y) || x >= self.ui.size.0 {
                return false;
            }
            let mut drag = Drag {
                frame,
                live: source.live.clone(),
                anchor: 0,
                focus: 0,
            };
            drag.anchor = drag.cell(x, y);
            drag.focus = drag.anchor;
            self.session.drag = Some(drag);
            return true;
        }
        let Some(drag) = &mut self.session.drag else {
            return false;
        };
        drag.focus = drag.cell(x, y);
        if kind == Pointer::Up {
            self.session.copy_notice = match drag.text() {
                Ok(text) if text.is_empty() => None,
                Ok(text) => {
                    self.session.copy = Some(text);
                    Some("Clipboard copy requested · Selection")
                }
                Err(()) => Some("Selection exceeds 64 KiB clipboard limit"),
            };
            self.session.drag = None;
        }
        true
    }
}
