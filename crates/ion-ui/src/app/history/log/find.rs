use std::{
    ops::Range,
    time::{Duration, Instant},
};

use ion_session::transcript::search_case;
use unicode_segmentation::UnicodeSegmentation;

use super::{
    super::{query, shortcuts::Shortcut},
    PAGE,
};
use crate::Key;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Point {
    pub page: u64,
    pub at: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Hit {
    pub start: Point,
    end: Point,
}

impl Hit {
    pub fn on_page(self, page: u64) -> Option<Range<usize>> {
        (self.start.page..=self.end.page).contains(&page).then(|| {
            let start = if self.start.page == page {
                self.start.at
            } else {
                0
            };
            let end = if self.end.page == page {
                self.end.at
            } else {
                usize::MAX
            };
            start..end
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Cursor {
    pub origin: Point,
    pub backwards: bool,
}

impl Cursor {
    fn next_page(&self, page: u64, last: u64) -> u64 {
        if self.backwards {
            page.checked_sub(PAGE).unwrap_or(last)
        } else if page == last {
            0
        } else {
            page + PAGE
        }
    }
}

#[derive(Default)]
pub(crate) struct Matches {
    hits: Vec<Hit>,
    i: usize,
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
        cursor: Option<Cursor>,
        steps: isize,
    },
    Done(Matches),
    Error(String),
}

impl Find {
    pub fn pending(&self, now: Instant, origin: Point) -> Option<(&str, Cursor)> {
        let State::Scan { ready, cursor, .. } = self.state else {
            return None;
        };
        (ready <= now).then(|| {
            (
                self.query.as_str(),
                cursor.unwrap_or(Cursor {
                    origin,
                    backwards: false,
                }),
            )
        })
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
                cursor: None,
                steps: 0,
            }
        };
    }

    pub fn found(&mut self, out: Result<Matches, String>, last: u64) -> Option<Hit> {
        let State::Scan { steps, .. } = self.state else {
            return None;
        };
        self.state = match out {
            Ok(found) => State::Done(found),
            Err(message) => State::Error(message),
        };
        self.step(steps, last)
    }

    pub fn hit(&self) -> Option<Hit> {
        let State::Done(found) = &self.state else {
            return None;
        };
        found.hits.get(found.i).copied()
    }

    pub fn step(&mut self, by: isize, last: u64) -> Option<Hit> {
        match &mut self.state {
            State::Scan { steps, .. } => *steps = steps.saturating_add(by),
            State::Done(found) if !found.hits.is_empty() => {
                let n = found.hits.len();
                let target = (found.i as isize).saturating_add(by);
                if last == 0 || (0..n as isize).contains(&target) {
                    found.i = target.rem_euclid(n as isize) as usize;
                } else {
                    // The next scan selects the first (or last) hit of the next
                    // nonempty block. Carry any further key repeats across it.
                    let backwards = target < 0;
                    let mut cursor = Cursor {
                        origin: Point {
                            page: found.hits[0].start.page,
                            at: 0,
                        },
                        backwards,
                    };
                    cursor.origin.page = cursor.next_page(cursor.origin.page, last);
                    self.state = State::Scan {
                        ready: Instant::now(),
                        cursor: Some(cursor),
                        steps: if backwards {
                            target + 1
                        } else {
                            target - n as isize
                        },
                    };
                }
            }
            _ => {}
        }
        self.hit()
    }

    pub fn footer(&self, w: u16, paged: bool) -> String {
        match &self.state {
            State::Empty => crate::display::clip(
                &format!("Search: _ · {} close", Shortcut::Back.primary()),
                w,
            ),
            State::Scan { .. } => query::bar(&self.query, "Searching…", "…", w),
            State::Error(e) => crate::display::clip(&format!("Search failed: {e}"), w),
            State::Done(found) if !found.hits.is_empty() => {
                let count = format!("{}/{}", found.i + 1, found.hits.len());
                if paged {
                    query::bar(
                        &self.query,
                        &format!("{count} in block"),
                        &format!("#{count}"),
                        w,
                    )
                } else {
                    query::bar(&self.query, &count, &count, w)
                }
            }
            State::Done(_) => query::bar(&self.query, "No matches", "0/0", w),
        }
    }
}

// Each block owns all matches starting in it. Scan blocks in either order,
// but always match left-to-right so reversing direction retraces the same hits.
impl super::FindRequest {
    pub(crate) async fn scan(
        &self,
        read: impl AsyncFnMut(u64) -> Result<String, String>,
    ) -> Result<Matches, String> {
        scan(
            &self.query,
            self.cursor,
            (self.artifact.bytes - 1) / PAGE * PAGE,
            read,
        )
        .await
    }
}

async fn scan(
    query: &str,
    cursor: Cursor,
    last: u64,
    mut read: impl AsyncFnMut(u64) -> Result<String, String>,
) -> Result<Matches, String> {
    let query: String = query.chars().flat_map(search_case).collect();
    // Only a query with a proper prefix equal to a suffix can overlap
    // itself. Its alignment can depend on an arbitrarily long run (aa in
    // aaaaa...), so carry the consumed prefix from BOF even for reverse
    // navigation. Independent queries can still seek straight to the cursor.
    let overlaps = query
        .char_indices()
        .skip(1)
        .any(|(i, _)| query.starts_with(&query[i..]));
    let first = if overlaps { 0 } else { cursor.origin.page };
    let mut page = first;
    let mut consumed = 0;
    let mut wrapped = Matches::default();
    loop {
        let mut block = Folded::default();
        block.push(page, &read(page).await?, usize::MAX);
        let len = block.text.len();
        if len > 0 {
            // Only a query-sized suffix may come from later blocks. Empty
            // cleaned pages contribute nothing, and EOF never joins to BOF.
            let limit = len + query.len() - 1;
            let mut next = page;
            while block.text.len() < limit && next < last {
                next += PAGE;
                block.push(next, &read(next).await?, limit);
            }
            let hits = block.hits(&query, len, &mut consumed);
            if !hits.is_empty() {
                let i = if cursor.backwards {
                    hits.len() - 1
                } else if page == cursor.origin.page {
                    hits.partition_point(|hit| hit.start.at < cursor.origin.at)
                } else {
                    0
                };
                if overlaps && cursor.backwards {
                    // Keep the latest preceding block, or the last one at EOF
                    // if there was no preceding match.
                    wrapped = Matches { hits, i };
                } else if i < hits.len() && (!overlaps || page >= cursor.origin.page) {
                    return Ok(Matches { hits, i });
                } else if wrapped.hits.is_empty() {
                    wrapped.hits = hits;
                }
            }
        }
        if overlaps {
            if page == last
                || (cursor.backwards && page == cursor.origin.page && !wrapped.hits.is_empty())
            {
                return Ok(wrapped);
            }
            page += PAGE;
            continue;
        }
        consumed = 0;
        page = cursor.next_page(page, last);
        if page == first {
            return Ok(wrapped);
        }
    }
}

#[derive(Default)]
struct Folded {
    text: String,
    pieces: Vec<Piece>,
}

struct Piece {
    offset: usize,
    source: Point,
    // A case expansion or contraction maps back to one whole source scalar.
    scalar: Option<usize>,
}

impl Folded {
    fn push(&mut self, page: u64, text: &str, limit: usize) {
        if text.is_empty() {
            return;
        }
        let base = self.text.len();
        self.pieces.push(Piece {
            offset: base,
            source: Point { page, at: 0 },
            scalar: None,
        });
        if text.is_ascii() {
            self.text.push_str(&text[..text.len().min(limit - base)]);
            self.text[base..].make_ascii_lowercase();
            return;
        }
        for (at, c) in text.char_indices() {
            let offset = self.text.len();
            if offset >= limit {
                break;
            }
            self.text.extend(search_case(c));
            if self.text.len() - offset != c.len_utf8() {
                self.pieces.push(Piece {
                    offset,
                    source: Point { page, at },
                    scalar: Some(c.len_utf8()),
                });
                self.pieces.push(Piece {
                    offset: self.text.len(),
                    source: Point {
                        page,
                        at: at + c.len_utf8(),
                    },
                    scalar: None,
                });
            }
        }
    }

    fn source(&self, byte: usize, end: bool) -> Point {
        let piece = &self.pieces[self.pieces.partition_point(|p| p.offset <= byte) - 1];
        let mut point = piece.source;
        point.at += match piece.scalar {
            Some(len) => {
                if end {
                    len
                } else {
                    0
                }
            }
            None => byte - piece.offset + usize::from(end),
        };
        point
    }

    fn hits(&self, query: &str, len: usize, consumed: &mut usize) -> Vec<Hit> {
        let start = *consumed;
        let mut hits = Vec::new();
        if start < len {
            for (offset, _) in self.text[start..].match_indices(query) {
                let at = start + offset;
                if at >= len {
                    break;
                }
                *consumed = at + query.len();
                hits.push(Hit {
                    start: self.source(at, false),
                    end: self.source(*consumed - 1, true),
                });
            }
        }
        *consumed = consumed.saturating_sub(len);
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(find: &mut Find, pages: &[&str], origin: Point) -> Option<Hit> {
        let last = (pages.len() as u64 - 1) * PAGE;
        while let Some((q, cursor)) = find.pending(Instant::now() + Duration::from_secs(1), origin)
        {
            let out = scan(q, cursor, last, async |page| {
                Ok(pages[(page / PAGE) as usize].into())
            })
            .await;
            find.found(out, last);
        }
        find.hit()
    }

    #[tokio::test]
    async fn pages_in_both_directions_from_the_current_row_and_wraps() {
        let page = "x...".repeat(4096);
        let pages = [page.as_str(); 3];
        let last = 2 * PAGE;
        let origin = Point { page: last, at: 5 };
        let mut find = Find::default();
        find.paste("X");
        let hit = run(&mut find, &pages, origin).await.unwrap();
        assert_eq!(hit.start, Point { page: last, at: 8 });
        find.step(4094, last);
        for (i, step) in (0..12287)
            .map(|i| (i, 1))
            .chain((0..12288).rev().map(|i| (i, -1)))
        {
            let hit = run(&mut find, &pages, origin).await.unwrap();
            assert_eq!(hit.start.page, i as u64 / 4096 * PAGE);
            assert_eq!(
                hit.on_page(hit.start.page),
                Some(i % 4096 * 4..i % 4096 * 4 + 1)
            );
            find.step(step, last);
        }
    }

    #[tokio::test]
    async fn every_page_split_matches_flat_non_overlapping_search() {
        for (text, query) in [
            ("aaaa", "aa"),
            ("aAaaAaa", "aa"),
            ("ababababa", "aba"),
            ("abababab", "abab"),
            ("abbabb", "abb"),
            ("aaaaaa", "aaa"),
        ] {
            let expected: Vec<_> = text
                .to_lowercase()
                .match_indices(query)
                .map(|(at, _)| at..at + query.len())
                .collect();
            for split in 0..1 << (text.len() - 1) {
                let mut starts = vec![0];
                starts.extend((1..text.len()).filter(|i| split & (1 << (i - 1)) != 0));
                starts.push(text.len());
                let pages: Vec<_> = starts.windows(2).map(|p| &text[p[0]..p[1]]).collect();
                let last = PAGE * (pages.len() - 1) as u64;
                let absolute = |p: Point| starts[(p.page / PAGE) as usize] + p.at;
                for backwards in [false, true] {
                    let mut find = Find::default();
                    find.paste(query);
                    let origin = Point { page: last, at: 0 };
                    let first = expected
                        .iter()
                        .position(|r| r.start >= absolute(origin))
                        .unwrap_or(0);
                    for step in 0..=expected.len() {
                        let hit = run(&mut find, &pages, origin).await.unwrap();
                        let index = if backwards {
                            first + expected.len() - step
                        } else {
                            first + step
                        };
                        assert_eq!(
                            absolute(hit.start)..absolute(hit.end),
                            expected[index % expected.len()],
                            "{query} in {pages:?}, backwards={backwards}"
                        );
                        find.step(if backwards { -1 } else { 1 }, last);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn narrow_footer_keeps_the_query_visible_through_scan_and_result() {
        let mut find = Find::default();
        let origin = Point { page: 0, at: 0 };
        find.paste("long query 界");
        assert!(find.footer(10, false).contains('界'));
        run(&mut find, &[""], origin).await;
        assert!(find.footer(80, false).contains("No matches"));
        assert!(find.footer(10, false).contains("0/0"));
        find.edited();
        run(&mut find, &["long query 界"], origin).await;
        for w in 0..100 {
            let bar = find.footer(w, true);
            assert!(
                crate::display::width(&bar, w) <= usize::from(w),
                "{w}: {bar}"
            );
            if w >= 4 {
                assert!(bar.contains('界'), "{w}: {bar}");
            }
        }
        assert!(find.footer(80, true).contains("1/1 in block"));
    }

    #[tokio::test]
    async fn unicode_spans_cross_empty_pages_and_map_expansions_back_to_source() {
        let mut find = Find::default();
        let origin = Point { page: 0, at: 0 };
        find.paste("résumé ος");
        let pages = ["İKRÉSU", "", "MÉ ΟΣ İrésumé οσ"];
        let hit = run(&mut find, &pages, origin).await.unwrap();
        assert_eq!(hit.on_page(0), Some("İK".len()..usize::MAX));
        assert_eq!(hit.on_page(2 * PAGE), Some(0.."MÉ ΟΣ".len()));
        find.step(1, 2 * PAGE);
        let next = run(&mut find, &pages, origin).await.unwrap();
        assert_eq!(
            next.on_page(2 * PAGE),
            Some("MÉ ΟΣ İ".len()..pages[2].len())
        );
        find.step(-1, 2 * PAGE);
        assert_eq!(run(&mut find, &pages, origin).await, Some(hit));
        for query in ["i", "\u{307}"] {
            let mut find = Find::default();
            find.paste(query);
            let hit = run(&mut find, &["hi İ"], Point { at: 2, ..origin })
                .await
                .unwrap();
            assert_eq!(hit.on_page(0), Some(3..5));
        }
    }
}
