use std::io::{self, Write};

use super::{Frame, Modes, Style, geometry};

mod ansi;
mod inline;
use ansi::{attributes, mode, position};

const BEGIN: &[u8] = b"\x1b[?2026h";
const END: &[u8] = b"\x1b[?2026l";
const ROW_BYTES: usize = 16 * 1024;
const ROWS: u8 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteStatus {
    Accepted,
    Drained,
}

#[derive(Clone, Copy)]
pub(crate) enum RowStatus {
    Published,
    Uncertain,
    Cancelled,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Surface {
    #[default]
    Screen,
    Inline(u16),
    Alt {
        inline: bool,
        resized: bool,
        min_height: u16,
    },
}

#[derive(Clone, Copy)]
struct Dock {
    size: (u16, u16),
    rows: u16,
    top: u16,
    cursor: u16,
    relative: bool,
}

impl Dock {
    fn at(size: (u16, u16), rows: u16, top: u16) -> Self {
        Self {
            size,
            rows,
            top,
            cursor: top,
            relative: false,
        }
    }

    fn bottom(size: (u16, u16), rows: u16) -> Self {
        Self::at(size, rows, size.1.saturating_sub(rows))
    }

    fn surviving_top(self, h: u16) -> u16 {
        self.top
            .saturating_sub((self.top + self.rows).saturating_sub(h))
    }
}

#[derive(Clone, Copy)]
enum RowWrite {
    Scroll { lf: usize },
    Slack,
}

struct Pending {
    buf: Vec<u8>,
    off: usize,
    geometry: (u16, u16),
    resized: bool,
    frame: Option<Frame>,
    surface: Option<Surface>,
    dock: Option<Dock>,
    marks: Vec<(usize, u8)>,
    row: Option<RowWrite>,
    scrolled: bool,
}

type Probe<W> = fn(&W) -> Option<(u16, u16)>;

pub struct ShadowDiff<W> {
    out: W,
    shadow: Option<Frame>,
    pending: Option<Pending>,
    surface: Surface,
    geometry: (u16, u16),
    modes: Modes,
    dock: Option<Dock>,
    inline_origin: Option<(u16, u16)>,
    row: Option<RowStatus>,
    publishing: bool,
    row_bytes: usize,
    rows_left: u8,
    probe: Option<Probe<W>>,
}

impl<W: Write> ShadowDiff<W> {
    pub fn new(out: W) -> Self {
        Self::with_modes(out, Modes::default())
    }

    pub(crate) fn with_modes(out: W, modes: Modes) -> Self {
        Self {
            out,
            modes,
            dock: None,
            inline_origin: None,
            shadow: None,
            pending: None,
            surface: Surface::Screen,
            geometry: (0, 0),
            row: None,
            publishing: false,
            row_bytes: ROW_BYTES,
            rows_left: ROWS,
            probe: None,
        }
    }

    pub(crate) fn probe_geometry(&mut self, probe: Probe<W>) {
        self.probe = Some(probe);
    }

    pub fn shadow(&self) -> Option<&Frame> {
        self.shadow.as_ref()
    }

    pub fn into_inner(self) -> W {
        self.out
    }

    pub fn set_inline_origin(&mut self, origin: Option<(u16, u16)>) {
        self.inline_origin = origin;
    }

    pub fn set_geometry(&mut self, size: (u16, u16)) {
        if self.geometry != size {
            self.geometry = size;
            self.invalidate_geometry();
        }
    }

    pub(crate) fn invalidate_geometry(&mut self) {
        fn resize(surface: &mut Surface, h: u16) {
            if let Surface::Alt {
                resized,
                min_height,
                ..
            } = surface
            {
                *resized = true;
                *min_height = (*min_height).min(h);
            }
        }

        self.shadow = None;
        let h = self.geometry.1;
        resize(&mut self.surface, h);
        if let Some(p) = &mut self.pending {
            p.resized = true;
            if let Some(surface) = &mut p.surface {
                resize(surface, h);
            }
        }
    }

    pub(crate) fn begin_tick(&mut self) {
        self.row_bytes = ROW_BYTES;
        self.rows_left = ROWS;
    }

    pub(crate) fn take_row(&mut self) -> Option<RowStatus> {
        self.row.take()
    }

    pub fn drain(&mut self) -> io::Result<WriteStatus> {
        let Some(p) = &mut self.pending else {
            return Ok(WriteStatus::Drained);
        };
        let actual = || self.probe.and_then(|probe| probe(&self.out));
        p.resized |= actual().is_some_and(|size| size != p.geometry);
        if p.resized && p.off == 0 && p.surface.is_none() {
            self.shadow = None;
            if p.row.is_some() {
                self.row = Some(RowStatus::Cancelled);
            }
            self.pending = None;
            return Ok(WriteStatus::Drained);
        }
        let lf = match p.row {
            Some(RowWrite::Scroll { lf }) => Some(lf),
            _ => None,
        };
        while p.off < p.buf.len() {
            if lf == Some(p.off) {
                p.resized |= self
                    .probe
                    .and_then(|probe| probe(&self.out))
                    .is_some_and(|size| size != p.geometry);
                if p.resized {
                    // The prefix ends at a CSI boundary. Skip its geometry-dependent LF.
                    p.off += 1;
                }
            }
            let mut end = p.buf.len();
            if p.row.is_some() {
                if self.row_bytes == 0 {
                    return Ok(WriteStatus::Accepted);
                }
                end = end.min(p.off + self.row_bytes);
                if let Some(lf) = lf
                    && p.off < lf
                {
                    end = end.min(lf);
                }
            }
            if let Some(&(at, _)) = p.marks.first() {
                end = end.min(at);
            }
            match self.out.write(&p.buf[p.off..end]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    p.scrolled |= lf.is_some_and(|lf| p.off <= lf && lf < p.off + n);
                    p.off += n;
                    if p.row.is_some() {
                        self.row_bytes -= n;
                    }
                    if let Some(&(at, flags)) = p.marks.first()
                        && p.off == at
                    {
                        self.modes.set(flags);
                        p.marks.remove(0);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(WriteStatus::Accepted);
                }
                Err(err) => return Err(err),
            }
        }
        loop {
            match self.out.flush() {
                Ok(()) => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(WriteStatus::Accepted);
                }
                Err(err) => return Err(err),
            }
        }
        if let Some(mut p) = self.pending.take() {
            self.publishing = p.row.is_some();
            p.resized |= self
                .probe
                .and_then(|probe| probe(&self.out))
                .is_some_and(|size| size != p.geometry);
            if p.resized {
                self.shadow = None;
            } else if p.row.is_some() {
                if let Some(frame) = &mut self.shadow {
                    frame.clear();
                }
            } else {
                self.shadow = p.frame;
            }
            if let Some(surface) = p.surface {
                self.surface = surface;
            }
            self.dock = p.dock;
            if p.resized
                && let Surface::Alt { resized, .. } = &mut self.surface
            {
                *resized = true;
            }
            if let Some(row) = p.row {
                let written = matches!(row, RowWrite::Slack) || p.scrolled;
                self.rows_left -= u8::from(written);
                self.row = Some(if !p.resized {
                    RowStatus::Published
                } else if !written {
                    RowStatus::Cancelled
                } else {
                    RowStatus::Uncertain
                });
            }
        }
        Ok(WriteStatus::Drained)
    }

    pub fn paint(&mut self, frame: Frame) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let (w, h) = self.geometry;
        if self.geometry == (0, 0) || geometry(w, h) != frame.size() {
            self.set_geometry(frame.size());
        }
        let resized = self.resized_inline();
        if !resized && !self.publishing && self.shadow.as_ref() == Some(&frame) {
            return Ok(WriteStatus::Drained);
        }
        let (w, h) = frame.size();
        let mut buf = self.update();
        let mut dock = match self.surface {
            Surface::Inline(n) => Some(self.prepare_dock(&mut buf, n, None)?),
            _ => None,
        };
        let (top, physical) = dock.map_or((0, 0), |d| (h.saturating_sub(d.rows), d.top));
        let old = self.shadow.as_ref().filter(|_| !resized);
        buf.extend_from_slice(b"\x1b[?25l\x1b[?7l");
        let mut style = Style::default();
        for y in top..h {
            let row = usize::from(y) * usize::from(w);
            let mut x = 0;
            let mut at = None;
            while x < w {
                let i = row + usize::from(x);
                let cell = frame.cells[i];
                if cell.width == 0 {
                    x += 1;
                    continue;
                }
                let n = u16::from(cell.width);
                let end = i + usize::from(n);
                if old.is_none_or(|old| {
                    old.cells[i..end] != frame.cells[i..end]
                        || old.extra.get(&i) != frame.extra.get(&i)
                }) {
                    if at != Some(x) {
                        position(&mut buf, x, physical + (y - top))?;
                    }
                    if style != cell.style {
                        style = cell.style;
                        attributes(&mut buf, style)?;
                    }
                    if let Some(s) = frame.extra.get(&i) {
                        buf.extend_from_slice(s.as_bytes());
                        at = None;
                    } else {
                        buf.extend_from_slice(cell.ch.encode_utf8(&mut [0; 4]).as_bytes());
                        at = (n == 1).then_some(x + n);
                    }
                }
                x += n;
            }
        }
        if style != Style::default() {
            buf.extend_from_slice(b"\x1b[0m");
        }
        if let Some((x, y)) = frame.cursor() {
            let y = physical + y.saturating_sub(top);
            position(&mut buf, x, y)?;
            if let Some(dock) = &mut dock {
                dock.cursor = y;
            }
            buf.extend_from_slice(b"\x1b[?25h");
        } else if let Some(dock) = &mut dock {
            dock.cursor = physical + dock.rows.saturating_sub(1);
            position(&mut buf, 0, dock.cursor)?;
        }
        buf.extend_from_slice(b"\x1b[?7h");
        self.start(buf, Some(frame), None, dock.or(self.dock), Vec::new(), None)
    }

    pub fn enter_inline(&mut self, rows: u16) -> io::Result<WriteStatus> {
        self.require_idle()?;
        if matches!(self.surface, Surface::Inline(_)) {
            self.surface = Surface::Inline(rows);
            return Ok(WriteStatus::Drained);
        }
        let mut buf = self.update();
        let dock = self.open_dock(&mut buf, rows)?;
        self.start(
            buf,
            None,
            Some(Surface::Inline(rows)),
            Some(dock),
            Vec::new(),
            None,
        )
    }

    pub fn enter_alt(&mut self) -> io::Result<WriteStatus> {
        self.require_idle()?;
        if matches!(self.surface, Surface::Alt { .. }) {
            return Ok(WriteStatus::Drained);
        }
        let mut buf = self.update();
        let mut marks = Vec::new();
        let flags = self.modes.get();
        mode(&mut buf, &mut marks, b"\x1b[?1049h", flags | Modes::ALT);
        mode(
            &mut buf,
            &mut marks,
            b"\x1b[>5u",
            flags | Modes::ALT | Modes::ALT_KITTY,
        );
        mode(
            &mut buf,
            &mut marks,
            Modes::MOUSE_FORMAT_ON,
            flags | Modes::ALT | Modes::ALT_KITTY | Modes::MOUSE,
        );
        buf.extend_from_slice(b"\x1b[?1000h\x1b[2J");
        let surface = Surface::Alt {
            inline: matches!(self.surface, Surface::Inline(_)),
            resized: false,
            min_height: self.geometry.1,
        };
        self.start(buf, None, Some(surface), self.dock, marks, None)
    }

    pub fn leave_alt(&mut self, inline_rows: u16) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let Surface::Alt {
            inline,
            resized,
            min_height,
        } = self.surface
        else {
            return Ok(WriteStatus::Drained);
        };
        let mut buf = self.update();
        let mut marks = Vec::new();
        let flags = self.modes.get() & !Modes::MOUSE;
        mode(&mut buf, &mut marks, Modes::MOUSE_OFF, flags);
        let flags = flags & !Modes::ALT_KITTY;
        mode(&mut buf, &mut marks, b"\x1b[<u", flags);
        mode(&mut buf, &mut marks, b"\x1b[?1049l", flags & !Modes::ALT);
        let dock = if inline {
            self.dock.map(|mut dock| {
                if resized || dock.size != self.geometry {
                    // Growth cannot undo a shrink that already moved primary rows to history.
                    let top = dock.surviving_top(min_height);
                    dock.cursor = top + dock.cursor.saturating_sub(dock.top);
                    dock.top = top;
                    dock.relative = true;
                }
                dock
            })
        } else {
            if resized {
                self.inline_origin = None;
            }
            Some(self.open_dock(&mut buf, inline_rows)?)
        };
        self.start(
            buf,
            None,
            Some(Surface::Inline(inline_rows)),
            dock,
            marks,
            None,
        )
    }

    fn update(&self) -> Vec<u8> {
        if self.publishing {
            Vec::new()
        } else {
            BEGIN.to_vec()
        }
    }

    fn require_idle(&self) -> io::Result<()> {
        if self.pending.is_some() {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }

    fn start(
        &mut self,
        mut buf: Vec<u8>,
        frame: Option<Frame>,
        surface: Option<Surface>,
        dock: Option<Dock>,
        marks: Vec<(usize, u8)>,
        row: Option<RowWrite>,
    ) -> io::Result<WriteStatus> {
        if row.is_none() {
            buf.extend_from_slice(END);
        }
        self.pending = Some(Pending {
            buf,
            off: 0,
            geometry: self.geometry,
            resized: false,
            frame,
            surface,
            dock,
            marks,
            row,
            scrolled: false,
        });
        self.drain()
    }
}
