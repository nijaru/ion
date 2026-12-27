use std::io::{self, Write};

use super::{Modes, ShadowDiff, Surface, WriteStatus, ansi::mode};

impl<W: Write> ShadowDiff<W> {
    /// Park and switch buffers inside the next paint's synchronized update.
    pub fn enter_alt(
        &mut self,
        cursor: impl FnOnce() -> Option<(u16, u16)>,
    ) -> io::Result<WriteStatus> {
        self.require_idle()?;
        if matches!(self.surface, Surface::Alt { .. }) {
            return Ok(WriteStatus::Drained);
        }
        if self.park_inline(cursor)? == WriteStatus::Accepted {
            return Ok(WriteStatus::Accepted);
        }
        let mut buf = self.update();
        let mut marks = Vec::new();
        let flags = self.modes.get();
        mode(&mut buf, &mut marks, b"\x1b[?1049h", flags | Modes::ALT);
        mode(
            &mut buf,
            &mut marks,
            b"\x1b[>7u",
            flags | Modes::ALT | Modes::ALT_KITTY,
        );
        mode(
            &mut buf,
            &mut marks,
            Modes::MOUSE_FORMAT_ON,
            flags | Modes::ALT | Modes::ALT_KITTY | Modes::MOUSE,
        );
        buf.extend_from_slice(b"\x1b[?1002h\x1b[2J");
        let surface = Surface::Alt {
            inline: matches!(self.surface, Surface::Inline(_)),
        };
        let dock = self.dock.clone().map(|mut dock| {
            if !dock.parked {
                dock.position_lost = true;
            }
            dock
        });
        self.start(buf, None, Some(surface), dock, marks, None)
    }

    /// `Some` continues the update through the replacement inline paint.
    /// `None` restores the primary screen for teardown, without another paint.
    pub fn leave_alt(&mut self, inline_rows: Option<u16>) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let Surface::Alt { inline } = self.surface else {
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
            self.dock
                .clone()
                .filter(|dock| inline_rows.is_some() || !(dock.parked || dock.position_lost))
        } else if let Some(rows) = inline_rows {
            if self.min_height.is_some() {
                self.inline_origin = None;
            }
            Some(self.open_dock(&mut buf, rows)?)
        } else {
            None
        };
        let surface = dock.as_ref().map_or(Surface::Screen, |dock| {
            Surface::Inline(inline_rows.unwrap_or(dock.rows))
        });
        self.start(buf, None, Some(surface), dock, marks, None)
    }
}
