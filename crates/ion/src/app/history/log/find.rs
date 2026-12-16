use std::time::{Duration, Instant};

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key,
    display::{clip, clip_left},
};

const QUERY_LIMIT: usize = 1024;
const MAX_HITS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Hit {
    pub page: u64,
    pub at: usize,
}

#[derive(Default)]
pub(crate) struct Matches {
    pub hits: Vec<Hit>,
    pub capped: bool,
}

#[derive(Default)]
pub(super) struct Find {
    query: String,
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Scan {
        ready: Instant,
        steps: isize,
    },
    Done {
        found: Matches,
        i: usize,
    },
    Error(String),
}

impl Find {
    pub fn pending(&self, now: Instant) -> Option<&str> {
        matches!(self.state, State::Scan { ready, .. } if ready <= now).then_some(&self.query)
    }

    pub fn input(&mut self, key: Key) -> bool {
        match key {
            Key::Char(c) if !c.is_control() => return self.paste(c.encode_utf8(&mut [0; 4])),
            Key::Backspace => {
                if let Some((start, _)) = self.query.grapheme_indices(true).next_back() {
                    self.query.truncate(start);
                }
            }
            Key::Ctrl('u') => self.query.clear(),
            _ => return false,
        }
        self.edited();
        true
    }

    pub fn paste(&mut self, text: &str) -> bool {
        let n = self.query.len();
        insert(&mut self.query, text);
        if n != self.query.len() {
            self.edited();
        }
        true
    }

    fn edited(&mut self) {
        self.state = if self.query.is_empty() {
            State::Empty
        } else {
            // Don't restart disk scans for each key in a burst.
            State::Scan {
                ready: Instant::now() + Duration::from_millis(80),
                steps: 0,
            }
        };
    }

    pub fn found(&mut self, out: Result<Matches, String>, origin: (u64, usize)) -> Option<Hit> {
        self.state = match out {
            Ok(found) => {
                let i = found
                    .hits
                    .partition_point(|hit| (hit.page, hit.at) < origin);
                let i = if i == found.hits.len() { 0 } else { i };
                let i = match self.state {
                    State::Scan { steps, .. } if !found.hits.is_empty() => {
                        advance(i, steps, found.hits.len())
                    }
                    _ => i,
                };
                State::Done { found, i }
            }
            Err(message) => State::Error(message),
        };
        self.hit()
    }

    pub fn hit(&self) -> Option<Hit> {
        match &self.state {
            State::Done { found, i } => found.hits.get(*i).copied(),
            _ => None,
        }
    }

    pub fn step(&mut self, by: isize) -> Option<Hit> {
        match &mut self.state {
            State::Scan { steps, .. } => *steps = steps.saturating_add(by),
            State::Done { found, i } if !found.hits.is_empty() => {
                *i = advance(*i, by, found.hits.len())
            }
            _ => {}
        }
        self.hit()
    }

    pub fn footer(&self, w: u16) -> String {
        let status = match &self.state {
            State::Empty => "Find".into(),
            State::Scan { .. } => "Searching…".into(),
            State::Error(e) => format!("Search failed: {e}"),
            State::Done { found, i } if !found.hits.is_empty() => {
                let flag = if found.capped { "+" } else { "" };
                format!("{}/{}{flag}", i + 1, found.hits.len())
            }
            State::Done { .. } => "No matches".into(),
        };
        let keys = if w >= 64 {
            " · Enter/Shift+Enter · Esc close"
        } else {
            ""
        };
        let room =
            w.saturating_sub(crate::display::width(&status, w) as u16 + keys.len() as u16 + 4);
        clip(
            &format!("{status} · {}_{keys}", clip_left(&self.query, room)),
            w,
        )
    }
}

fn advance(i: usize, by: isize, n: usize) -> usize {
    (i + by.rem_euclid(n as isize) as usize) % n
}

fn insert(s: &mut String, text: &str) {
    for c in text.chars().take_while(|c| !c.is_control()) {
        if s.len() + c.len_utf8() > QUERY_LIMIT {
            break;
        }
        s.push(c);
    }
}

pub(crate) struct Scan {
    query: String,
    tail: String,
    pieces: Vec<(usize, Hit)>,
    found: Matches,
}

impl Scan {
    pub fn new(query: &str) -> Self {
        Self {
            query: query.to_ascii_lowercase(),
            tail: String::new(),
            pieces: Vec::new(),
            found: Matches::default(),
        }
    }

    pub fn push(&mut self, page: u64, text: &str) -> bool {
        if text.is_empty() || self.query.is_empty() {
            return true;
        }
        let start = self.tail.len();
        self.pieces.push((start, Hit { page, at: 0 }));
        self.tail.push_str(text);
        self.tail[start..].make_ascii_lowercase();
        // Keep enough unmatched text to recognize a match divided by a page boundary.
        let mut cut = self
            .tail
            .ceil_char_boundary(self.tail.len().saturating_sub(self.query.len() - 1));
        for (at, _) in self.tail.match_indices(&self.query) {
            if self.found.hits.len() == MAX_HITS {
                self.found.capped = true;
                return false;
            }
            let (start, mut hit) =
                self.pieces[self.pieces.partition_point(|&(start, _)| start <= at) - 1];
            hit.at += at - start;
            self.found.hits.push(hit);
            cut = cut.max(at + self.query.len());
        }
        if cut == self.tail.len() {
            self.pieces.clear();
        } else {
            let i = self.pieces.partition_point(|&(at, _)| at <= cut) - 1;
            self.pieces.drain(..i);
            self.pieces[0].1.at += cut - self.pieces[0].0;
            self.pieces[0].0 = cut;
            for (at, _) in &mut self.pieces {
                *at -= cut
            }
        }
        self.tail.drain(..cut);
        true
    }

    pub fn finish(self) -> Matches {
        self.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_across_pages_including_empty_pages_without_losing_byte_positions() {
        let mut s = Scan::new("DX名");
        assert!(s.push(0, "🦀 D"));
        assert!(s.push(1, ""));
        assert!(s.push(2, "x名 DX"));
        assert!(s.push(3, "名dx名"));
        assert_eq!(
            s.finish().hits,
            [
                Hit { page: 0, at: 5 },
                Hit { page: 2, at: 5 },
                Hit { page: 3, at: 3 }
            ]
        );
    }

    #[test]
    fn cap_only_applies_when_there_is_an_additional_match() {
        let mut s = Scan::new("x");
        assert!(s.push(0, &"X".repeat(MAX_HITS)));
        assert!(!s.push(1, "x"));
        let done = s.finish();
        assert_eq!(done.hits.len(), MAX_HITS);
        assert!(done.capped);
    }
}
