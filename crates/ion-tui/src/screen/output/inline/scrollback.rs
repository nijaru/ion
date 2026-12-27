use super::*;
use crate::Frame;

mod park;
mod tests;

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
        'input: while let Some(c) = s.next() {
            match c {
                '\x18' => continue,
                '\r' => self.view.x = 0,
                '\n' => self.index(),
                '\x1b' => match s.next() {
                    Some('D') => self.index(),
                    Some('\x18') => continue,
                    Some('[') => {
                        let mut args = String::new();
                        let cmd = loop {
                            let c = s.next().unwrap();
                            if c == '\x18' {
                                continue 'input;
                            }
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
                    // Like Rex, reflow printed spaces but not erased cells.
                    self.view.rows[self.view.y][self.view.x] = if c == ' ' { '\0' } else { c };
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
            b'M' => {
                for _ in 0..args.parse::<usize>().unwrap_or(1) {
                    self.view.rows.remove(self.view.y);
                    self.view.rows.push(vec![' '; self.w]);
                }
            }
            b'L' => {
                for _ in 0..args.parse::<usize>().unwrap_or(1) {
                    self.view.rows.pop();
                    self.view.rows.insert(self.view.y, vec![' '; self.w]);
                }
            }
            b'K' if args.is_empty() => self.view.rows[self.view.y][self.view.x..].fill(' '),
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
    row.iter()
        .map(|&c| if c == '\0' { ' ' } else { c })
        .collect::<String>()
        .trim_end()
        .to_owned()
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
