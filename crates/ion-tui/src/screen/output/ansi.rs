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

/// Replay cursor moves, dock erasure and styled text in a frame or inline row.
/// This runs on interrupted writes, not on every cell of every frame.
pub(super) fn interrupted_column(buf: &[u8], entered: usize, w: u16) -> u16 {
    let Some(start) = buf[..entered].iter().rposition(|&b| b == 0x1b) else {
        return 0;
    };
    // Relative paint sets the column before entering the row. Include
    // that CHA when replaying a completed vertical move.
    let start = if matches!(buf[entered - 1], b'A' | b'B') {
        buf[..start]
            .iter()
            .rposition(|&b| b == 0x1b)
            .unwrap_or(start)
    } else {
        start
    };
    // A split scalar completes after the resize, not before reflow.
    let prefix = buf[start..]
        .utf8_chunks()
        .next()
        .map_or("", |chunk| chunk.valid());
    let mut x = 0;
    for seq in prefix.split('\x1b').skip(1) {
        let Some(run) = seq.strip_prefix('[') else {
            break;
        };
        let Some(end) = run.find(['H', 'G', 'A', 'B', 'J', 'K', 'L', 'm']) else {
            break;
        };
        if matches!(run.as_bytes()[end], b'H' | b'G') {
            // CUP and CHA both use one-based columns.
            let col = run[..end].rsplit(';').next().unwrap_or_default();
            let Ok(col) = col.parse::<u16>() else {
                break;
            };
            x = usize::from(col.saturating_sub(1));
        }
        x += crate::display::width(&run[end + 1..], w);
    }
    x.min(usize::from(w.saturating_sub(1))) as u16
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
fn interrupted_row_counts_cells_from_the_last_completed_move() {
    let first = "\x1b[2;4H";
    let row = format!("{first}abc\x1b[0m猫\x1b[2;21Hé");
    let column = |buf: &[u8]| interrupted_column(buf, first.len(), 80);
    assert_eq!(column(row.as_bytes()), 21);
    assert_eq!(column(&row.as_bytes()[..row.len() - 1]), 20);
    assert_eq!(column(&row.as_bytes()[..row.len() - 3]), 8);
}

#[test]
fn clicolor_zero_disables_color() {
    assert!(!use_color(Some(OsStr::new("0"))));
    assert!(use_color(Some(OsStr::new("1"))));
    assert!(use_color(None));
}
