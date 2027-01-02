use super::{
    Frame, PublicationUnit, ShadowDiff, Span, Style, Terminal, WriteStatus, park::feed_prefix,
};
use crate::screen::PublicationStatus;
use std::io::{self, ErrorKind, Write};

const WIDTHS: [u16; 5] = [22, 32, 42, 80, 100];
const N: u16 = 3;
const SHELL: &[&str] = &["shell-one", "shell-two"];
const DOCK: &[&str] = &["composer", "unsent draft", "footer"];

fn frame(w: u16, h: u16) -> Frame {
    let mut frame = Frame::new(w, h);
    for (y, line) in (h - N..h).zip(DOCK) {
        frame.put_str(0, y, line, Style::default());
    }
    frame.set_cursor(Some((5, h - 2)));
    frame
}

fn start(w: u16, h: u16) -> (Terminal, ShadowDiff<Vec<u8>>) {
    let mut term = Terminal::new(w, h);
    term.feed(b"shell-one\r\nshell-two\r\n");
    let mut out = ShadowDiff::new(Vec::new());
    out.set_geometry((w, h));
    out.set_inline_origin(Some(term.cursor()));
    out.enter_inline(N).unwrap();
    out.paint(frame(w, h)).unwrap();
    term.drain(&mut out);
    (term, out)
}

fn payload(w: u16, len: usize) -> Vec<Span> {
    // Change SGR while a wrap is pending, even when the delimiter follows.
    let split = len.min(usize::from(w));
    vec![
        Span::new("a".repeat(split), Style::default()),
        Span::new("b".repeat(len - split), crate::style::BOLD),
    ]
}

fn lengths(w: u16) -> [usize; 5] {
    let w = usize::from(w);
    [w - 1, w, w + 1, 2 * w, 2 * w + 1]
}

#[test]
fn pending_wrap_consumes_no_extra_row_or_scroll() {
    for width in WIDTHS {
        for len in lengths(width) {
            for height in [5, 6, 10] {
                let (mut term, mut out) = start(width, height);
                let spans = payload(width, len);
                let before = out.inline_mark();
                let rows = (len + 1).div_ceil(width.into());
                assert_eq!(
                    out.publish(PublicationUnit::Prose(&spans), 1).unwrap(),
                    Some(WriteStatus::Drained)
                );
                assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
                assert_eq!(out.inline_mark().row - before.row, rows as u64);
                out.paint(frame(width, height)).unwrap();
                let bytes = std::str::from_utf8(&out.out).unwrap();
                assert!(bytes.starts_with("\x1b[?2026h") && bytes.ends_with("\x1b[?2026l"));
                let (_, text) = bytes.split_once("\x1b[?7h").unwrap();
                let (text, paint) = text.split_once("\n\r").unwrap();
                assert!(!text.contains(['H', '\r', '\n']));
                assert!(paint.starts_with("\n\n\x1b[?25l\x1b[?7l"));
                term.drain(&mut out);
                let expected = spans.iter().map(|s| s.text.as_str()).collect::<String>();
                assert_eq!(
                    term.logical(),
                    [SHELL, &[format!(" {expected}").as_str()], DOCK].concat()
                );
                let scrolls = (SHELL.len() + rows + DOCK.len()).saturating_sub(height.into());
                assert_eq!(term.history.len(), scrolls);
                assert_eq!(
                    term.cursor(),
                    (5, (SHELL.len() + rows + 1 - scrolls) as u16)
                );
                assert!(term.autowrap && !term.view.pending_wrap);
            }
        }
    }
}

#[test]
fn native_history_reflows_through_scrollback_but_fixed_lines_never_join() {
    let (mut term, mut out) = start(100, 12);
    let text = format!("start {} end", "alpha beta  gamma ".repeat(12));
    let fixed = [
        "hard break",
        "code     indent",
        "a | table | b",
        "| prompt rail",
        "+ added",
        "- removed",
    ];
    out.publish(
        PublicationUnit::Prose(&[Span::new(&text, Style::default())]),
        0,
    )
    .unwrap();
    for line in fixed {
        out.publish(
            PublicationUnit::Fixed(&[Span::new(line, Style::default())]),
            0,
        )
        .unwrap();
    }
    for width in [100, 42, 22, 80] {
        if width != 100 {
            term.resize(width, 12);
            out.set_geometry((width, 12));
            out.clear_resized_dock(|| Some(term.cursor())).unwrap();
        }
        out.paint(frame(width, 12)).unwrap();
        term.drain(&mut out);
        assert_eq!(
            term.logical(),
            [SHELL, &[text.as_str()], &fixed, DOCK].concat(),
            "width {width}"
        );
        let physical = term
            .lines()
            .skip(SHELL.len())
            .take_while(|s| s != fixed[0])
            .collect::<Vec<_>>();
        assert_eq!(physical.len(), text.len().div_ceil(width.into()));
        assert_eq!(physical.concat(), text);
        if width == 22 {
            assert!(term.history.iter().any(|r| r.soft));
        }
        assert_eq!(super::line(&term.view.rows[term.view.y]), DOCK[1]);
    }
}

#[derive(Default)]
struct Fault {
    buf: Vec<u8>,
    cut: Option<(usize, ErrorKind)>,
}

impl Write for Fault {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut n = bytes.len();
        if let Some((left, kind)) = &mut self.cut {
            if *left == 0 {
                let error = *kind;
                self.cut = None;
                return Err(error.into());
            }
            n = n.min(*left);
            *left -= n;
        }
        self.buf.extend_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn writer(w: u16, h: u16) -> (Terminal, ShadowDiff<Fault>) {
    let mut term = Terminal::new(w, h);
    term.feed(b"shell-one\r\nshell-two\r\n");
    let mut out = ShadowDiff::new(Fault::default());
    out.set_geometry((w, h));
    out.set_inline_origin(Some(term.cursor()));
    out.enter_inline(N).unwrap();
    out.paint(frame(w, h)).unwrap();
    term.feed(&std::mem::take(&mut out.out.buf));
    (term, out)
}

#[test]
fn every_byte_fault_resumes_the_exact_transaction_including_paint() {
    for w in WIDTHS {
        let h = 6;
        for len in lengths(w) {
            let spans = payload(w, len);
            let unit = PublicationUnit::Prose(&spans);
            let (_, mut reference) = start(w, h);
            reference.publish(unit, 0).unwrap();
            reference.paint(frame(w, h)).unwrap();
            let expected = reference.into_inner();
            for kind in [ErrorKind::WouldBlock, ErrorKind::Interrupted] {
                for cut in 0..expected.len() {
                    let (_, mut out) = writer(w, h);
                    out.out.cut = Some((cut, kind));
                    if out.publish(unit, 0).unwrap() == Some(WriteStatus::Accepted) {
                        assert_eq!(out.take_publication(), None);
                        assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
                    }
                    assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
                    if out.paint(frame(w, h)).unwrap() == WriteStatus::Accepted {
                        assert!(out.shadow().is_none());
                        assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
                    }
                    assert!(out.shadow().is_some());
                    assert_eq!(out.take_publication(), None);
                    assert!(out.out.cut.is_none());
                    assert_eq!(
                        out.out.buf, expected,
                        "{kind:?} width {w} len {len} cut {cut}"
                    );
                }
            }
        }
    }
}

#[test]
fn resize_at_each_paragraph_byte_preserves_the_entire_native_line() {
    for (w, next) in [(100, 42), (42, 22), (22, 80), (80, 40), (40, 80)] {
        let spans = payload(w, usize::from(w) * 2 + 1);
        let text = spans.iter().map(|s| s.text.as_str()).collect::<String>();
        check_resize(w, next, PublicationUnit::Prose(&spans), &[&text]);
    }
}

#[test]
fn native_prompt_rejects_untrusted_breaks_and_control_sequences() {
    let (_, mut out) = start(42, 10);
    for text in ["bad\nline", "bad\r", "tab\t", "bad\x1b[2J", "界"] {
        let lines = [Span::new(text, crate::style::PROMPT)];
        assert_eq!(
            out.publish(PublicationUnit::Prompt(&lines), 1)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    assert!(out.out.is_empty());
}

#[test]
fn resize_inside_prompt_markers_and_hard_breaks_keeps_each_line_once() {
    for (w, next) in [(42, 22), (22, 42)] {
        let body = "x".repeat(usize::from(w) - 2);
        let wrapped = "z".repeat(95);
        let lines = [body.as_str(), "", &wrapped].map(|s| Span::new(s, crate::style::PROMPT));
        check_resize(
            w,
            next,
            PublicationUnit::Prompt(&lines),
            &[&format!("┃ {body}"), "┃ ", &format!("┃ {wrapped}")],
        );
    }
}

fn check_resize(w: u16, next: u16, unit: PublicationUnit<'_>, expected: &[&str]) {
    for probe in [false, true] {
        for cut in 0.. {
            let (mut term, mut out) = writer(w, 10);
            out.out.cut = Some((cut, ErrorKind::WouldBlock));
            if out.publish(unit, 0).unwrap() == Some(WriteStatus::Drained)
                && out.paint(frame(w, 10)).unwrap() == WriteStatus::Drained
            {
                break;
            }
            let delimited = out.out.buf.windows(2).any(|s| s == b"\n\r");
            feed_prefix(&mut term, &mut out.out.buf);
            term.resize(next, 10);
            out.set_geometry((next, 10));
            assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
            term.feed(&std::mem::take(&mut out.out.buf));
            out.clear_resized_dock(|| probe.then(|| term.cursor()))
                .unwrap();
            let status = out.take_publication().unwrap();
            if status == PublicationStatus::Cancelled {
                assert!(!delimited);
                out.publish(unit, 0).unwrap();
                assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
            }
            out.paint(frame(next, 10)).unwrap();
            term.feed(&out.into_inner().buf);
            assert_eq!(
                term.logical(),
                [SHELL, expected, DOCK].concat(),
                "{w}->{next} cut {cut} {status:?} probe {probe}"
            );
        }
    }
}

#[test]
fn native_suffix_survives_reflow_or_a_clamped_cursor() {
    for reflow in [false, true] {
        for probe in [false, true] {
            let (mut term, mut out) = writer(80, 10);
            let spans = [Span::new(
                format!("{}THE-SUFFIX", "X".repeat(60)),
                Style::default(),
            )];
            let unit = PublicationUnit::Prose(&spans);
            let (_, mut reference) = start(80, 10);
            reference.publish(unit, 0).unwrap();
            let payload = reference.out.iter().position(|&b| b == b'X').unwrap();
            out.out.cut = Some((payload + 60, ErrorKind::WouldBlock));
            assert_eq!(out.publish(unit, 0).unwrap(), Some(WriteStatus::Accepted));
            term.feed(&std::mem::take(&mut out.out.buf));
            if reflow {
                term.resize(40, 10);
            } else {
                term.w = 40;
                term.view.x = 39;
                for row in &mut term.view.rows {
                    row.cells.truncate(40);
                }
            }
            out.set_geometry((40, 10));
            out.drain().unwrap();
            term.feed(&std::mem::take(&mut out.out.buf));
            out.clear_resized_dock(|| probe.then(|| term.cursor()))
                .unwrap();
            assert_eq!(out.take_publication(), Some(PublicationStatus::Uncertain));
            out.paint(frame(40, 10)).unwrap();
            term.feed(&out.into_inner().buf);
            // A cropping terminal discards columns 40..60 and clamps to
            // column 39. Ion must not guess an anchor above the cursor.
            let prefix = "X".repeat(if reflow { 60 } else { 39 });
            assert_eq!(
                term.logical(),
                [SHELL, &[format!("{prefix}THE-SUFFIX").as_str()], DOCK].concat()
            );
        }
    }
}

#[test]
fn a_paragraph_spanning_ticks_earns_one_receipt_and_one_delimiter() {
    let (mut term, mut out) = start(42, 8);
    let text = "whole logical line ".repeat(2000);
    let spans = [Span::new(&text, Style::default())];
    let mut status = out
        .publish(PublicationUnit::Prose(&spans), 0)
        .unwrap()
        .unwrap();
    assert_eq!(status, WriteStatus::Accepted);
    assert!(out.can_stream_native_text());
    out.begin_tick();
    status = out.drain().unwrap();
    assert_eq!(status, WriteStatus::Accepted);
    assert!(out.can_stream_native_text());
    while status == WriteStatus::Accepted {
        assert_eq!(out.take_publication(), None);
        out.begin_tick();
        status = out.drain().unwrap();
    }
    assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
    assert_eq!(out.remaining_rows(), 0);
    out.paint(frame(42, 8)).unwrap();
    assert_eq!(out.out.windows(2).filter(|s| *s == b"\n\r").count(), 1);
    term.drain(&mut out);
    assert_eq!(term.logical(), [SHELL, &[text.as_str()], DOCK].concat());
}

#[test]
fn escaped_prefix_finishes_without_replaying_after_resize() {
    for (w, h, next, height, accepted) in [(22, 5, 80, 10, 120), (100, 12, 22, 5, 120)] {
        let (mut term, mut out) = writer(w, h);
        let spans = [Span::new(
            format!("{}FINAL-SUFFIX", "X".repeat(accepted)),
            Style::default(),
        )];
        let unit = PublicationUnit::Prose(&spans);
        let (_, mut reference) = start(w, h);
        reference.publish(unit, 0).unwrap();
        let payload = reference.out.iter().position(|&b| b == b'X').unwrap();
        out.out.cut = Some((payload + accepted, ErrorKind::WouldBlock));
        assert_eq!(out.publish(unit, 0).unwrap(), Some(WriteStatus::Accepted));
        term.feed(&std::mem::take(&mut out.out.buf));
        term.resize(next, height);
        out.set_geometry((next, height));
        out.drain().unwrap();
        assert_eq!(out.take_publication(), Some(PublicationStatus::Uncertain));
        term.feed(&std::mem::take(&mut out.out.buf));
        out.clear_resized_dock(|| Some(term.cursor())).unwrap();
        out.paint(frame(next, height)).unwrap();
        let bytes = out.into_inner().buf;
        term.feed(&bytes);
        assert_eq!(
            term.logical(),
            [SHELL, &[spans[0].text.as_str()], DOCK].concat()
        );
    }
}
