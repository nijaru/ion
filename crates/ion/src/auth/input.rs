use std::io::{self, Write};

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub(super) const LIMIT: usize = 8 * 1024;

pub(super) enum Line {
    End,
    Overflow,
    Text(Vec<u8>),
}

pub(super) async fn line(mut src: impl AsyncBufRead + Unpin, terminal: bool) -> io::Result<Line> {
    let mut buf = Vec::new();
    let mut overflow = false;
    loop {
        let chunk = src.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        let mut n = 0;
        let mut done = false;
        for &b in chunk {
            n += 1;
            match b {
                b'\n' => {
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    done = true;
                    break;
                }
                4 if terminal => break,
                8 | 127 if terminal && !overflow => erase(&mut buf),
                21 if terminal && !overflow => buf.clear(),
                _ if buf.len() < LIMIT || (buf.len() == LIMIT && b == b'\r') => buf.push(b),
                _ if !terminal => return Ok(Line::Overflow),
                _ => overflow = true,
            }
        }
        let eof = terminal && !done && chunk.get(n - 1) == Some(&4);
        src.consume(n);
        if done || eof {
            if done && !overflow && buf.len() <= LIMIT {
                return Ok(Line::Text(buf));
            }
            break;
        }
    }
    Ok(if overflow || buf.len() > LIMIT {
        Line::Overflow
    } else if buf.is_empty() {
        Line::End
    } else {
        Line::Text(buf)
    })
}

pub(super) fn prompt(s: &str) -> io::Result<()> {
    print!("{s}");
    io::stdout().flush()
}

fn erase(buf: &mut Vec<u8>) {
    while buf.pop().is_some_and(|b| b & 0xc0 == 0x80) {}
}

#[cfg(unix)]
pub(super) struct Hidden(rustix::termios::Termios);

#[cfg(unix)]
impl Hidden {
    pub(super) fn open() -> io::Result<Self> {
        use rustix::termios::{
            InputModes, LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr,
        };

        let stdin = io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut mode = saved.clone();
        mode.local_modes
            .remove(LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ICANON);
        mode.input_modes
            .remove(InputModes::IXON | InputModes::IGNCR | InputModes::INLCR);
        mode.input_modes.insert(InputModes::ICRNL);
        mode.special_codes[SpecialCodeIndex::VMIN] = 1;
        mode.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&stdin, OptionalActions::Flush, &mode)?;
        Ok(Self(saved))
    }
}

#[cfg(unix)]
impl Drop for Hidden {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};

        // Login input must not be delivered to the shell or the resumed composer.
        let _ =
            rustix::io::retry_on_intr(|| tcsetattr(io::stdin(), OptionalActions::Flush, &self.0));
    }
}

#[cfg(windows)]
pub(super) type Hidden = ion_ui::ConsoleInput;

#[cfg(windows)]
pub(super) async fn console(tty: &Hidden) -> crate::Result<Line> {
    use ion_tui::Key;

    let mut buf = String::new();
    let mut overflow = false;
    loop {
        match tty.key().await? {
            Key::Enter if overflow => return Ok(Line::Overflow),
            Key::Enter => return Ok(Line::Text(buf.into_bytes())),
            Key::Escape | Key::Ctrl('c') => {
                return Err(crate::setup::input("Login canceled").into());
            }
            Key::Char(c) if buf.len() + c.len_utf8() <= LIMIT && !overflow => buf.push(c),
            Key::Char(_) => overflow = true,
            Key::Backspace if !overflow => {
                buf.pop();
            }
            Key::Ctrl('u') if !overflow => buf.clear(),
            _ => {}
        }
    }
}

#[cfg(windows)]
pub(super) async fn cancel(tty: &Hidden) -> crate::Result<()> {
    while !matches!(
        tty.key().await?,
        ion_tui::Key::Escape | ion_tui::Key::Ctrl('c')
    ) {}
    Err(crate::setup::input("Login canceled").into())
}

#[cfg(not(any(unix, windows)))]
pub(super) struct Hidden;

#[cfg(not(any(unix, windows)))]
impl Hidden {
    pub(super) fn open() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn bounds_logical_lines_without_splitting_them() {
        for suffix in [b"\n".as_slice(), b"\r\n"] {
            let mut bytes = vec![b'x'; LIMIT];
            bytes.extend(suffix);
            let src = BufReader::with_capacity(7, bytes.as_slice());
            assert!(
                matches!(line(src, false).await.unwrap(), Line::Text(key) if key.len() == LIMIT)
            );
        }
        let mut bytes = vec![b'x'; LIMIT + 10];
        bytes.extend(b"http://looks-like-a-callback\r\nfresh\r\n");
        let mut src = BufReader::with_capacity(7, bytes.as_slice());
        assert!(matches!(
            line(&mut src, true).await.unwrap(),
            Line::Overflow
        ));
        assert!(matches!(line(&mut src, true).await.unwrap(), Line::Text(s) if s == b"fresh"));
        assert!(matches!(line(&mut src, true).await.unwrap(), Line::End));
    }
}
