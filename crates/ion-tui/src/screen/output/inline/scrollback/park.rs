use super::{Terminal, repaint};
use crate::screen::output::{BEGIN, ShadowDiff, WriteStatus};
use std::io::{self, Write};

struct Writer {
    buf: Vec<u8>,
    allowance: usize,
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(self.allowance);
        if n == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.buf.extend_from_slice(&buf[..n]);
        self.allowance -= n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn resize_during_any_unfinished_park_leaves_shell_rows_intact() {
    let shell = "shell-a".repeat(11);
    let expected: Vec<_> = shell
        .as_bytes()
        .chunks(24)
        .map(|s| std::str::from_utf8(s).unwrap())
        .chain(["other-shell-row"])
        .collect();
    let cup = b"\x1b[3;1H";
    let erase = b"\x1b[J";
    for n in 1..BEGIN.len() + cup.len() + erase.len() {
        let mut term = Terminal::new(80, 24);
        term.feed(format!("{shell}\r\nother-shell-row\r\n").as_bytes());
        let mut out = ShadowDiff::new(Writer {
            buf: Vec::new(),
            allowance: usize::MAX,
        });
        out.set_geometry((80, 24));
        out.set_inline_origin(Some((0, 2)));
        out.enter_inline(4).unwrap();
        repaint(&mut out, 4);
        term.feed(&std::mem::take(&mut out.out.buf));
        out.out.allowance = n;
        assert_eq!(out.enter_alt(|| None).unwrap(), WriteStatus::Accepted);

        term.resize(24, 24);
        out.set_geometry((24, 24));
        out.out.allowance = usize::MAX;
        out.drain().unwrap();
        assert!(!out.out.buf.windows(3).any(|w| w == erase), "cut at {n}");
        out.enter_alt(|| None).unwrap();
        term.feed(&std::mem::take(&mut out.out.buf));
        out.leave_alt(Some(4)).unwrap();
        term.feed(&std::mem::take(&mut out.out.buf));
        assert!(
            term.lines()
                .take(expected.len())
                .eq(expected.iter().copied()),
            "cut at {n}"
        );
    }
}
