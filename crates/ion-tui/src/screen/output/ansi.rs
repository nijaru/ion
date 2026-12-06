use std::io::{self, Write};

use crossterm::style::{Colored, SetBackgroundColor, SetForegroundColor};

use super::Style;

pub(super) fn mode(buf: &mut Vec<u8>, marks: &mut Vec<(usize, u8)>, seq: &[u8], flags: u8) {
    buf.extend_from_slice(seq);
    marks.push((buf.len(), flags));
}

pub(super) fn position(buf: &mut Vec<u8>, x: u16, y: u16) -> io::Result<()> {
    write!(buf, "\x1b[{};{}H", u32::from(y) + 1, u32::from(x) + 1)
}

pub(super) fn attributes(buf: &mut Vec<u8>, style: Style) -> io::Result<()> {
    buf.extend_from_slice(b"\x1b[0m");
    if !Colored::ansi_color_disabled_memoized() {
        if let Some(fg) = style.fg {
            write!(buf, "{}", SetForegroundColor(fg))?;
        }
        if let Some(bg) = style.bg {
            write!(buf, "{}", SetBackgroundColor(bg))?;
        }
    }
    for (on, code) in [
        (style.bold, 1),
        (style.dim, 2),
        (style.italic, 3),
        (style.underline, 4),
        (style.reverse, 7),
        (style.strike, 9),
    ] {
        if on {
            write!(buf, "\x1b[{code}m")?;
        }
    }
    Ok(())
}
