use std::io::{self, IsTerminal};

use super::ProviderItem;
use crate::Result;

pub(super) fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

#[cfg(unix)]
pub(super) async fn choose(title: &str, rows: &[ProviderItem]) -> Result<Option<String>> {
    use std::time::Duration;

    use ion_tui::{Decoder, TermEvent};
    use tokio::io::AsyncReadExt;

    let _mode = Raw::new()?;
    let mut rx = ion_proto::stdio::stdin()?;
    let mut decoder = Decoder::default();
    select(title, rows, async || {
        let mut partial = false;
        loop {
            let mut buf = [0];
            let events = if partial {
                match tokio::time::timeout(Duration::from_millis(40), rx.read(&mut buf)).await {
                    Ok(Ok(0)) => return Ok(None),
                    Ok(res) => {
                        res?;
                        decoder.feed(&buf)
                    }
                    Err(_) => {
                        partial = false;
                        decoder.expire_escape().into_iter().collect()
                    }
                }
            } else {
                if rx.read(&mut buf).await? == 0 {
                    return Ok(None);
                }
                decoder.feed(&buf)
            };
            partial |= buf == [27];
            if let Some(TermEvent::Key(key)) = events.into_iter().next() {
                return Ok(Some(key));
            }
        }
    })
    .await
}

#[cfg(windows)]
pub(super) async fn choose(title: &str, rows: &[ProviderItem]) -> Result<Option<String>> {
    let _out = ion_tui::ConsoleOutput::enable()?;
    let tty = ion_tui::ConsoleInput::open()?;
    select(title, rows, async || tty.key().await.map(Some)).await
}

#[cfg(any(unix, windows))]
async fn select(
    title: &str,
    rows: &[ProviderItem],
    mut key: impl AsyncFnMut() -> io::Result<Option<ion_tui::Key>>,
) -> Result<Option<String>> {
    use std::io::Write;

    use ion_tui::Key;

    let mut i = 0;
    let mut top = 0;
    let n = rows.len().min(9);
    if n == 0 {
        return Ok(None);
    }
    println!("{title}");
    draw(rows, top, n, i, false)?;
    while let Some(key) = key().await? {
        match key {
            Key::Up | Key::Char('k') => i = (i + rows.len() - 1) % rows.len(),
            Key::Down | Key::Char('j') => i = (i + 1) % rows.len(),
            Key::Char(c @ '1'..='9') if (c as usize - '1' as usize) < n => {
                i = c as usize - '1' as usize;
            }
            Key::Enter => return Ok(Some(rows[i].id.clone())),
            Key::Escape | Key::Ctrl('c') | Key::Char('q') => return Ok(None),
            _ => continue,
        }
        top = top.clamp(i.saturating_sub(n - 1), i);
        draw(rows, top, n, i, true)?;
    }

    fn draw(rows: &[ProviderItem], top: usize, n: usize, i: usize, redraw: bool) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if redraw {
            write!(out, "\x1b[{n}A")?;
        }
        write!(out, "\x1b[?7l")?;
        for (j, row) in rows.iter().enumerate().skip(top).take(n) {
            let mark = if j == i { '>' } else { ' ' };
            let hotkey = if j < 9 { (b'1' + j as u8) as char } else { ' ' };
            writeln!(out, "\r\x1b[2K{mark} {hotkey}  {}", row.label)?;
        }
        write!(out, "\x1b[?7h")?;
        out.flush()
    }
    Ok(None)
}

#[cfg(unix)]
struct Raw(nix::sys::termios::Termios);

#[cfg(unix)]
impl Raw {
    fn new() -> nix::Result<Self> {
        use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};

        let stdin = io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut mode = saved.clone();
        cfmakeraw(&mut mode);
        mode.output_flags = saved.output_flags;
        tcsetattr(&stdin, SetArg::TCSANOW, &mode)?;
        Ok(Self(saved))
    }
}

#[cfg(unix)]
impl Drop for Raw {
    fn drop(&mut self) {
        use nix::sys::termios::{SetArg, tcsetattr};

        // Discard selector typeahead before canonical input is re-enabled.
        let _ = tcsetattr(io::stdin(), SetArg::TCSAFLUSH, &self.0);
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) async fn choose(_: &str, _: &[ProviderItem]) -> Result<Option<String>> {
    Err(crate::setup::input("interactive selector unavailable; specify a provider name").into())
}
