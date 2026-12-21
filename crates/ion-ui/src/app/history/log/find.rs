use std::time::{Duration, Instant};

use ion_session::transcript::search_case;
use unicode_segmentation::UnicodeSegmentation;

use super::super::{query, shortcuts::Shortcut};
use crate::Key;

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
            key if Shortcut::Clear.matches(key) => self.query.clear(),
            _ => return false,
        }
        self.edited();
        true
    }

    pub fn paste(&mut self, text: &str) -> bool {
        if query::insert(&mut self.query, text) {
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
        match &self.state {
            State::Empty => crate::display::clip(
                &format!("Search: _ · {} close", Shortcut::Back.primary()),
                w,
            ),
            State::Scan { .. } => query::bar(&self.query, "Searching…", "…", w),
            State::Error(e) => crate::display::clip(&format!("Search failed: {e}"), w),
            State::Done { found, i } if !found.hits.is_empty() => {
                let flag = if found.capped { "+" } else { "" };
                let count = format!("{}/{}{flag}", i + 1, found.hits.len());
                query::bar(&self.query, &count, &count, w)
            }
            State::Done { .. } => query::bar(&self.query, "No matches", "0/0", w),
        }
    }
}

fn advance(i: usize, by: isize, n: usize) -> usize {
    (i + by.rem_euclid(n as isize) as usize) % n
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
            query: query.chars().flat_map(search_case).collect(),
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
        if text.is_ascii() {
            self.tail.push_str(text);
            self.tail[start..].make_ascii_lowercase();
        } else {
            // Offsets are linear until a lowercase mapping changes byte length.
            // An expansion's extra scalars still point at the original character.
            for (at, c) in text.char_indices() {
                let before = self.tail.len();
                for lower in search_case(c) {
                    if self.tail.len() != before {
                        self.pieces.push((self.tail.len(), Hit { page, at }));
                    }
                    self.tail.push(lower);
                }
                if self.tail.len() - before != c.len_utf8() {
                    self.pieces.push((
                        self.tail.len(),
                        Hit {
                            page,
                            at: at + c.len_utf8(),
                        },
                    ));
                }
            }
        }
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
    fn narrow_footer_keeps_the_query_visible_through_scan_and_result() {
        let mut find = Find::default();
        find.paste("long query 界");
        assert!(find.footer(10).contains('界'));
        find.found(Ok(Matches::default()), (0, 0));
        assert!(find.footer(10).contains('界'));
        assert!(find.footer(80).contains("No matches"));
        assert!(find.footer(10).contains("0/0"));
        find.found(
            Ok(Matches {
                hits: vec![Hit { page: 0, at: 0 }],
                capped: true,
            }),
            (0, 0),
        );
        for w in 0..100 {
            let bar = find.footer(w);
            assert!(
                crate::display::width(&bar, w) <= usize::from(w),
                "{w}: {bar}"
            );
            if w >= 4 {
                assert!(bar.contains('界'), "{w}: {bar}");
            }
        }
        assert!(find.footer(10).contains("1/1+"));
    }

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
    fn unicode_hits_keep_original_page_offsets_across_case_changes() {
        let mut scan = Scan::new("résumé ος");
        scan.push(0, "İKRÉSU");
        scan.push(100, "MÉ ΟΣ İrésumé οσ");
        assert_eq!(
            scan.finish().hits,
            [
                Hit {
                    page: 0,
                    at: "İK".len()
                },
                Hit {
                    page: 100,
                    at: "MÉ ΟΣ İ".len()
                },
            ]
        );
    }

    #[test]
    fn match_in_a_lowercase_expansion_points_to_the_original_character() {
        let mut scan = Scan::new("\u{307}x");
        scan.push(0, "hi İ");
        scan.push(10, "x");
        assert_eq!(scan.finish().hits, [Hit { page: 0, at: 3 }]);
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
