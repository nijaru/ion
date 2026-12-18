use std::{
    ffi::OsStr,
    io::{self, Write},
    sync::LazyLock,
};

use crossterm::style::{Colored, SetBackgroundColor, SetForegroundColor};

use super::Style;

pub(super) fn mode(buf: &mut Vec<u8>, marks: &mut Vec<(usize, u8)>, seq: &[u8], flags: u8) {
    buf.extend_from_slice(seq);
    marks.push((buf.len(), flags));
}

pub(super) fn position(buf: &mut Vec<u8>, x: u16, y: u16) -> io::Result<()> {
    write!(buf, "\x1b[{};{}H", u32::from(y) + 1, u32::from(x) + 1)
}

fn use_color(clicolor: Option<&OsStr>) -> bool {
    clicolor != Some(OsStr::new("0"))
}

pub(super) fn attributes(
    buf: &mut Vec<u8>,
    mut style: Style,
    palette: Option<&crate::palette::Palette>,
) -> io::Result<()> {
    buf.extend_from_slice(b"\x1b[0m");
    static COLOR: LazyLock<bool> =
        LazyLock::new(|| use_color(std::env::var_os("CLICOLOR").as_deref()));
    if *COLOR && !Colored::ansi_color_disabled_memoized() {
        if let Some(palette) = palette {
            style = palette.resolve(style);
        }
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

#[test]
fn clicolor_zero_disables_color() {
    assert!(!use_color(Some(OsStr::new("0"))));
    assert!(use_color(Some(OsStr::new("1"))));
    assert!(use_color(None));
}
