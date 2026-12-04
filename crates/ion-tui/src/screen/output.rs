use std::io::{self, Write};

use unicode_segmentation::UnicodeSegmentation;

use super::{Frame, Modes, Style, glyph};

mod ansi;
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
    },
}

struct Pending {
    buf: Vec<u8>,
    off: usize,
    geometry: (u16, u16),
    resized: bool,
    frame: Option<Frame>,
    surface: Option<Surface>,
    marks: Vec<(usize, u8)>,
    lf: Option<usize>,
    lf_written: bool,
}

type Probe<W> = fn(&W) -> Option<(u16, u16)>;

pub struct ShadowDiff<W> {
    out: W,
    shadow: Option<Frame>,
    pending: Option<Pending>,
    surface: Surface,
    geometry: (u16, u16),
    modes: Modes,
    inline_geometry: Option<(u16, u16, u16)>,
    row: Option<RowStatus>,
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
            inline_geometry: None,
            shadow: None,
            pending: None,
            surface: Surface::Screen,
            geometry: (0, 0),
            row: None,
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

    pub fn set_geometry(&mut self, size: (u16, u16)) {
        if self.geometry != size {
            self.geometry = size;
            self.shadow = None;
            if let Some(p) = &mut self.pending {
                p.resized |= p.geometry != size;
            }
        }
    }

    pub(crate) fn invalidate_geometry(&mut self) {
        self.shadow = None;
        if let Some(p) = &mut self.pending {
            p.resized = true;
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
            if p.lf.is_some() {
                self.row = Some(RowStatus::Cancelled);
            }
            self.pending = None;
            return Ok(WriteStatus::Drained);
        }
        while p.off < p.buf.len() {
            if p.lf == Some(p.off) {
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
            if let Some(lf) = p.lf {
                if self.row_bytes == 0 {
                    return Ok(WriteStatus::Accepted);
                }
                end = end.min(p.off + self.row_bytes);
                if p.off < lf {
                    end = end.min(lf);
                }
            }
            if let Some(&(at, _)) = p.marks.first() {
                end = end.min(at);
            }
            match self.out.write(&p.buf[p.off..end]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    if let Surface::Inline(rows) = self.surface
                        && (p.frame.is_some() || p.lf.is_some())
                    {
                        let (w, h) = p.geometry;
                        self.inline_geometry = Some((w, h, rows));
                    }
                    if p.lf.is_some_and(|lf| p.off <= lf && lf < p.off + n) {
                        p.lf_written = true;
                        self.rows_left -= 1;
                    }
                    p.off += n;
                    if p.lf.is_some() {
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
            p.resized |= self
                .probe
                .and_then(|probe| probe(&self.out))
                .is_some_and(|size| size != p.geometry);
            if p.resized {
                self.shadow = None;
            } else if p.lf.is_some() {
                if let Some(frame) = &mut self.shadow {
                    frame.clear();
                }
            } else {
                self.shadow = p.frame;
            }
            if let Some(surface) = p.surface {
                self.surface = surface;
            }
            if p.lf.is_some() {
                self.row = Some(if !p.resized {
                    RowStatus::Published
                } else if !p.lf_written {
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
        self.set_geometry(frame.size());
        if self.shadow.as_ref() == Some(&frame) {
            return Ok(WriteStatus::Drained);
        }
        let (w, h) = frame.size();
        let top = match self.surface {
            Surface::Inline(n) => h.saturating_sub(n),
            _ => 0,
        };
        let old = self.shadow.as_ref();
        let mut buf = BEGIN.to_vec();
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
                        position(&mut buf, x, y)?;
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
            position(&mut buf, x, y)?;
            buf.extend_from_slice(b"\x1b[?25h");
        }
        buf.extend_from_slice(b"\x1b[?7h");
        self.start(buf, Some(frame), None, Vec::new(), None)
    }

    pub fn enter_inline(&mut self, rows: u16) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let mut buf = BEGIN.to_vec();
        if !matches!(self.surface, Surface::Inline(_)) {
            for _ in 0..rows {
                buf.extend_from_slice(b"\r\n");
            }
        }
        self.start(buf, None, Some(Surface::Inline(rows)), Vec::new(), None)
    }

    pub(crate) fn clear_resized_dock(&mut self) -> io::Result<WriteStatus> {
        let (Surface::Inline(rows), Some((w, h, old_rows))) = (self.surface, self.inline_geometry)
        else {
            return Ok(WriteStatus::Drained);
        };
        if (w, h, old_rows) == (self.geometry.0, self.geometry.1, rows) {
            return Ok(WriteStatus::Drained);
        }
        self.require_idle()?;
        self.inline_geometry = None;
        let top = h.saturating_sub(old_rows);
        if top >= self.geometry.1 {
            return Ok(WriteStatus::Drained);
        }
        let mut buf = BEGIN.to_vec();
        position(&mut buf, 0, top)?;
        buf.extend_from_slice(b"\r\x1b[J");
        self.start(buf, None, Some(self.surface), Vec::new(), None)
    }

    pub(crate) fn commit_row(&mut self, line: &str) -> io::Result<Option<WriteStatus>> {
        self.require_idle()?;
        if self.rows_left == 0 {
            return Ok(None);
        }
        let (Surface::Inline(n), Some(old)) = (self.surface, &self.shadow) else {
            return Err(io::Error::other(
                "paint the inline dock before appending scrollback",
            ));
        };
        let top = old.h.saturating_sub(n);
        let mut buf = BEGIN.to_vec();
        buf.extend_from_slice(b"\x1b[?25l\x1b[?7l\x1b[0m");
        for y in top..old.h {
            position(&mut buf, 0, y)?;
            buf.extend_from_slice(b"\x1b[2K");
        }
        let mut at = Some(0);
        position(&mut buf, 0, top)?;
        for (x, (g, n)) in line.graphemes(true).scan(0, |x, g| {
            let (g, n) = glyph(g, old.w, *x);
            let at = *x;
            *x += n;
            (*x <= usize::from(old.w)).then_some((at, (g, n)))
        }) {
            if n == 0 {
                continue;
            }
            if at != Some(x) {
                position(&mut buf, x as u16, top)?;
            }
            buf.extend_from_slice(g.as_bytes());
            at = g.is_ascii().then_some(x + n);
        }
        position(&mut buf, 0, old.h - 1)?;
        // Only LF at the physical bottom publishes one row above the inline dock.
        let lf = buf.len();
        buf.extend_from_slice(b"\n\x1b[?7h");
        if self.row_bytes != ROW_BYTES && buf.len() + END.len() > self.row_bytes {
            return Ok(None);
        }
        self.start(buf, None, None, Vec::new(), Some(lf)).map(Some)
    }

    pub fn enter_alt(&mut self) -> io::Result<WriteStatus> {
        self.require_idle()?;
        if matches!(self.surface, Surface::Alt { .. }) {
            return Ok(WriteStatus::Drained);
        }
        let mut buf = BEGIN.to_vec();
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
        };
        self.start(buf, None, Some(surface), marks, None)
    }

    pub fn leave_alt(&mut self, inline_rows: u16) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let Surface::Alt { inline } = self.surface else {
            return Ok(WriteStatus::Drained);
        };
        let mut buf = BEGIN.to_vec();
        let mut marks = Vec::new();
        let flags = self.modes.get() & !Modes::MOUSE;
        mode(&mut buf, &mut marks, Modes::MOUSE_OFF, flags);
        let flags = flags & !Modes::ALT_KITTY;
        mode(&mut buf, &mut marks, b"\x1b[<u", flags);
        mode(&mut buf, &mut marks, b"\x1b[?1049l", flags & !Modes::ALT);
        if !inline {
            for _ in 0..inline_rows {
                buf.extend_from_slice(b"\r\n");
            }
        }
        self.start(buf, None, Some(Surface::Inline(inline_rows)), marks, None)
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
        marks: Vec<(usize, u8)>,
        lf: Option<usize>,
    ) -> io::Result<WriteStatus> {
        buf.extend_from_slice(END);
        self.pending = Some(Pending {
            buf,
            off: 0,
            geometry: self.geometry,
            resized: false,
            frame,
            surface,
            marks,
            lf,
            lf_written: false,
        });
        self.drain()
    }
}
