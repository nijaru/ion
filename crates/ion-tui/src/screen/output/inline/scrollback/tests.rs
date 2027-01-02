use super::{Terminal, line, repaint};
use crate::Frame;
use crate::screen::output::{PublicationStatus, ShadowDiff, WriteStatus};
use crate::screen::{Span, Style};
use std::io::{self, Write};

fn start(term: &Terminal, origin: Option<(u16, u16)>) -> ShadowDiff<Vec<u8>> {
    let mut out = ShadowDiff::new(Vec::new());
    out.set_geometry((term.w as u16, term.h as u16));
    out.set_inline_origin(origin);
    out.enter_inline(4).unwrap();
    out
}

fn publish(out: &mut ShadowDiff<impl Write>, rows: &[&str]) {
    out.begin_tick();
    for row in rows {
        assert_eq!(
            out.commit_row(&[Span::new(*row, Style::default())], 0)
                .unwrap(),
            Some(WriteStatus::Drained)
        );
        assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
    }
}

#[test]
fn only_complete_visible_suffixes_can_return_to_the_dock() {
    let mut term = Terminal::new(32, 9);
    term.feed(b"shell\r\n");
    let mut out = start(&term, Some((0, 1)));
    let old = out.inline_mark();
    publish(&mut out, &["first", "second", "third", "fourth"]);
    let visible = out.inline_mark();
    publish(&mut out, &["old result", "old detail"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    assert!(!out.reclaim_inline(old));
    assert!(out.reclaim_inline(visible));
    publish(&mut out, &["new result"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    assert_eq!(
        term.lines().take(6).collect::<Vec<_>>(),
        ["shell", "first", "second", "third", "fourth", "new result"]
    );
    assert!(!term.lines().any(|s| s.contains("old")));
    out.invalidate_geometry((32, 9));
    assert!(!out.reclaim_inline(visible));
}

#[test]
fn reclaiming_a_partial_block_preserves_shell_and_frozen_rows() {
    let mut term = Terminal::new(32, 9);
    term.feed(b"shell\r\n");
    let mut out = start(&term, Some((0, 1)));
    let mark = out.inline_mark();
    publish(
        &mut out,
        &["frozen", "old 1", "old 2", "old 3", "old 4", "reply"],
    );
    repaint(&mut out, 4);
    term.drain(&mut out);
    assert_eq!(out.reclaim_visible(mark, 1), None);
    assert_eq!(out.reclaim_visible(mark, 6), Some(1));
    publish(&mut out, &["Thinking…", "reply"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    assert_eq!(
        term.lines().take(4).collect::<Vec<_>>(),
        ["shell", "frozen", "Thinking…", "reply"]
    );
    assert!(!term.lines().any(|s| s.contains("old")));
    out.invalidate_geometry((32, 9));
    assert_eq!(out.reclaim_visible(mark, 6), None);
}

#[test]
fn dock_growth_and_shrink_keep_multiline_history_contiguous() {
    let mut term = Terminal::new(24, 16);
    let mut expected = (0..16).map(|i| format!("shell-{i:02}")).collect::<Vec<_>>();
    term.feed(expected.join("\r\n").as_bytes());
    let mut out = start(&term, None);
    for batch in 0..3 {
        let rows = (0..6)
            .map(|i| format!("old-{batch}-{i}"))
            .collect::<Vec<_>>();
        publish(
            &mut out,
            &rows.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        expected.extend(rows);
        repaint(&mut out, 4);
    }
    term.drain(&mut out);
    assert!(term.history.len() > 16);
    assert!(
        term.lines()
            .take(expected.len())
            .eq(expected.iter().map(String::as_str))
    );

    out.enter_inline(10).unwrap();
    repaint(&mut out, 10);
    out.enter_inline(4).unwrap();
    let rows = ["row-a", "row-b", "row-c"];
    publish(&mut out, &rows);
    expected.extend(rows.map(String::from));
    repaint(&mut out, 4);
    term.drain(&mut out);
    assert_eq!(term.view.y, 11);
    assert!(
        term.lines()
            .skip(expected.len())
            .eq(["dock", "dock", "dock", "dock", "", "", ""])
    );

    out.enter_alt(|| None).unwrap();
    out.paint(Frame::new(24, 16)).unwrap();
    out.leave_alt(Some(4)).unwrap();
    assert!(!out.resized_inline(out.surface));
    repaint(&mut out, 4);
    out.enter_inline(7).unwrap();
    repaint(&mut out, 7);
    out.enter_inline(4).unwrap();
    repaint(&mut out, 4);
    let rows = ["row-d", "row-e", "row-f", "row-g"];
    publish(&mut out, &rows);
    expected.extend(rows.map(String::from));
    repaint(&mut out, 4);
    out.clear_inline().unwrap();
    term.drain(&mut out);

    assert_eq!(term.view.x, 0);
    assert_eq!(term.history.len() + term.view.y, expected.len());
    assert!(
        term.lines()
            .take(expected.len())
            .eq(expected.iter().map(String::as_str))
    );
    assert!(term.lines().skip(expected.len()).all(|s| s.is_empty()));
}

#[test]
fn compact_startup_preserves_prior_shell_rows_with_zero_blank_gap() {
    let mut term = Terminal::new(24, 16);
    term.feed(b"SHELL-1\r\nSHELL-2\r\nSHELL-3\r\n");
    let mut out = start(&term, Some((0, 3)));
    publish(&mut out, &["header", "item-1", "item-2"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.expect(
        &[],
        &[
            "SHELL-1", "SHELL-2", "SHELL-3", "header", "item-1", "item-2", "dock", "dock", "dock",
            "dock",
        ],
    );
}

#[test]
fn compact_startup_from_occupied_line_advances_to_next_row() {
    let mut term = Terminal::new(24, 16);
    term.feed(b"SHELL-0\r\nSHELL-1\r\nSHELL-2\r\nSHELL");
    let mut out = start(&term, Some((5, 3)));
    publish(&mut out, &["header"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.expect(
        &[],
        &[
            "SHELL-0", "SHELL-1", "SHELL-2", "SHELL", "header", "dock", "dock", "dock", "dock",
        ],
    );
}

#[test]
fn startup_scrolls_only_the_rows_that_do_not_fit() {
    for (y, history) in [(2, &[][..]), (3, &["SHELL-1"][..])] {
        let mut term = Terminal::new(24, 7);
        term.feed(b"SHELL-1\r\nSHELL-2\r\nSHELL-3");
        if y == 3 {
            term.feed(b"\r\nSHELL-4");
        }
        let mut out = start(&term, Some((7, y)));
        repaint(&mut out, 4);
        term.drain(&mut out);
        let screen = if y == 2 {
            ["SHELL-1", "SHELL-2", "SHELL-3"]
        } else {
            ["SHELL-2", "SHELL-3", "SHELL-4"]
        };
        term.expect(history, &[&screen[..], &["dock"; 4]].concat());
    }
}

#[test]
fn compact_dock_growth_and_shrink_consumes_slack_before_scrolling() {
    let mut term = Terminal::new(24, 16);
    term.feed(b"SHELL-1\r\nSHELL-2\r\nSHELL-3\r\n");
    let mut out = start(&term, Some((0, 3)));
    for n in [4, 10, 4] {
        out.enter_inline(n).unwrap();
        repaint(&mut out, n);
        term.drain(&mut out);
        term.expect(
            &[],
            &[
                &["SHELL-1", "SHELL-2", "SHELL-3"][..],
                &vec!["dock"; usize::from(n)],
            ]
            .concat(),
        );
    }
}

#[test]
fn height_shrink_on_compact_and_full_dock_manufactures_no_blank_rows() {
    let rows = [
        "01", "02", "03", "04", "05", "06", "07", "08", "09", "10", "11", "12",
    ];
    for n in [4, 12] {
        let mut term = Terminal::new(24, 16);
        term.feed(format!("{}\r\n", rows[..n].join("\r\n")).as_bytes());
        let mut out = start(&term, Some((0, n as u16)));
        repaint(&mut out, 4);
        term.drain(&mut out);
        term.resize(24, 15);
        out.set_geometry((24, 15));
        repaint(&mut out, 4);
        term.drain(&mut out);
        let cut = usize::from(n == 12);
        term.expect(&rows[..cut], &[&rows[cut..n], &["dock"; 4]].concat());
        publish(&mut out, &["new"]);
        out.clear_inline().unwrap();
        term.drain(&mut out);
        let cut = cut * 2;
        term.expect(&rows[..cut], &[&rows[cut..n], &["new"]].concat());
    }
}

#[test]
fn height_grow_keeps_compact_dock_below_transcript() {
    let mut term = Terminal::new(24, 12);
    let rows = ["01", "02", "03", "04"];
    term.feed(format!("{}\r\n", rows.join("\r\n")).as_bytes());
    let mut out = start(&term, Some((0, 4)));
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.resize(24, 20);
    out.set_geometry((24, 20));
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.expect(&[], &[&rows[..], &["dock"; 4]].concat());
}

#[test]
fn growth_during_cursor_probe_discards_stale_dock_clear() {
    let mut term = Terminal::new(22, 10);
    term.feed(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\n");
    let mut out = start(&term, Some((0, 8)));
    repaint(&mut out, 4);
    term.drain(&mut out);
    out.invalidate_geometry((22, 10));
    // A second SIGWINCH arrives while waiting for CPR. The reply is no
    // longer usable for the small viewport; the writer sees the new size.
    out.probe_geometry(|_| Some((96, 32)));
    out.clear_resized_dock(|| {
        term.resize(96, 32);
        // tmux fills the newly available space from scrollback.
        term.view.y += term.history.len();
        term.view.rows.splice(..0, term.history.drain(..));
        term.view.rows.truncate(term.h);
        None
    })
    .unwrap();
    assert!(
        out.out.is_empty(),
        "stale clear targeted the larger viewport"
    );
    out.set_geometry((96, 32));
    out.clear_resized_dock(|| Some(term.cursor())).unwrap();
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.expect(
        &[],
        &[
            "one", "two", "three", "four", "five", "six", "seven", "eight", "dock", "dock", "dock",
            "dock",
        ],
    );
}

#[test]
fn width_shrink_uses_reflowed_cursor_without_overwriting_transcript() {
    let mut term = Terminal::new(24, 16);
    term.feed(b"abcdefghijklmnopqrstuv\r\nSHELL-2\r\n");
    let mut out = start(&term, Some((0, 2)));
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.resize(12, 16);
    out.set_geometry((12, 16));
    out.clear_resized_dock(|| Some(term.cursor())).unwrap();
    assert!(out.out.starts_with(b"\x1b[?2026h\x1b[2A\r\x1b[J"));
    publish(&mut out, &["new"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    term.expect(
        &[],
        &[
            "abcdefghijkl",
            "mnopqrstuv",
            "SHELL-2",
            "new",
            "dock",
            "dock",
            "dock",
            "dock",
        ],
    );
}

#[test]
fn oversized_padding_clips_rows_on_both_surfaces() {
    let spans = [Span::new("hidden", Style::default())];
    for pad in [5, u16::MAX] {
        let mut frame = Frame::new(8, 6);
        frame.put_row(pad, 0, &spans, false);
        assert_eq!(frame, Frame::new(8, 6));
        let mut term = Terminal::new(8, 6);
        let mut out = start(&term, Some((0, 0)));
        out.commit_row(&spans, pad).unwrap();
        term.drain(&mut out);
        assert!(term.lines().all(|line| line.is_empty()));
    }
}

#[test]
fn reflow_that_keeps_trailing_blank_rows_cannot_scroll_out_the_draft() {
    let mut term = Terminal::new(80, 24);
    term.feed(b"saved\r\n");
    let mut out = start(&term, Some((0, 1))).with_reflow(22);
    for w in [80, 42, 22, 80, 22, 80] {
        // Like tmux grid_reflow, retain blank lines below the footer.
        term.w = usize::from(w);
        term.view.resize(&mut term.history, term.w, term.h, false);
        out.set_geometry((w, 24));
        out.clear_resized_dock(|| Some(term.cursor())).unwrap();
        let mut frame = Frame::new(w, 24);
        for y in [20, 22, 23] {
            frame.put_str(0, y, &"─".repeat(w.into()), Style::default());
        }
        frame.put_str(1, 21, "unsent", Style::default());
        frame.set_cursor(Some((7, 21)));
        out.paint(frame).unwrap();
        term.drain(&mut out);
        let lines = content(&term);
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert_eq!(lines[0], "saved");
        assert_eq!(lines[2], " unsent");
        assert_eq!(term.cursor().0, 7);
        assert_eq!(line(&term.view.rows[term.view.y]), " unsent");
    }
    // The terminal has scrolled the original row and some empty lines
    // into history. Reuse all remaining space starting at viewport row 0.
    let history = term.history.len();
    publish(&mut out, &["next"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    assert_eq!(term.history.len(), history);
    assert_eq!(line(&term.view.rows[0]), "next");
    assert_eq!(
        content(&term),
        ["saved", "next", "dock", "dock", "dock", "dock"]
    );
}

#[test]
fn reflow_padding_does_not_expose_frame_rows_outside_the_dock() {
    let mut term = Terminal::new(80, 24);
    let mut out = start(&term, Some((0, 0))).with_reflow(22);
    let mut frame = Frame::new(80, 24);
    frame.put_str(0, 19, "outside", Style::default());
    frame.put_str(0, 20, &"─".repeat(80), Style::default());
    frame.set_cursor(Some((1, 21)));
    out.paint(frame).unwrap();
    term.drain(&mut out);
    assert_eq!(content(&term), ["─".repeat(80)]);
}

#[test]
fn clearing_a_dock_at_home_never_publishes_the_draft() {
    let mut term = Terminal::new(80, 24);
    let mut out = start(&term, Some((0, 0)));
    for (w, h) in [(80, 24), (42, 17), (22, 18), (80, 24)] {
        term.resize(w, h);
        out.set_geometry((w, h));
        out.clear_resized_dock(|| Some(term.cursor())).unwrap();
        let mut f = Frame::new(w, h);
        f.put_str(1, h - 2, "unsent", Style::default());
        f.set_cursor(Some((7, h - 2)));
        out.paint(f).unwrap();
        term.drain(&mut out);
        assert_eq!(content(&term), [" unsent"]);
    }
    out.enter_alt(|| Some(term.cursor())).unwrap();
    term.drain(&mut out);
    out.leave_alt(Some(4)).unwrap();
    term.drain(&mut out);
    assert!(content(&term).is_empty());
}

#[test]
fn width_shrink_clears_live_reasoning_above_the_draft() {
    for probe in [false, true] {
        let mut term = Terminal::new(80, 24);
        term.feed(b"prompt-end\r\n");
        let mut out = start(&term, Some((0, 1))).with_reflow(41);
        out.enter_inline(6).unwrap();
        for text in [
            "Thinking… with a longer temporary preview that wraps at 41",
            "Thinking…",
        ] {
            let mut f = Frame::new(80, 24);
            f.put_str(1, 18, text, Style::default());
            f.put_str(0, 20, &"─".repeat(80), Style::default());
            f.put_str(1, 21, "draft", Style::default());
            f.set_cursor(Some((6, 21)));
            out.paint(f).unwrap();
            term.drain(&mut out);
        }
        term.resize(41, 15);
        out.set_geometry((41, 15));
        out.clear_resized_dock(|| probe.then(|| term.cursor()))
            .unwrap();
        publish(&mut out, &["answer"]);
        repaint(&mut out, 6);
        term.drain(&mut out);
        let lines: Vec<_> = term.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines,
            [
                "prompt-end",
                "answer",
                "dock",
                "dock",
                "dock",
                "dock",
                "dock",
                "dock"
            ]
        );
    }
}

#[test]
fn resize_before_or_after_a_queued_dock_paint_preserves_the_answer() {
    for resize_first in [true, false] {
        let mut term = Terminal::new(80, 12);
        let mut out = start(&term, Some((0, 0))).with_reflow(40);
        publish(&mut out, &["a", "b", "c", "d", "e", "f", "g", "FINAL"]);
        term.drain(&mut out);
        let mut draft = Frame::new(80, 12);
        for y in [8, 10] {
            draft.put_str(0, y, &"─".repeat(80), Style::default());
        }
        draft.put_str(1, 9, "private", Style::default());
        draft.put_str(1, 11, "status", Style::default());
        draft.set_cursor(Some((8, 9)));
        out.paint(draft).unwrap();
        // The tty may have accepted the paint without displaying it yet.
        // DECAWM is off during dock paint, so a queued rule can be clipped
        // at the new width even on a terminal that reflows existing rows.
        if resize_first {
            term.resize(40, 12);
            term.drain(&mut out);
        } else {
            term.drain(&mut out);
            term.resize(40, 12);
        }
        out.set_geometry((40, 12));
        out.clear_resized_dock(|| Some(term.cursor())).unwrap();
        repaint(&mut out, 4);
        term.drain(&mut out);
        assert_eq!(
            term.logical(),
            [
                "a", "b", "c", "d", "e", "f", "g", "FINAL", "dock", "dock", "dock", "dock"
            ],
            "resize first: {resize_first}"
        );
    }
}

#[test]
fn full_width_dock_reflows_on_shrink_without_leaving_hairlines() {
    fn draft(w: u16, h: u16, x: u16) -> Frame {
        let style = Style::default();
        let mut frame = Frame::new(w, h);
        let rule = "─".repeat(usize::from(w));
        frame.put_str(0, h - 4, &rule, style);
        frame.put_str(0, h - 3, &"draft ".repeat(10), style);
        frame.put_str(0, h - 2, &rule, style);
        frame.set_cursor(Some((x, h - 3)));
        frame
    }

    for dsr in [false, true] {
        let rows = (0..20).map(|i| format!("row {i:02}")).collect::<Vec<_>>();
        let mut term = Terminal::new(80, 24);
        let mut out = start(&term, Some((0, 0))).with_reflow(38);
        for batch in rows.chunks(8) {
            publish(
                &mut out,
                &batch.iter().map(String::as_str).collect::<Vec<_>>(),
            );
        }
        out.paint(draft(80, 24, 54)).unwrap();
        term.drain(&mut out);
        term.resize(38, 12);
        out.set_geometry((38, 12));
        out.clear_resized_dock(|| dsr.then(|| term.cursor()))
            .unwrap();
        out.paint(draft(38, 12, 18)).unwrap();
        term.drain(&mut out);

        let lines = term.lines().collect::<Vec<_>>();
        assert_eq!(&lines[..rows.len()], rows);
        let top = term.history.len() + usize::from(out.dock.as_ref().unwrap().top);
        assert!(lines[rows.len()..top].iter().all(String::is_empty));
        assert_eq!(lines.iter().filter(|row| row.contains('─')).count(), 2);
    }
}

#[test]
fn coalesced_resize_recovers_primary_dock_on_both_surfaces() {
    let rows = [
        "01", "02", "03", "04", "05", "06", "07", "08", "09", "10", "11", "12",
    ];
    for (alt, dsr) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut term = Terminal::new(24, 16);
        term.feed(format!("{}\r\n", rows.join("\r\n")).as_bytes());
        let mut out = start(&term, Some((0, 12)));
        repaint(&mut out, 4);
        if alt {
            out.enter_alt(|| None).unwrap();
        }
        term.drain(&mut out);
        term.resize(20, 12);
        term.resize(24, 16);
        out.set_geometry((24, 16));
        out.invalidate_geometry((20, 12));
        if alt {
            out.paint(Frame::new(24, 16)).unwrap();
            out.leave_alt(Some(4)).unwrap();
            term.drain(&mut out);
        }
        assert!(out.resized_inline(out.surface));
        out.clear_resized_dock(|| dsr.then(|| term.cursor()))
            .unwrap();
        publish(&mut out, &["new-1", "new-2"]);
        repaint(&mut out, 4);
        term.drain(&mut out);
        if alt && !dsr {
            let content: Vec<_> = term.lines().filter(|s| !s.is_empty()).collect();
            assert_eq!(
                content,
                [&rows[..], &["new-1", "new-2"], &["dock"; 4]].concat()
            );
        } else {
            let cut = if alt { 2 } else { 4 };
            term.expect(
                &rows[..cut],
                &[&rows[cut..], &["new-1", "new-2"], &["dock"; 4]].concat(),
            );
        }
    }
}

#[test]
fn typing_before_height_growth_is_reported_follows_the_relocated_caret() {
    let mut term = Terminal::new(42, 20);
    let shell: Vec<_> = (0..23).map(|i| format!("shell-{i:02}")).collect();
    term.feed(format!("{}\r\n", shell.join("\r\n")).as_bytes());
    let mut out = start(&term, Some(term.cursor()));
    publish(&mut out, &["latest command", "latest answer"]);
    repaint(&mut out, 4);
    term.drain(&mut out);

    // tmux has pulled history into view but TIOCGWINSZ still says 42x20.
    term.resize(96, 28);
    let pulled = term.history.split_off(term.history.len() - 8);
    term.view.rows.splice(..0, pulled);
    term.view.rows.truncate(28);
    term.view.y += 8;
    let mut frame = out.shadow().unwrap().clone();
    frame.put_str(4, 18, "!", Style::default());
    frame.set_cursor(Some((5, 18)));
    out.paint(frame).unwrap();
    term.drain(&mut out);
    let rows: Vec<_> = term.lines().filter(|s| !s.is_empty()).collect();
    assert_eq!(rows[..shell.len()], shell);
    assert_eq!(
        rows[shell.len()..],
        [
            "latest command",
            "latest answer",
            "dock",
            "dock",
            "dock!",
            "dock"
        ]
    );
}

#[test]
fn history_parks_relative_to_the_caret_before_height_growth_is_reported() {
    for (painted, rapid) in [(true, false), (false, false), (true, true)] {
        let mut term = Terminal::new(42, 20);
        let shell: Vec<_> = (0..23).map(|i| format!("shell-{i:02}")).collect();
        term.feed(format!("{}\r\n", shell.join("\r\n")).as_bytes());
        let mut out = start(&term, Some(term.cursor()));
        publish(&mut out, &["latest command"]);
        out.publish(
            super::PublicationUnit::Prose(&[Span::new("latest answer", Style::default())]),
            0,
        )
        .unwrap();
        assert_eq!(out.take_publication(), Some(PublicationStatus::Published));
        if painted {
            repaint(&mut out, 4);
        }
        term.drain(&mut out);

        // tmux can pull eight rows back into the viewport before the PTY size
        // changes. Ctrl+R arrives with the old geometry but a relocated caret.
        term.resize(96, 28);
        let pulled = term.history.split_off(term.history.len() - 8);
        term.view.rows.splice(..0, pulled);
        term.view.rows.truncate(28);
        term.view.y += 8;
        out.enter_alt(|| None).unwrap();
        term.drain(&mut out);
        if !rapid {
            out.set_geometry((96, 28));
        }
        out.paint(Frame::new(out.geometry.0, out.geometry.1))
            .unwrap();
        out.leave_alt(Some(4)).unwrap();
        term.drain(&mut out);
        if rapid {
            repaint(&mut out, 4);
            term.drain(&mut out);
            out.set_geometry((96, 28));
        }
        out.clear_resized_dock(|| Some(term.cursor())).unwrap();
        repaint(&mut out, 4);
        term.drain(&mut out);
        let rows: Vec<_> = term.lines().filter(|s| !s.is_empty()).collect();
        let mut expected = shell;
        expected.extend(
            [
                "latest command",
                "latest answer",
                "dock",
                "dock",
                "dock",
                "dock",
            ]
            .map(String::from),
        );
        assert_eq!(rows, expected, "painted={painted}, rapid={rapid}");
    }
}

#[test]
fn sharp_resize_in_history_does_not_publish_the_parked_draft() {
    for dsr in [true, false] {
        let shell: Vec<_> = (0..19).map(|i| format!("shell-{i:02}")).collect();
        let mut term = Terminal::new(80, 24);
        term.feed(format!("{}\r\n", shell.join("\r\n")).as_bytes());
        let mut out = start(&term, Some((0, 19)));
        publish(&mut out, &["committed-before"]);
        let mut frame = Frame::new(80, 24);
        frame.put_str(0, 20, &"─".repeat(80), Style::default());
        frame.put_str(0, 21, &"UNSENT".repeat(13), Style::default());
        frame.put_str(0, 22, &"─".repeat(80), Style::default());
        frame.set_cursor(Some((65, 21)));
        out.paint(frame).unwrap();
        term.drain(&mut out);
        out.enter_alt(|| None).unwrap();
        term.drain(&mut out);
        let primary = term.primary.as_ref().unwrap();
        assert_eq!((primary.x, primary.y), (0, 20));
        assert!(primary.rows[20..].iter().all(|r| line(r).is_empty()));

        term.resize(24, 8);
        out.set_geometry((24, 8));
        out.paint(Frame::new(24, 8)).unwrap();
        out.leave_alt(Some(4)).unwrap();
        term.drain(&mut out);
        out.clear_resized_dock(|| dsr.then(|| term.cursor()))
            .unwrap();
        publish(&mut out, &["committed-after"]);
        repaint(&mut out, 4);
        term.drain(&mut out);
        let lines: Vec<_> = term.lines().filter(|s| !s.is_empty()).collect();
        assert_eq!(lines[..shell.len()], shell);
        assert_eq!(
            &lines[shell.len()..],
            [
                "committed-before",
                "committed-after",
                "dock",
                "dock",
                "dock",
                "dock"
            ]
        );
    }
}

fn content(term: &Terminal) -> Vec<String> {
    term.lines().filter(|s| !s.is_empty()).collect()
}

#[test]
fn width_grow_leaves_committed_rows_untouched_and_continues_publication() {
    let mut term = Terminal::new(24, 12);
    term.feed(b"short\r\nwrapped-half-one\r\nwrapped-half-two\r\n");
    let mut out = start(&term, Some((0, 3)));
    repaint(&mut out, 4);
    term.drain(&mut out);
    let committed = ["short", "wrapped-half-one", "wrapped-half-two"];
    assert_eq!(content(&term), [&committed[..], &["dock"; 4]].concat());

    // Idle resize: no publication, committed rows survive verbatim.
    term.resize(40, 12);
    out.set_geometry((40, 12));
    out.clear_resized_dock(|| Some(term.cursor())).unwrap();
    repaint(&mut out, 4);
    term.drain(&mut out);
    let rows = content(&term);
    let head: Vec<_> = rows.iter().map(String::as_str).take(3).collect();
    assert_eq!(head, committed);

    // Streaming continuation at the new width lands exactly once.
    publish(&mut out, &["after-grow"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    let rows = content(&term);
    let head: Vec<_> = rows.iter().map(String::as_str).take(3).collect();
    assert_eq!(head, committed);
    for want in [&committed[..], &["after-grow"][..]].concat() {
        assert_eq!(rows.iter().filter(|row| *row == want).count(), 1);
    }
}

#[test]
fn width_change_while_history_open_keeps_primary_rows_and_dock() {
    let mut term = Terminal::new(40, 12);
    term.feed(b"SHELL-1\r\nSHELL-2\r\n");
    let mut out = start(&term, Some((0, 2)));
    publish(&mut out, &["committed"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    out.enter_alt(|| None).unwrap();
    out.paint(Frame::new(40, 12)).unwrap();
    term.drain(&mut out);
    term.resize(60, 14);
    out.set_geometry((60, 14));
    out.paint(Frame::new(60, 14)).unwrap();
    out.leave_alt(Some(4)).unwrap();
    term.drain(&mut out);
    let rows = content(&term);
    let head: Vec<_> = rows.iter().map(String::as_str).take(3).collect();
    assert_eq!(head, ["SHELL-1", "SHELL-2", "committed"]);
    publish(&mut out, &["after"]);
    repaint(&mut out, 4);
    term.drain(&mut out);
    let rows = content(&term);
    let head: Vec<_> = rows.iter().map(String::as_str).take(4).collect();
    assert_eq!(head, ["SHELL-1", "SHELL-2", "committed", "after"]);
    assert_eq!(rows.iter().filter(|row| *row == "committed").count(), 1);
}

#[derive(Default)]
struct Cut {
    buf: Vec<u8>,
    block: bool,
}

impl Write for Cut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.block && (buf.starts_with(b"\x1bD") || buf.starts_with(b"\n")) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn width_shrink_before_scroll_retries_without_leaking_a_partial_line() {
    let mut term = Terminal::new(32, 12);
    let mut out = ShadowDiff::new(Cut::default());
    out.set_geometry((32, 12));
    out.set_inline_origin(Some((0, 8)));
    out.enter_inline(4).unwrap();
    repaint(&mut out, 4);
    out.out.block = true;
    let prior = "abcdefghijklmnopqrstuv";
    out.commit_row(&[Span::new(prior, Style::default())], 0)
        .unwrap();
    term.feed(&std::mem::take(&mut out.out.buf));
    // Leave room for the reflowed caret to move below its old row.
    term.resize(16, 13);
    out.set_geometry((16, 13));
    out.out.block = false;
    out.drain().unwrap();
    term.feed(&std::mem::take(&mut out.out.buf));
    out.clear_resized_dock(|| Some(term.cursor())).unwrap();
    assert_eq!(out.take_publication(), Some(PublicationStatus::Cancelled));
    publish(&mut out, &["abcdefghijklmno", "pqrstuv", "Thinking..."]);
    repaint(&mut out, 4);
    term.feed(&out.into_inner().buf);
    assert_eq!(
        content(&term),
        [
            "abcdefghijklmno",
            "pqrstuv",
            "Thinking...",
            "dock",
            "dock",
            "dock",
            "dock"
        ]
    );
}

#[test]
fn harmless_height_shrink_retries_a_fixed_row_once() {
    for probe in [false, true] {
        let mut term = Terminal::new(80, 40);
        term.feed(b"prior\r\n");
        let mut out = ShadowDiff::new(Cut::default());
        out.set_geometry((80, 40));
        out.set_inline_origin(Some(term.cursor()));
        out.enter_inline(4).unwrap();
        repaint(&mut out, 4);
        out.out.block = true;
        let row = [Span::new("fixed row", Style::default())];
        assert_eq!(
            out.commit_row(&row, 0).unwrap(),
            Some(WriteStatus::Accepted)
        );
        term.feed(&std::mem::take(&mut out.out.buf));
        term.resize(80, 39);
        out.set_geometry((80, 39));
        out.out.block = false;
        out.drain().unwrap();
        term.feed(&std::mem::take(&mut out.out.buf));
        out.clear_resized_dock(|| probe.then(|| term.cursor()))
            .unwrap();
        assert_eq!(out.take_publication(), Some(PublicationStatus::Cancelled));
        publish(&mut out, &["fixed row", "next"]);
        repaint(&mut out, 4);
        term.feed(&out.into_inner().buf);
        term.expect(
            &[],
            &["prior", "fixed row", "next", "dock", "dock", "dock", "dock"],
        );
    }
}

#[test]
fn height_shrink_before_lf_can_publish_a_prefix_without_an_advance() {
    for w in [16, 8] {
        let mut term = Terminal::new(32, 12);
        let mut out = ShadowDiff::new(Cut::default());
        out.set_geometry((32, 12));
        out.set_inline_origin(Some((0, 8)));
        out.enter_inline(4).unwrap();
        repaint(&mut out, 4);
        out.out.block = true;
        let text = "abcdefghijklmnopqrstuv";
        assert_eq!(
            out.commit_row(&[Span::new(text, Style::default())], 0)
                .unwrap(),
            Some(WriteStatus::Accepted)
        );
        term.feed(&std::mem::take(&mut out.out.buf));
        term.resize(w, 4);
        assert!(
            term.history
                .iter()
                .any(|row| line(row).starts_with("abcdefgh"))
        );
        out.set_geometry((w, 4));
        out.out.block = false;
        out.drain().unwrap();
        assert_eq!(out.take_publication(), Some(PublicationStatus::Uncertain));
    }
}

#[test]
fn contained_slack_row_retries_when_height_shrinks_before_ind() {
    let rows = [
        "01", "02", "03", "04", "05", "06", "07", "08", "09", "10", "11",
    ];
    for dsr in [false, true] {
        let mut term = Terminal::new(24, 16);
        term.feed(format!("{}\r\n", rows.join("\r\n")).as_bytes());
        let mut out = ShadowDiff::new(Cut::default());
        out.set_geometry((24, 16));
        out.set_inline_origin(Some((0, 11)));
        out.enter_inline(4).unwrap();
        repaint(&mut out, 4);
        out.out.block = true;
        assert_eq!(
            out.commit_row(&[Span::new("tentative", Style::default())], 0)
                .unwrap(),
            Some(WriteStatus::Accepted)
        );
        term.feed(&std::mem::take(&mut out.out.buf));
        assert_eq!(line(&term.view.rows[11]), "tentative");
        term.resize(24, 8);
        out.set_geometry((24, 8));
        out.out.block = false;
        assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
        assert_eq!(out.take_publication(), Some(PublicationStatus::Cancelled));
        term.feed(&std::mem::take(&mut out.out.buf));
        out.clear_resized_dock(|| dsr.then(|| term.cursor()))
            .unwrap();
        publish(&mut out, &["tentative", "next"]);
        repaint(&mut out, 4);
        term.feed(&out.into_inner().buf);
        term.expect(
            &rows[..9],
            &[&rows[9..], &["tentative", "next"], &["dock"; 4]].concat(),
        );
    }
}

#[test]
fn streaming_changes_move_the_composer_without_repainting_it() {
    let mut term = Terminal::new(32, 8);
    term.feed(b"shell1\r\nshell2\r\nshell3\r\n");
    let mut out = start(&term, Some((0, 3)));
    let mut previous = 0;
    for n in [4, 5, 7, 4, 6, 5, 7] {
        out.enter_inline(n).unwrap();
        let mut frame = Frame::new(32, 8);
        for i in 0..n - 3 {
            frame.put_str(0, 8 - n + i, &format!("reply {i}"), Style::default());
        }
        frame.put_str(0, 5, "--- Working ---", Style::default());
        frame.put_str(0, 6, "draft", Style::default());
        frame.put_str(0, 7, "footer", Style::default());
        frame.set_cursor(Some((5, 6)));
        out.paint(frame).unwrap();
        if previous != 0 {
            let bytes = std::str::from_utf8(&out.out).unwrap();
            assert!(!bytes.contains("\x1b[J"), "{bytes:?}");
            assert_eq!(
                bytes.matches("reply").count(),
                usize::from(n.saturating_sub(previous))
            );
            for unchanged in ["Working", "draft", "footer"] {
                assert!(!bytes.contains(unchanged), "{bytes:?}");
            }
        }
        previous = n;
        term.drain(&mut out);
        let visible = content(&term);
        assert_eq!(visible.len(), usize::from(n) + 3);
        for i in 0..n - 3 {
            assert_eq!(visible[3 + usize::from(i)], format!("reply {i}"));
        }
        assert_eq!(
            &visible[usize::from(n)..],
            &["--- Working ---", "draft", "footer"]
        );
        assert_eq!(line(&term.view.rows[term.view.y]), "draft");
    }
    term.expect(
        &["shell1", "shell2"],
        &[
            "shell3",
            "reply 0",
            "reply 1",
            "reply 2",
            "reply 3",
            "--- Working ---",
            "draft",
            "footer",
        ],
    );
    assert_eq!(term.cursor(), (5, 6));
}

#[test]
fn committing_preview_and_extra_history_preserves_the_draft_and_rules() {
    for h in [6, 12] {
        let mut term = Terminal::new(32, h);
        term.feed(b"shell\r\n");
        let mut out = start(&term, Some((0, 1)));
        let frame = |preview| {
            let mut f = Frame::new(32, h);
            if preview {
                f.put_str(0, h - 4, "partial reply", Style::default());
            }
            f.put_str(0, h - 3, "--- Working ---", Style::default());
            f.put_str(0, h - 2, "draft", Style::default());
            f.put_str(0, h - 1, "footer", Style::default());
            f.set_cursor(Some((5, h - 2)));
            f
        };
        out.paint(frame(true)).unwrap();
        term.drain(&mut out);
        out.enter_inline(3).unwrap();
        publish(&mut out, &["final", "second", "third"]);
        out.paint(frame(false)).unwrap();
        let bytes = std::str::from_utf8(&out.out).unwrap();
        assert!(
            !bytes.contains("\x1b[J") && !bytes.contains("Working") && !bytes.contains("draft"),
            "{bytes:?}"
        );
        term.drain(&mut out);
        assert_eq!(
            content(&term),
            [
                "shell",
                "final",
                "second",
                "third",
                "--- Working ---",
                "draft",
                "footer"
            ]
        );
        assert_eq!(line(&term.view.rows[term.view.y]), "draft");
    }
}
