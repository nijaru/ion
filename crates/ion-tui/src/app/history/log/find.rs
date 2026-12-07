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

pub(super) enum Find {
    Edit(String),
    Scan(String),
    Done {
        query: String,
        found: Matches,
        i: usize,
    },
    Error {
        query: String,
        message: String,
    },
}

impl Find {
    pub fn query(&self) -> &str {
        match self {
            Self::Edit(s)
            | Self::Scan(s)
            | Self::Done { query: s, .. }
            | Self::Error { query: s, .. } => s,
        }
    }

    pub fn key(&mut self, key: Key) -> bool {
        let Self::Edit(query) = self else {
            return false;
        };
        match key {
            Key::Char(c) if !c.is_control() => insert(query, c.encode_utf8(&mut [0; 4])),
            Key::Backspace => {
                query.pop();
            }
            Key::Ctrl('u') => query.clear(),
            Key::Enter if !query.is_empty() => *self = Self::Scan(std::mem::take(query)),
            _ => {}
        }
        true
    }

    pub fn paste(&mut self, text: &str) -> bool {
        let Self::Edit(query) = self else {
            return false;
        };
        insert(query, text);
        true
    }

    pub fn hit(&self) -> Option<Hit> {
        match self {
            Self::Done { found, i, .. } => found.hits.get(*i).copied(),
            _ => None,
        }
    }

    pub fn step(&mut self, back: bool) -> Option<Hit> {
        if let Self::Done { found, i, .. } = self {
            let n = found.hits.len();
            if n != 0 {
                *i = (*i + if back { n - 1 } else { 1 }) % n;
            }
        }
        self.hit()
    }

    pub fn footer(&self, w: u16) -> String {
        match self {
            Self::Edit(query) => {
                let keys = if w >= 32 {
                    " · Enter find · Esc clear"
                } else {
                    ""
                };
                let room = w.saturating_sub(keys.len() as u16 + 2);
                clip(&format!("/{}_{}", clip_left(query, room), keys), w)
            }
            Self::Scan(s) => clip(&format!("Searching for {s}… · Esc cancels"), w),
            Self::Error { message, .. } => clip(&format!("Search failed: {message} · / retry"), w),
            Self::Done { found, i, .. } if !found.hits.is_empty() => {
                let flag = if found.capped { "+" } else { "" };
                clip(
                    &format!(
                        "{}/{}{flag} · n/N match · y copy · / find",
                        i + 1,
                        found.hits.len()
                    ),
                    w,
                )
            }
            Self::Done { .. } => clip("No matches · / find · Esc clear", w),
        }
    }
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
