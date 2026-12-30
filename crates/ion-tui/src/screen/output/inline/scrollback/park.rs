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

pub(super) fn feed_prefix(term: &mut Terminal, bytes: &mut Vec<u8>) {
    // Feed complete commands before resizing; the terminal retains any
    // unfinished escape or scalar until the writer resumes.
    let mut boundary = std::str::from_utf8(bytes).map_or_else(|e| e.valid_up_to(), str::len);
    if let Some(esc) = bytes.iter().rposition(|&b| b == 0x1b)
        && !bytes[esc + 1..].iter().any(u8::is_ascii_alphabetic)
    {
        boundary = esc;
    }
    term.feed(&bytes.drain(..boundary).collect::<Vec<_>>());
}

#[test]
fn blocked_transcript_row_preserves_shell_and_retries_once_after_reflow() {
    use crate::screen::{PublicationStatus, Span, Style};
    for height in [6, 24] {
        for cut in 1.. {
            let mut term = Terminal::new(80, height);
            term.feed(b"012345678901234567890123456789\r\nother-shell-row\r\n");
            let mut out = ShadowDiff::new(Writer {
                buf: Vec::new(),
                allowance: usize::MAX,
            });
            out.set_geometry((80, height));
            out.set_inline_origin(Some((0, 2)));
            out.enter_inline(4).unwrap();
            repaint(&mut out, 4);
            term.feed(&std::mem::take(&mut out.out.buf));
            out.out.allowance = cut;
            let result = "result: 0123456789abcdef0123456789abcdef0123456789abcdef";
            let row = [Span::new(result, Style::default())];
            if out.commit_row(&row, 0).unwrap() == Some(WriteStatus::Drained) {
                break;
            }
            feed_prefix(&mut term, &mut out.out.buf);
            term.resize(24, 24);
            out.set_geometry((24, 24));
            // Cleanup can itself be interrupted. Never restart a cancelled row.
            out.out.allowance = 1;
            if out.drain().unwrap() == WriteStatus::Accepted {
                out.out.allowance = usize::MAX;
                assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
            }
            out.out.allowance = usize::MAX;
            term.feed(&std::mem::take(&mut out.out.buf));
            let shell = "012345678901234567890123456789other-shell-row";
            assert!(
                term.lines().collect::<String>().starts_with(shell),
                "height {height} cut {cut}"
            );
            out.clear_resized_dock(|| Some(term.cursor())).unwrap();
            let status = out.take_publication().unwrap();
            if matches!(status, PublicationStatus::Cancelled) {
                for range in crate::display::spans(result, 24) {
                    let row = [Span::new(&result[range], Style::default())];
                    assert_eq!(out.commit_row(&row, 0).unwrap(), Some(WriteStatus::Drained));
                    assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
                }
            }
            repaint(&mut out, 4);
            term.feed(&out.into_inner().buf);
            let lines: Vec<_> = term.lines().collect();
            assert_eq!(
                lines.concat(),
                format!("{shell}{result}dockdockdockdock"),
                "height {height} cut {cut}: {lines:?}"
            );
        }
    }
}

#[test]
fn blocked_stream_frame_replaces_the_old_dock_without_overwriting_shell_rows() {
    for (w, h) in [(24, 24), (80, 5), (24, 5)] {
        for probe in [false, true] {
            for returning in [false, true] {
                for cut in 1.. {
                    if !interrupt_stream(w, h, probe, returning, cut) {
                        break;
                    }
                }
            }
        }
    }
}

// Returns false once the entire frame fits before the cut.
fn interrupt_stream(w: u16, h: u16, probe: bool, returning: bool, cut: usize) -> bool {
    let mut term = Terminal::new(80, 24);
    term.feed(b"012345678901234567890123456789\r\nother-shell-row\r\n");
    let mut out = ShadowDiff::new(Writer {
        buf: Vec::new(),
        allowance: usize::MAX,
    })
    .with_reflow(24);
    out.set_geometry((80, 24));
    out.set_inline_origin(Some((0, 2)));
    out.enter_inline(4).unwrap();
    repaint(&mut out, 4);
    term.feed(&std::mem::take(&mut out.out.buf));

    if returning {
        out.enter_alt(|| None).unwrap();
        out.paint(crate::Frame::new(80, 24)).unwrap();
        out.leave_alt(Some(4)).unwrap();
        term.feed(&std::mem::take(&mut out.out.buf));
    }
    let mut frame = crate::Frame::new(80, 24);
    // Exercise one and two reflow boundaries. Keep the whole old dock visible:
    // fragments already pushed into native scrollback can't be erased.
    let len = if h == 5 { 30 } else { 52 };
    frame.put_str(0, 20, &"X".repeat(len), Default::default());
    frame.put_str(len as u16, 20, "streamé", crate::style::DIM);
    out.out.allowance = cut;
    if out.paint(frame).unwrap() == WriteStatus::Drained {
        return false;
    }
    feed_prefix(&mut term, &mut out.out.buf);
    term.resize(w, h);
    out.set_geometry((w, h));
    out.out.allowance = 1;
    assert_eq!(out.drain().unwrap(), WriteStatus::Accepted);
    out.out.allowance = usize::MAX;
    assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
    term.feed(&std::mem::take(&mut out.out.buf));
    let shell_end = if w == 80 { 1 } else { 2 };
    assert_eq!(term.lines().nth(shell_end).unwrap(), "other-shell-row");
    out.clear_resized_dock(|| probe.then(|| term.cursor()))
        .unwrap();
    let mut fresh = crate::Frame::new(w, h);
    fresh.put_str(0, h - 4, "new stream", Default::default());
    fresh.put_str(0, h - 2, "draft", Default::default());
    fresh.set_cursor(Some((5, h - 2)));
    assert_eq!(out.paint(fresh).unwrap(), WriteStatus::Drained);
    term.feed(&out.into_inner().buf);
    assert_eq!(
        term.lines().nth(shell_end).unwrap(),
        "other-shell-row",
        "{w}x{h} probe={probe} returning={returning} cut {cut}: {:?}",
        term.lines().collect::<Vec<_>>()
    );
    let (x, y) = term.cursor();
    assert_eq!(x, 5);
    assert_eq!(super::line(&term.view.rows[y as usize]), "draft");
    assert_eq!(super::line(&term.view.rows[y as usize - 2]), "new stream");
    // A parked dock can still be entirely blank. Without a cursor report,
    // growth or shrink may leave slack when we reserve its replacement.
    if probe || (!returning && w == 80) {
        assert_eq!(
            term.lines().nth(shell_end + 1).unwrap(),
            "new stream",
            "{w}x{h} probe {probe} cut {cut}"
        );
    }
    let lines: Vec<_> = term.lines().filter(|s| !s.is_empty()).collect();
    assert_eq!(
        &lines[shell_end + 1..],
        ["new stream", "draft"],
        "{w}x{h} probe {probe} cut {cut}"
    );
    true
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
    let to_top = b"\x1b[2A\r";
    let erase = b"\x1b[24M";
    for n in 1..BEGIN.len() + to_top.len() + erase.len() {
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
        feed_prefix(&mut term, &mut out.out.buf);

        term.resize(24, 24);
        out.set_geometry((24, 24));
        out.out.allowance = usize::MAX;
        out.drain().unwrap();
        assert!(
            !out.out.buf.windows(erase.len()).any(|w| w == erase),
            "cut at {n}"
        );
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
