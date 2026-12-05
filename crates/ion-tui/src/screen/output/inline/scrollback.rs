use super::*;
use crate::Frame;

const W: u16 = 24;
const H: u16 = 16;

struct Viewport {
    rows: Vec<Vec<u8>>,
    x: usize,
    y: usize,
}

struct Terminal {
    view: Viewport,
    primary: Option<Viewport>,
    history: Vec<Vec<u8>>,
}

impl Viewport {
    fn blank() -> Self {
        Self {
            rows: vec![vec![b' '; W as usize]; H as usize],
            x: 0,
            y: 0,
        }
    }
}

impl Terminal {
    fn feed(&mut self, mut s: &[u8]) {
        while let Some((&b, rest)) = s.split_first() {
            s = rest;
            match b {
                b'\r' => self.view.x = 0,
                b'\n' if self.view.y + 1 == H as usize => {
                    let row = self.view.rows.remove(0);
                    self.view.rows.push(vec![b' '; W as usize]);
                    if self.primary.is_none() {
                        self.history.push(row);
                    }
                }
                b'\n' => self.view.y += 1,
                0x1b => {
                    assert_eq!(s[0], b'[');
                    let end = s
                        .iter()
                        .position(|b| (0x40..=0x7e).contains(b) && *b != b'[')
                        .unwrap();
                    self.csi(s[end], std::str::from_utf8(&s[1..end]).unwrap());
                    s = &s[end + 1..];
                }
                b' '..=b'~' => {
                    self.view.rows[self.view.y][self.view.x] = b;
                    self.view.x = (self.view.x + 1).min(W as usize - 1);
                }
                _ => panic!("unexpected output byte {b}"),
            }
        }
    }

    fn csi(&mut self, cmd: u8, args: &str) {
        match cmd {
            b'H' => {
                let (y, x) = args.split_once(';').unwrap();
                self.view.x = x.parse::<usize>().unwrap() - 1;
                self.view.y = y.parse::<usize>().unwrap() - 1;
            }
            b'J' if args == "2" => {
                for row in &mut self.view.rows {
                    row.fill(b' ');
                }
            }
            b'J' => {
                self.view.rows[self.view.y][self.view.x..].fill(b' ');
                for row in &mut self.view.rows[self.view.y + 1..] {
                    row.fill(b' ');
                }
            }
            b'T' => {
                for _ in 0..args.parse::<usize>().unwrap_or(1) {
                    self.view.rows.pop();
                    self.view.rows.insert(0, vec![b' '; W as usize]);
                }
            }
            b'h' if args == "?1049" => {
                self.primary = Some(std::mem::replace(&mut self.view, Viewport::blank()));
            }
            b'l' if args == "?1049" => self.view = self.primary.take().unwrap(),
            b'h' | b'l' | b'm' | b'u' => {}
            _ => panic!("unexpected CSI {args}{}", char::from(cmd)),
        }
    }

    fn lines(&self) -> impl Iterator<Item = &str> {
        self.history
            .iter()
            .chain(&self.view.rows)
            .map(|row| std::str::from_utf8(row).unwrap().trim_end())
    }
}

fn repaint(out: &mut ShadowDiff<Vec<u8>>, rows: u16) {
    let mut frame = Frame::new(W, H);
    for y in H - rows..H {
        frame.put_str(0, y, "dock", Style::default());
    }
    frame.set_cursor(Some((2, H - 2)));
    assert_eq!(out.paint(frame).unwrap(), WriteStatus::Drained);
}

fn publish(out: &mut ShadowDiff<Vec<u8>>, expected: &mut Vec<String>, rows: &[String]) {
    for row in rows {
        assert_eq!(
            out.commit_row(&[Span::new(row, Style::default())]).unwrap(),
            Some(WriteStatus::Drained)
        );
        assert!(matches!(
            out.take_row(),
            Some(super::super::RowStatus::Published)
        ));
        expected.push(row.clone());
    }
}

#[test]
fn dock_growth_and_shrink_keep_multiline_history_contiguous() {
    let mut term = Terminal {
        view: Viewport::blank(),
        primary: None,
        history: Vec::new(),
    };
    let mut expected = (0..H).map(|i| format!("shell-{i:02}")).collect::<Vec<_>>();
    term.feed(expected.join("\r\n").as_bytes());

    let mut out = ShadowDiff::new(Vec::new());
    out.set_geometry((W, H));
    out.enter_inline(4).unwrap();
    for batch in 0..3 {
        out.begin_tick();
        let rows = (0..6)
            .map(|i| format!("old-{batch}-{i}"))
            .collect::<Vec<_>>();
        publish(&mut out, &mut expected, &rows);
        repaint(&mut out, 4);
    }
    term.feed(&std::mem::take(&mut out.out));
    assert!(term.history.len() > H as usize);
    assert!(term.lines().take(expected.len()).eq(&expected));

    out.enter_inline(10).unwrap();
    repaint(&mut out, 10);
    out.enter_inline(4).unwrap();
    out.begin_tick();
    publish(
        &mut out,
        &mut expected,
        &["row-a".into(), "row-b".into(), "row-c".into()],
    );
    repaint(&mut out, 4);
    term.feed(&std::mem::take(&mut out.out));
    assert_eq!(term.view.y, 11);
    assert!(
        term.lines()
            .skip(expected.len())
            .eq(["dock", "dock", "dock", "dock", "", "", ""])
    );

    out.enter_alt().unwrap();
    out.paint(Frame::new(W, H)).unwrap();
    out.leave_alt(4).unwrap();
    repaint(&mut out, 4);
    out.enter_inline(7).unwrap();
    repaint(&mut out, 7);
    out.enter_inline(4).unwrap();
    repaint(&mut out, 4);
    out.begin_tick();
    publish(
        &mut out,
        &mut expected,
        &[
            "row-d".into(),
            "row-e".into(),
            "row-f".into(),
            "row-g".into(),
        ],
    );
    repaint(&mut out, 4);
    out.clear_inline().unwrap();
    term.feed(&out.into_inner());

    assert_eq!(term.view.x, 0);
    assert_eq!(term.history.len() + term.view.y, expected.len());
    assert_eq!(
        term.lines().take(expected.len()).collect::<Vec<_>>(),
        expected
    );
    assert!(term.lines().skip(expected.len()).all(str::is_empty));
}
