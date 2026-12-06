use super::*;
use crate::Frame;

struct Viewport {
    rows: Vec<Vec<char>>,
    x: usize,
    y: usize,
}

struct Terminal {
    w: usize,
    h: usize,
    view: Viewport,
    primary: Option<Viewport>,
    history: Vec<Vec<char>>,
}

impl Viewport {
    fn blank(w: usize, h: usize) -> Self {
        Self {
            rows: vec![vec![' '; w]; h],
            x: 0,
            y: 0,
        }
    }

    fn resize(&mut self, w: usize, h: usize) -> Vec<Vec<char>> {
        let mut rows = Vec::new();
        let cursor = self.y;
        for (y, row) in self.rows.drain(..).enumerate() {
            let mut len = row.iter().rposition(|&c| c != ' ').map_or(1, |i| i + 1);
            if y == cursor {
                len = len.max(self.x + 1);
                self.y = rows.len() + self.x / w;
                self.x %= w;
            }
            for chunk in row[..len].chunks(w) {
                let mut row = chunk.to_vec();
                row.resize(w, ' ');
                rows.push(row);
            }
        }
        while rows.len() > h && rows.len() > self.y + 1 && line(&rows[rows.len() - 1]).is_empty() {
            rows.pop();
        }
        let n = rows.len().saturating_sub(h);
        let history = rows.drain(..n).collect();
        rows.resize(h, vec![' '; w]);
        self.y = self.y.saturating_sub(n);
        self.rows = rows;
        history
    }
}

impl Terminal {
    fn new(w: u16, h: u16) -> Self {
        let (w, h) = (usize::from(w), usize::from(h));
        Self {
            w,
            h,
            view: Viewport::blank(w, h),
            primary: None,
            history: Vec::new(),
        }
    }

    fn resize(&mut self, w: u16, h: u16) {
        (self.w, self.h) = (w.into(), h.into());
        let history = self.view.resize(self.w, self.h);
        if let Some(primary) = &mut self.primary {
            self.history.extend(primary.resize(self.w, self.h));
        } else {
            self.history.extend(history);
        }
    }

    fn drain(&mut self, out: &mut ShadowDiff<Vec<u8>>) {
        self.feed(&std::mem::take(&mut out.out));
    }

    fn cursor(&self) -> (u16, u16) {
        (self.view.x as u16, self.view.y as u16)
    }

    fn index(&mut self) {
        if self.view.y + 1 == self.h {
            let row = self.view.rows.remove(0);
            self.view.rows.push(vec![' '; self.w]);
            if self.primary.is_none() {
                self.history.push(row);
            }
        } else {
            self.view.y += 1;
        }
    }

    fn feed(&mut self, s: &[u8]) {
        let mut s = std::str::from_utf8(s).unwrap().chars();
        while let Some(c) = s.next() {
            match c {
                '\r' => self.view.x = 0,
                '\n' => self.index(),
                '\x1b' => match s.next() {
                    Some('D') => self.index(),
                    Some('[') => {
                        let mut args = String::new();
                        let cmd = loop {
                            let c = s.next().unwrap();
                            if ('@'..='~').contains(&c) {
                                break c as u8;
                            }
                            args.push(c);
                        };
                        self.csi(cmd, &args);
                    }
                    c => panic!("unexpected escape {c:?}"),
                },
                c if !c.is_control() => {
                    self.view.rows[self.view.y][self.view.x] = c;
                    self.view.x = (self.view.x + 1).min(self.w - 1);
                }
                _ => panic!("unexpected output {c:?}"),
            }
        }
    }

    fn csi(&mut self, cmd: u8, args: &str) {
        match cmd {
            b'H' => {
                let (y, x) = args.split_once(';').unwrap();
                self.view.x = (x.parse::<usize>().unwrap() - 1).min(self.w - 1);
                self.view.y = (y.parse::<usize>().unwrap() - 1).min(self.h - 1);
            }
            b'A' => self.view.y = self.view.y.saturating_sub(args.parse().unwrap_or(1)),
            b'J' if args == "2" && self.primary.is_some() => {
                for row in &mut self.view.rows {
                    row.fill(' ');
                }
            }
            b'J' if args.is_empty() => {
                self.view.rows[self.view.y][self.view.x..].fill(' ');
                for row in &mut self.view.rows[self.view.y + 1..] {
                    row.fill(' ');
                }
            }
            b'h' if args == "?1049" => {
                let alt = Viewport::blank(self.w, self.h);
                self.primary = Some(std::mem::replace(&mut self.view, alt));
            }
            b'l' if args == "?1049" => self.view = self.primary.take().unwrap(),
            b'h' | b'l' | b'm' | b'u' => {}
            _ => panic!("unexpected CSI {args}{}", char::from(cmd)),
        }
    }

    fn lines(&self) -> impl Iterator<Item = String> + '_ {
        self.history
            .iter()
            .chain(&self.view.rows)
            .map(|row| line(row))
    }

    fn expect(&self, history: &[&str], screen: &[&str]) {
        assert_eq!(self.history.len(), history.len());
        assert!(screen.len() <= self.h);
        let mut expected = [history, screen].concat();
        expected.resize(history.len() + self.h, "");
        assert_eq!(self.lines().collect::<Vec<_>>(), expected);
    }
}

fn line(row: &[char]) -> String {
    let n = row.iter().rposition(|&c| c != ' ').map_or(0, |i| i + 1);
    row[..n].iter().collect()
}

fn start(term: &Terminal, origin: Option<(u16, u16)>) -> ShadowDiff<Vec<u8>> {
    let mut out = ShadowDiff::new(Vec::new());
    out.set_geometry((term.w as u16, term.h as u16));
    out.set_inline_origin(origin);
    out.enter_inline(4).unwrap();
    out
}

fn repaint(out: &mut ShadowDiff<impl Write>, rows: u16) {
    let (w, h) = out.geometry;
    let mut frame = Frame::new(w, h);
    for y in h - rows..h {
        frame.put_str(0, y, "dock", Style::default());
    }
    frame.set_cursor(Some((2, h - 2)));
    assert_eq!(out.paint(frame).unwrap(), WriteStatus::Drained);
}

fn publish(out: &mut ShadowDiff<impl Write>, rows: &[&str]) {
    out.begin_tick();
    for row in rows {
        assert_eq!(
            out.commit_row(&[Span::new(*row, Style::default())])
                .unwrap(),
            Some(WriteStatus::Drained)
        );
        assert!(matches!(
            out.take_row(),
            Some(super::super::RowStatus::Published)
        ));
    }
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
    assert!(!out.resized_inline());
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
        let mut out = start(&term, Some((0, 0)));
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
        out.invalidate_geometry(12);
        if alt {
            out.paint(Frame::new(24, 16)).unwrap();
            out.leave_alt(Some(4)).unwrap();
            term.drain(&mut out);
        }
        assert!(out.resized_inline());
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

#[test]
fn resize_between_synchronized_prefix_and_park_leaves_shell_rows_intact() {
    use super::super::BEGIN;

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

    let mut term = Terminal::new(80, 24);
    let shell = "shell-a".repeat(11);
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
    out.out.allowance = BEGIN.len();
    assert_eq!(out.enter_alt(|| None).unwrap(), WriteStatus::Accepted);
    term.feed(&std::mem::take(&mut out.out.buf));
    term.resize(24, 24);
    out.set_geometry((24, 24));
    out.out.allowance = usize::MAX;
    out.drain().unwrap();
    assert!(!out.out.buf.windows(3).any(|w| w == b"\x1b[J"));
    out.enter_alt(|| None).unwrap();
    term.feed(&std::mem::take(&mut out.out.buf));
    out.leave_alt(Some(4)).unwrap();
    term.feed(&std::mem::take(&mut out.out.buf));
    let expected: Vec<_> = shell
        .as_bytes()
        .chunks(24)
        .map(|s| std::str::from_utf8(s).unwrap())
        .chain(["other-shell-row"])
        .collect();
    assert!(term.lines().take(expected.len()).eq(expected));
}

#[derive(Default)]
struct Cut {
    buf: Vec<u8>,
    block: bool,
}

impl Write for Cut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.block && buf.starts_with(b"\x1bD") {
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
fn slack_row_retries_when_shrink_interrupts_publication() {
    use super::super::RowStatus;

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
            out.commit_row(&[Span::new("tentative", Style::default())])
                .unwrap(),
            Some(WriteStatus::Accepted)
        );
        term.feed(&std::mem::take(&mut out.out.buf));
        assert_eq!(line(&term.view.rows[11]), "tentative");
        term.resize(24, 8);
        out.set_geometry((24, 8));
        out.out.block = false;
        assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
        assert!(matches!(out.take_row(), Some(RowStatus::Cancelled)));
        term.feed(&std::mem::take(&mut out.out.buf));
        out.clear_resized_dock(|| dsr.then(|| term.cursor()))
            .unwrap();
        publish(&mut out, &["tentative"]);
        repaint(&mut out, 4);
        term.feed(&out.into_inner().buf);
        term.expect(
            &rows[..8],
            &[&rows[8..], &["tentative"], &["dock"; 4]].concat(),
        );
    }
}
