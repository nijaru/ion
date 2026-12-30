use super::*;
use crate::Frame;

mod park;
mod prose;
mod tests;

#[derive(Clone)]
struct Line {
    // A printed space survives reflow; an erased cell does not.
    cells: Vec<char>,
    soft: bool, // the next physical line belongs to this logical line
}

impl Line {
    fn blank(w: usize) -> Self {
        Self {
            cells: vec![' '; w],
            soft: false,
        }
    }

    fn used(&self) -> usize {
        self.cells
            .iter()
            .rposition(|&c| c != ' ')
            .map_or(0, |i| i + 1)
    }
}

struct Viewport {
    rows: Vec<Line>,
    x: usize,
    y: usize,
    pending_wrap: bool,
}

struct Terminal {
    w: usize,
    h: usize,
    view: Viewport,
    primary: Option<Viewport>,
    history: Vec<Line>,
    autowrap: bool,
}

impl Viewport {
    fn blank(w: usize, h: usize) -> Self {
        Self {
            rows: vec![Line::blank(w); h],
            x: 0,
            y: 0,
            pending_wrap: false,
        }
    }

    fn resize(&mut self, history: &mut Vec<Line>, w: usize, h: usize, trim: bool) {
        // Reflow whole logical lines, including a line straddling the top of
        // the viewport. Do not pull completed history back on a height grow.
        let old_top = history.len();
        let cursor = old_top + self.y;
        let mut floor = 0;
        let mut rows = Vec::new();
        let mut text = Vec::new();
        let mut caret = None;
        for (y, row) in history.drain(..).chain(self.rows.drain(..)).enumerate() {
            if y == old_top {
                floor = rows.len();
            }
            if y == cursor {
                caret = Some(text.len() + self.x + usize::from(self.pending_wrap));
            }
            let len = if row.soft {
                row.cells.len()
            } else {
                row.used()
            };
            text.extend_from_slice(&row.cells[..len]);
            if row.soft {
                continue;
            }
            if let Some(at) = caret.take() {
                self.pending_wrap &= at.is_multiple_of(w);
                let cell = at - usize::from(self.pending_wrap);
                self.y = rows.len() + cell / w;
                self.x = cell % w;
                text.resize(text.len().max(cell + 1), ' ');
            }
            if text.is_empty() {
                text.push(' ');
            }
            for (i, chunk) in text.chunks(w).enumerate() {
                let mut row = Line::blank(w);
                row.cells[..chunk.len()].copy_from_slice(chunk);
                row.soft = (i + 1) * w < text.len();
                rows.push(row);
            }
            text.clear();
        }
        assert!(text.is_empty());
        while trim
            && rows.len() > floor + h
            && rows.len() > self.y + 1
            && rows.last().unwrap().used() == 0
        {
            rows.pop();
        }
        let n = rows.len().saturating_sub(h).max(floor);
        history.extend(rows.drain(..n));
        rows.resize(h, Line::blank(w));
        self.y = self.y.saturating_sub(n);
        self.rows = rows;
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
            autowrap: true,
        }
    }

    fn resize(&mut self, w: u16, h: u16) {
        (self.w, self.h) = (w.into(), h.into());
        if let Some(primary) = &mut self.primary {
            primary.resize(&mut self.history, self.w, self.h, true);
            self.view.resize(&mut Vec::new(), self.w, self.h, true);
        } else {
            self.view.resize(&mut self.history, self.w, self.h, true);
        }
    }

    fn drain(&mut self, out: &mut ShadowDiff<Vec<u8>>) {
        self.feed(&std::mem::take(&mut out.out));
    }

    fn cursor(&self) -> (u16, u16) {
        (self.view.x as u16, self.view.y as u16)
    }

    fn index(&mut self, soft: bool) {
        self.view.pending_wrap = false;
        self.view.rows[self.view.y].soft = soft;
        if self.view.y + 1 == self.h {
            let row = self.view.rows.remove(0);
            self.view.rows.push(Line::blank(self.w));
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
                '\r' => {
                    self.view.pending_wrap = false;
                    self.view.x = 0;
                }
                '\n' => self.index(false),
                '\x1b' => match s.next() {
                    Some('D') => self.index(false),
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
                    // DECAWM delays the transition until the *next graphic*.
                    // SGR in between neither commits nor cancels the wrap.
                    if self.view.pending_wrap {
                        self.index(true);
                        self.view.x = 0;
                    }
                    self.view.rows[self.view.y].cells[self.view.x] =
                        if c == ' ' { '\0' } else { c };
                    if self.view.x + 1 == self.w {
                        self.view.pending_wrap = self.autowrap;
                    } else {
                        self.view.x += 1;
                    }
                }
                _ => panic!("unexpected output {c:?}"),
            }
        }
    }

    fn csi(&mut self, cmd: u8, args: &str) {
        if matches!(cmd, b'H' | b'M' | b'L' | b'K' | b'A' | b'B' | b'G' | b'J') {
            self.view.pending_wrap = false;
        }
        match cmd {
            b'H' => {
                let (y, x) = args.split_once(';').unwrap();
                self.view.x = (x.parse::<usize>().unwrap() - 1).min(self.w - 1);
                self.view.y = (y.parse::<usize>().unwrap() - 1).min(self.h - 1);
            }
            b'M' => {
                for _ in 0..args.parse::<usize>().unwrap_or(1) {
                    self.view.rows.remove(self.view.y);
                    self.view.rows.push(Line::blank(self.w));
                }
            }
            b'L' => {
                for _ in 0..args.parse::<usize>().unwrap_or(1) {
                    self.view.rows.pop();
                    self.view.rows.insert(self.view.y, Line::blank(self.w));
                }
            }
            b'A' => self.view.y = self.view.y.saturating_sub(args.parse().unwrap_or(1)),
            b'B' => {
                self.view.y = (self.view.y + args.parse::<usize>().unwrap_or(1)).min(self.h - 1)
            }
            b'G' => self.view.x = (args.parse::<usize>().unwrap() - 1).min(self.w - 1),
            b'J' if args == "2" && self.primary.is_some() => {
                self.view.rows.fill(Line::blank(self.w))
            }
            b'K' | b'J' if args.is_empty() => {
                // tmux treats ED from home as a screen clear, saving the
                // occupied prefix of the primary viewport to native history.
                if cmd == b'J'
                    && self.primary.is_none()
                    && self.view.y == 0
                    && self.view.x == 0
                    && let Some(last) = self.view.rows.iter().rposition(|r| r.used() != 0)
                {
                    self.history.extend_from_slice(&self.view.rows[..=last]);
                }
                let row = &mut self.view.rows[self.view.y];
                row.cells[self.view.x..].fill(' ');
                row.soft = false;
                if cmd == b'J' {
                    self.view.rows[self.view.y + 1..].fill(Line::blank(self.w));
                }
            }
            b'h' | b'l' if args == "?7" => {
                self.autowrap = cmd == b'h';
                self.view.pending_wrap &= self.autowrap;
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
        self.history.iter().chain(&self.view.rows).map(line)
    }

    fn logical(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut text = String::new();
        for row in self.history.iter().chain(&self.view.rows) {
            text.push_str(&line(row));
            if !row.soft && !text.is_empty() {
                lines.push(std::mem::take(&mut text));
            }
        }
        assert!(text.is_empty());
        lines
    }

    fn expect(&self, history: &[&str], screen: &[&str]) {
        assert_eq!(self.history.len(), history.len());
        assert!(screen.len() <= self.h);
        let mut expected = [history, screen].concat();
        expected.resize(history.len() + self.h, "");
        assert_eq!(self.lines().collect::<Vec<_>>(), expected);
    }
}

fn line(row: &Line) -> String {
    row.cells[..row.used()]
        .iter()
        .map(|&c| if c == '\0' { ' ' } else { c })
        .collect()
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
