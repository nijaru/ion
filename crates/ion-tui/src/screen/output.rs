use std::{
    io::{self, Write},
    sync::{Arc, Weak},
};

use super::{Frame, Modes, Style, geometry};

mod alternate;
mod ansi;
mod clipboard;
mod inline;
mod resume;
mod status;
use ansi::{attributes, position};
pub use inline::PublicationUnit;
use inline::Transaction;
pub use resume::{ProgramResume, ResumeCommand};
pub use status::ProgramStatus;

pub const CLIPBOARD_LIMIT: usize = 64 * 1024;

const BEGIN: &[u8] = b"\x1b[?2026h";
const END: &[u8] = b"\x1b[?2026l";
const ROW_BYTES: usize = 16 * 1024;
// Short history rows should fill a useful fraction of the byte budget before
// the next input tick. Still bound work for blank or nearly empty rows.
const ROWS: u16 = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteStatus {
    Accepted,
    Drained,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationStatus {
    Published,
    Uncertain,
    Cancelled,
}

#[cfg(feature = "frame-observer")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameStamp {
    pub epoch: u64,
    pub size: (u16, u16),
    pub surface: Surface,
    pub sequence: u64,
}

#[cfg(feature = "frame-observer")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationOutcome {
    Painted,
    Transition,
    Invalidated,
}

#[cfg(feature = "frame-observer")]
static OBSERVER: std::sync::OnceLock<fn(FrameStamp, PresentationOutcome)> =
    std::sync::OnceLock::new();

/// Test fixture side channel. Never add instrumentation to the terminal stream.
#[cfg(feature = "frame-observer")]
pub fn observe_frames(observer: fn(FrameStamp, PresentationOutcome)) {
    assert!(OBSERVER.set(observer).is_ok());
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Surface {
    #[default]
    Screen,
    Inline(u16),
    Alt {
        inline: bool,
    },
}

/// A boundary between primary-screen rows acknowledged by this renderer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InlineMark {
    generation: usize,
    row: u64,
}

impl InlineMark {
    fn fresh() -> Self {
        // A different writer can have the same geometry and row count.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            row: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct DockRow {
    width: u16,
    // Width after placement, before painting (for interrupted resizes).
    prior_width: u16,
    // End of the first cursor move into this row, or zero for unchanged rows.
    entered: usize,
}

#[derive(Clone)]
struct Dock {
    size: (u16, u16),
    rows: u16,
    top: u16,
    cursor: u16,
    x: u16,
    lines: Vec<DockRow>,
    cursor_at: usize,
    parked: bool,
    position_lost: bool,
    rollback: bool,
}

impl Dock {
    fn at(size: (u16, u16), rows: u16, top: u16) -> Self {
        Self {
            size,
            rows,
            top,
            cursor: top,
            x: 0,
            lines: Vec::new(),
            cursor_at: 0,
            parked: false,
            position_lost: false,
            rollback: false,
        }
    }

    fn bottom(size: (u16, u16), rows: u16) -> Self {
        Self::at(size, rows, size.1.saturating_sub(rows))
    }

    fn surviving_top(&self, h: u16) -> u16 {
        let n = self
            .lines
            .iter()
            .rposition(|row| row.width != 0)
            .map_or(0, |i| i as u16 + 1);
        let end = (self.top + n).max(self.cursor + 1);
        self.top.saturating_sub(end.saturating_sub(h))
    }
}

fn note_resize(min_height: &mut Option<u16>, h: u16) {
    *min_height = Some(min_height.unwrap_or(h).min(h));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Preparing,
    Payload,
    Delimiter,
    ReservingDock,
    PaintingDock,
    Complete,
}

struct Pending {
    #[cfg(feature = "frame-observer")]
    epoch: u64,
    buf: Vec<u8>,
    off: usize,
    geometry: (u16, u16),
    min_height: Option<u16>,
    frame: Option<Frame>,
    surface: Option<Surface>,
    dock: Option<Dock>,
    marks: Vec<(usize, u8)>,
    publication: Option<Transaction>,
    park: Option<(usize, usize, usize)>,
    min_width: u16,
    osc: bool,
}

type Probe<W> = fn(&W) -> Option<(u16, u16)>;

impl Pending {
    // Surface changes and publication can drain separately under backpressure.
    // Only the replacement paint (or explicit teardown) presents their bytes.
    fn presents(&self) -> bool {
        self.frame.is_some() || self.surface == Some(Surface::Screen)
    }

    fn abandon_paint(&mut self, sync_open: bool) {
        // Absolute positions can now point into reflowed shell history. Finish
        // only a split UTF-8 scalar, cancel any open CSI and restore paint modes.
        let mut end = self.off;
        while self.buf.get(end).is_some_and(|b| b & 0xc0 == 0x80) {
            end += 1;
        }
        self.buf.truncate(end);
        self.buf.extend_from_slice(b"\x18\x1b[0m\x1b[?7h");
        // CAN also cancels a split BEGIN. Otherwise leave sync open for retry.
        if !sync_open && self.off < BEGIN.len() {
            self.buf.extend_from_slice(BEGIN);
        }
    }

    fn abandon_frame(&mut self, previous: Option<&Dock>, sync_open: bool) {
        self.frame = None;
        self.abandon_paint(sync_open);
        if let (Some(previous), Some(next)) = (previous, &mut self.dock)
            && self.off < next.cursor_at
        {
            let stable = next.size == previous.size
                && next.top == previous.top
                && next.rows == previous.rows;
            if let Some(row) = next
                .lines
                .iter()
                .rposition(|line| line.entered != 0 && line.entered <= self.off)
            {
                // Paint runs top to bottom with autowrap disabled. All preceding
                // widths are final. The unfinished row can itself reflow above the caret.
                next.cursor = next.top + row as u16;
                next.x = ansi::interrupted_column(
                    &self.buf[..self.off],
                    next.lines[row].entered,
                    next.size.0,
                );
                // A height shrink scrolls according to the last occupied row.
                // Unwritten rows still contain the old dock, not the new frame.
                for line in &mut next.lines[row + 1..] {
                    line.width = line.prior_width;
                }
            } else {
                // Until the first completed move, a stable dock still has its
                // previous caret. A placement change may already have scrolled.
                next.clone_from(previous);
                next.position_lost |= !stable && !BEGIN.starts_with(&self.buf[..self.off]);
            }
        }
    }

    fn check_geometry<W>(&mut self, out: &W, probe: Option<Probe<W>>) {
        if !self.osc
            && let Some(size) = probe
                .and_then(|probe| probe(out))
                .filter(|&size| size != self.geometry)
        {
            self.min_width = self.min_width.min(size.0);
            note_resize(&mut self.min_height, size.1);
        }
    }
}

pub struct ShadowDiff<W> {
    #[cfg(feature = "frame-observer")]
    epoch: u64,
    #[cfg(feature = "frame-observer")]
    sequence: u64,
    palette: Option<crate::palette::Palette>,
    inline_mark: InlineMark,
    out: W,
    shadow: Option<Arc<Frame>>,
    retired: Option<Frame>,
    reuse_frames: bool,
    scratch: Vec<u8>,
    pending: Option<Pending>,
    surface: Surface,
    geometry: (u16, u16),
    min_height: Option<u16>,
    modes: Modes,
    dock: Option<Dock>,
    inline_origin: Option<(u16, u16)>,
    reflow_width: Option<u16>,
    receipt: Option<PublicationStatus>,
    phase: Phase,
    row_bytes: usize,
    rows_left: u16,
    probe: Option<Probe<W>>,
}

// Even a same-row cursor move costs at least four bytes. Reprint a
// shorter gap only when its style and terminal advance are both known.
fn bridge_gap(
    buf: &mut Vec<u8>,
    frame: &Frame,
    gap: std::ops::Range<usize>,
    style: Option<Style>,
) -> bool {
    if gap.len() > 3
        || gap.clone().any(|i| {
            let cell = frame.cells[i];
            cell.width != 1
                || !cell.ch.is_ascii()
                || Some(cell.style) != style
                || frame.extra.contains_key(&i)
        })
    {
        return false;
    }
    buf.extend(frame.cells[gap].iter().map(|cell| cell.ch as u8));
    true
}

impl<W: Write> ShadowDiff<W> {
    pub fn with_palette(mut self, palette: Option<crate::palette::Palette>) -> Self {
        self.palette = palette;
        self
    }

    /// The terminal rewraps hard rows on shrink. Budget the inline frame
    /// for a resize down to this many columns before the next notification.
    pub fn with_reflow(mut self, width: u16) -> Self {
        self.reflow_width = Some(width.max(1));
        self
    }

    pub fn new(out: W) -> Self {
        Self::with_modes(out, Modes::default())
    }

    pub fn with_modes(out: W, modes: Modes) -> Self {
        Self {
            out,
            #[cfg(feature = "frame-observer")]
            epoch: 0,
            #[cfg(feature = "frame-observer")]
            sequence: 0,
            palette: None,
            modes,
            dock: None,
            inline_origin: None,
            reflow_width: None,
            inline_mark: InlineMark::fresh(),
            shadow: None,
            retired: None,
            reuse_frames: false,
            scratch: Vec::new(),
            pending: None,
            surface: Surface::Screen,
            geometry: (0, 0),
            min_height: None,
            receipt: None,
            phase: Phase::Complete,
            row_bytes: ROW_BYTES,
            rows_left: ROWS,
            probe: None,
        }
    }

    pub fn probe_geometry(&mut self, probe: Probe<W>) {
        self.probe = Some(probe);
    }

    pub fn has_pending_output(&self) -> bool {
        self.pending.is_some()
    }

    /// A started native paragraph can keep draining across geometry changes.
    pub fn can_stream_native_text(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(Pending::writing_native_text)
    }

    pub fn writing_frame(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.frame.is_some())
    }

    pub fn shadow(&self) -> Option<&Frame> {
        self.shadow
            .as_deref()
            .filter(|_| self.phase == Phase::Complete)
    }

    /// A non-owning handle to the last completed paint. Upgrade on pointer-down
    /// only; retaining this handle does not prevent frame storage reuse.
    pub fn snapshot(&self) -> Option<Weak<Frame>> {
        self.shadow
            .as_ref()
            .filter(|_| self.phase == Phase::Complete)
            .map(Arc::downgrade)
    }

    /// Builds a blank frame using retired storage, never the shadow or a pending write.
    pub fn frame(&mut self, w: u16, h: u16) -> Frame {
        self.reuse_frames = true;
        if let Some(mut frame) = self.retired.take() {
            frame.reset(w, h);
            frame
        } else {
            Frame::new(w, h)
        }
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
            self.invalidate_geometry(size);
        }
    }

    pub fn invalidate_geometry(&mut self, (w, h): (u16, u16)) {
        #[cfg(feature = "frame-observer")]
        {
            self.epoch += 1;
        }
        self.inline_mark = InlineMark::fresh();
        self.shadow = None;
        note_resize(&mut self.min_height, h);
        if let Some(p) = self.pending.as_mut().filter(|p| !p.osc) {
            p.min_width = p.min_width.min(w);
            note_resize(&mut p.min_height, h);
        }
    }

    pub fn begin_tick(&mut self) {
        self.row_bytes = ROW_BYTES;
        // Backpressure may split a synchronized repaint across ticks. Keep
        // any unspent replacement allowance until the dock is painted.
        if self.phase == Phase::PaintingDock
            || self
                .pending
                .as_ref()
                .is_some_and(|p| p.publication.is_some())
        {
            self.rows_left = self.rows_left.max(ROWS);
        } else {
            self.rows_left = ROWS;
        }
    }

    /// Upper bound for source work this tick, including items that emit no row.
    /// The byte budget or a blocked writer can still stop publication earlier.
    pub fn remaining_rows(&self) -> u16 {
        self.rows_left
    }

    /// A resized tentative line needs a cursor report before replay is safe.
    pub fn needs_rollback(&self) -> bool {
        self.receipt == Some(PublicationStatus::Cancelled)
            && self.dock.as_ref().is_some_and(|dock| dock.rollback)
    }

    pub fn take_publication(&mut self) -> Option<PublicationStatus> {
        if self.needs_rollback() {
            self.validate_rollback(None);
        }
        self.receipt.take()
    }

    pub fn drain(&mut self) -> io::Result<WriteStatus> {
        let Some(p) = &mut self.pending else {
            return Ok(WriteStatus::Drained);
        };
        p.check_geometry(&self.out, self.probe);
        if let Some(h) = p.min_height.filter(|_| p.off == 0 && p.surface.is_none()) {
            self.shadow = None;
            note_resize(&mut self.min_height, h);
            if p.publication.is_some() {
                self.receipt = Some(PublicationStatus::Cancelled);
            }
            self.pending = None;
            return Ok(WriteStatus::Drained);
        }
        if p.min_height.is_some() && p.frame.is_some() && p.off < p.buf.len() {
            p.abandon_frame(
                match self.surface {
                    Surface::Inline(_) => self.dock.as_ref(),
                    _ => None,
                },
                self.phase != Phase::Complete,
            );
        }

        while p.off < p.buf.len() {
            if let Some((start, erase, end)) = p.park {
                p.check_geometry(&self.out, self.probe);
                if p.min_height.is_some() && (start..end).contains(&p.off) {
                    // If a CSI is incomplete, CAN cancels it before the next command.
                    if p.off == start || p.off == erase {
                        p.off = end;
                    } else {
                        p.off = end - 1;
                        p.buf[p.off] = b'\x18';
                    }
                    p.park = None;
                    p.dock = self.dock.clone();
                    if let Some(dock) = &mut p.dock {
                        dock.position_lost = true;
                    }
                    if p.off == p.buf.len() {
                        break;
                    }
                }
            }
            let mut end = p.buf.len();
            if p.publication.is_some() {
                if self.row_bytes == 0 {
                    return Ok(WriteStatus::Accepted);
                }
                p.check_geometry(&self.out, self.probe);
                end = p
                    .publication_boundary(&self.dock, self.phase != Phase::Complete)
                    .min(p.off + self.row_bytes);
            }
            if let Some((start, erase, _)) = p.park {
                // Recheck the size before the cursor move and again before the erase.
                for boundary in [start, erase] {
                    if p.off < boundary {
                        end = end.min(boundary);
                    }
                }
            }
            if let Some(&(at, _)) = p.marks.first() {
                end = end.min(at);
            }
            match self.out.write(&p.buf[p.off..end]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    p.off += n;
                    if p.publication.is_some() {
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
            // OSC reports have no screen geometry to commit.
            if p.osc {
                return Ok(WriteStatus::Drained);
            }
            self.phase = if p.presents() {
                Phase::Complete
            } else if p.publication.is_some() {
                Phase::PaintingDock
            } else {
                Phase::Preparing
            };
            p.check_geometry(&self.out, self.probe);
            // Sequence numbers correspond exactly to flushed ENDs.
            #[cfg(feature = "frame-observer")]
            if p.presents()
                && let Some(report) = OBSERVER.get()
            {
                self.sequence += 1;
                let outcome = if p.min_height.is_some() {
                    PresentationOutcome::Invalidated
                } else if p.frame.is_some() {
                    PresentationOutcome::Painted
                } else {
                    PresentationOutcome::Transition
                };
                report(
                    FrameStamp {
                        epoch: p.epoch,
                        size: p.geometry,
                        surface: p.surface.unwrap_or(self.surface),
                        sequence: self.sequence,
                    },
                    outcome,
                );
            }
            if p.min_height.is_some() || matches!(p.surface, Some(Surface::Screen)) {
                self.inline_mark = InlineMark::fresh();
            }
            let retired = if p.min_height.is_some() {
                let old = self.shadow.take().and_then(Arc::into_inner);
                p.frame.or(old)
            } else if p.publication.is_some() {
                // The retained dock lines still correspond to the same
                // bottom-aligned frame indices. Paint ignores displaced rows.
                None
            } else {
                std::mem::replace(&mut self.shadow, p.frame.map(Arc::new)).and_then(Arc::into_inner)
            };
            if self.reuse_frames && retired.is_some() {
                self.retired = retired;
            }
            p.buf.clear();
            self.scratch = p.buf;
            // History swaps buffers without rebuilding the primary dock.
            match (self.surface, p.surface) {
                (Surface::Alt { .. }, None)
                | (_, Some(Surface::Alt { inline: true }))
                | (Surface::Alt { inline: true }, Some(Surface::Inline(_))) => {
                    if let Some(h) = p.min_height {
                        note_resize(&mut self.min_height, h);
                    }
                }
                _ => self.min_height = p.min_height,
            }
            if let Some(surface) = p.surface {
                self.surface = surface;
            }
            if let Some(tx) = p.publication {
                let status = tx.finish(p.dock.as_mut(), p.min_width, p.min_height);
                if status == PublicationStatus::Published {
                    self.inline_mark.row += tx.rows() as u64;
                }
                if status != PublicationStatus::Cancelled {
                    self.rows_left = self
                        .rows_left
                        .saturating_sub(tx.rows().min(u16::MAX as usize) as u16);
                }
                self.receipt = Some(status);
            }
            self.dock = p.dock;
        }
        Ok(WriteStatus::Drained)
    }

    pub fn paint(&mut self, frame: Frame) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let (w, h) = self.geometry;
        if self.geometry == (0, 0) || geometry(w, h) != frame.size() {
            self.set_geometry(frame.size());
        }
        let surface = match self.surface {
            Surface::Inline(n) => Surface::Inline(self.paint_rows(&frame, n)),
            surface => surface,
        };
        let resized = self.resized_inline(surface);
        if !resized && self.shadow() == Some(&frame) {
            if self.reuse_frames {
                self.retired = Some(frame);
            }
            return Ok(WriteStatus::Drained);
        }
        let (w, h) = frame.size();
        let mut buf = self.update();
        // A multiplexer can pull history into view before the PTY reports
        // growth. The caret moves with the dock; the old absolute row can
        // now contain a reply. Follow it for edits and mode 1049 returns.
        let mut anchor = self.dock.as_ref().and_then(|dock| {
            let Surface::Inline(rows) = surface else {
                return None;
            };
            if self.dock_moved(dock) {
                return None;
            }
            if dock.parked {
                (rows <= dock.rows).then_some(dock.top)
            } else {
                // Publication can retain lines without a completed paint.
                // Only a displayed frame provides an editing caret.
                (rows == dock.rows && self.shadow().is_some()).then_some(dock.cursor)
            }
        });
        let mut move_cursor = |buf: &mut Vec<u8>, x: u16, y: u16| -> io::Result<()> {
            let Some(at) = &mut anchor else {
                return position(buf, x, y);
            };
            // Complete the row move last so an interrupted write still
            // belongs to the last fully entered row (see abandon_frame).
            write!(buf, "\x1b[{}G", u32::from(x) + 1)?;
            if y > *at {
                write!(buf, "\x1b[{}B", y - *at)?;
            } else if y < *at {
                write!(buf, "\x1b[{}A", *at - y)?;
            }
            *at = y;
            Ok(())
        };
        let mut splice = None;
        let mut dock = match surface {
            Surface::Inline(n) => {
                if let Some((dock, change)) = self.splice_dock(&mut buf, n, &frame)? {
                    splice = Some(change);
                    Some(dock)
                } else {
                    Some(self.prepare_dock(&mut buf, n, None)?)
                }
            }
            _ => None,
        };
        let (top, physical) = dock
            .as_ref()
            .map_or((0, 0), |d| (h.saturating_sub(d.rows), d.top));
        if let Some(dock) = &mut dock {
            dock.lines.clear();
        }
        let old = self
            .shadow
            .as_ref()
            .filter(|_| !resized || splice.is_some());
        let splice = splice.unwrap_or_default();
        let previous = self
            .dock
            .as_ref()
            .filter(|_| dock.is_some() && old.is_some());
        buf.extend_from_slice(b"\x1b[?25l\x1b[?7l");
        let reset = self.reset_style();
        let mut style = reset;
        for y in top..h {
            let row = usize::from(y) * usize::from(w);
            let old_y = splice.previous(y);
            let prior = previous
                .zip(old_y)
                .and_then(|(d, y)| d.lines.get(usize::from(y - (h - d.rows))));
            let old_row = usize::from(old_y.unwrap_or_default()) * usize::from(w);
            let old = old.filter(|_| dock.is_none() || prior.is_some());
            // Printed spaces can wrap on resize. Erase the blank suffix instead
            // so the terminal reflows exactly the width tracked by the dock.
            let painted = if dock.is_some() {
                frame.painted_width(y)
            } else {
                w
            };
            let mut entered = 0;
            let mut x = 0;
            let mut at = None;
            let mut move_to = |buf: &mut Vec<u8>, x| -> io::Result<()> {
                move_cursor(buf, x, physical + (y - top))?;
                if entered == 0 {
                    entered = buf.len();
                }
                Ok(())
            };
            let mut repaint_tail = false;
            while x < painted {
                let i = row + usize::from(x);
                let cell = frame.cells[i];
                if cell.width == 0 {
                    x += 1;
                    continue;
                }
                let n = u16::from(cell.width);
                let end = i + usize::from(n);
                if repaint_tail
                    || old.is_none_or(|old| {
                        let j = old_row + usize::from(x);
                        old.cells[j..j + usize::from(n)] != frame.cells[i..end]
                            || old.extra.get(&j) != frame.extra.get(&i)
                    })
                {
                    if at != Some(x)
                        && !at.is_some_and(|start| {
                            bridge_gap(&mut buf, &frame, row + usize::from(start)..i, style)
                        })
                    {
                        move_to(&mut buf, x)?;
                    }
                    if style != Some(cell.style) {
                        style = Some(cell.style);
                        attributes(&mut buf, cell.style, self.palette.as_ref())?;
                    }
                    if let Some(s) = frame.extra.get(&i) {
                        buf.extend_from_slice(s.as_bytes());
                        // Terminals without grapheme shaping can advance by
                        // several glyphs and overwrite unchanged neighbors.
                        repaint_tail = true;
                        at = None;
                    } else {
                        buf.extend_from_slice(cell.ch.encode_utf8(&mut [0; 4]).as_bytes());
                        at = (n == 1).then_some(x + n);
                    }
                }
                x += n;
            }
            if let Some(dock) = &mut dock {
                if painted < w && (repaint_tail || prior.is_none_or(|line| line.width > painted)) {
                    if at != Some(painted) {
                        move_to(&mut buf, painted)?;
                    }
                    if style != reset {
                        buf.extend_from_slice(b"\x1b[0m");
                        style = reset;
                    }
                    buf.extend_from_slice(b"\x1b[K");
                }
                dock.lines.push(DockRow {
                    width: painted,
                    prior_width: prior.map_or(0, |r| r.width),
                    entered,
                });
            }
        }
        if style != reset {
            buf.extend_from_slice(b"\x1b[0m");
        }
        if let Some((x, y)) = frame.cursor() {
            let y = physical + y.saturating_sub(top);
            move_cursor(&mut buf, x, y)?;
            if let Some(dock) = &mut dock {
                dock.cursor = y;
                dock.x = x;
                dock.cursor_at = buf.len();
            }
            buf.extend_from_slice(b"\x1b[?25h");
        } else if let Some(dock) = &mut dock {
            dock.cursor = physical + dock.rows.saturating_sub(1);
            dock.x = 0;
            move_cursor(&mut buf, 0, dock.cursor)?;
            dock.cursor_at = buf.len();
        }
        buf.extend_from_slice(b"\x1b[?7h");
        let dock = dock.or_else(|| self.dock.clone());
        self.start(buf, Some(frame), None, dock, Vec::new(), None)
    }

    pub fn enter_inline(&mut self, rows: u16) -> io::Result<WriteStatus> {
        self.require_idle()?;
        match self.surface {
            Surface::Alt { .. } => return self.leave_alt(Some(rows)),
            Surface::Inline(_) => {
                self.surface = Surface::Inline(rows);
                return Ok(WriteStatus::Drained);
            }
            Surface::Screen => {}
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

    // SGR reset is not the application's plain style when the terminal
    // foreground needs correction. Emit it even for a leading plain run,
    // and restore terminal defaults after the last run.
    fn reset_style(&self) -> Option<Style> {
        let plain = Style::default();
        self.palette
            .as_ref()
            .is_none_or(|p| p.resolve(plain) == plain)
            .then_some(plain)
    }

    fn update(&mut self) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.scratch);
        if self.phase == Phase::Complete {
            buf.extend_from_slice(BEGIN);
        }
        buf
    }

    fn osc(&mut self, bytes: Vec<u8>) -> io::Result<WriteStatus> {
        self.require_idle()?;
        self.queue(bytes, None, None, None, Vec::new(), None);
        if let Some(p) = &mut self.pending {
            p.osc = true;
        }
        self.drain()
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
        buf: Vec<u8>,
        frame: Option<Frame>,
        surface: Option<Surface>,
        dock: Option<Dock>,
        marks: Vec<(usize, u8)>,
        publication: Option<Transaction>,
    ) -> io::Result<WriteStatus> {
        self.queue(buf, frame, surface, dock, marks, publication);
        self.drain()
    }

    fn queue(
        &mut self,
        buf: Vec<u8>,
        frame: Option<Frame>,
        surface: Option<Surface>,
        dock: Option<Dock>,
        marks: Vec<(usize, u8)>,
        publication: Option<Transaction>,
    ) {
        let mut pending = Pending {
            #[cfg(feature = "frame-observer")]
            epoch: self.epoch,
            buf,
            off: 0,
            geometry: self.geometry,
            min_height: None,
            frame,
            surface,
            dock,
            marks,
            publication,
            park: None,
            min_width: self.geometry.0,
            osc: false,
        };
        if pending.presents() {
            pending.buf.extend_from_slice(END);
        }
        self.pending = Some(pending);
    }
}
