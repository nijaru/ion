use ion_session::{Item, ItemId};

use super::{Anchor, Row, Viewport, row::Wrap};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Hit {
    anchor: Anchor,
    row: usize,
}

impl Hit {
    pub(crate) fn anchor(self) -> Anchor {
        self.anchor
    }

    pub fn marks(self, id: Option<ItemId>, row: usize) -> bool {
        (self.item(), self.row) == (id, row)
    }

    pub(crate) fn item(self) -> Option<ItemId> {
        self.anchor.item()
    }
}

impl Anchor {
    pub(crate) fn item(self) -> Option<ItemId> {
        match self {
            Anchor::Item { id, .. } => Some(id),
            Anchor::LiveTail { .. } => None,
        }
    }
}

pub(crate) fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    normalize_into(s, &mut out);
    out
}

fn normalize_into(s: &str, out: &mut String) {
    out.clear();
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.is_ascii() {
            out.push_str(word);
        } else {
            out.extend(word.chars().flat_map(ion_session::transcript::search_case));
        }
    }
    out.make_ascii_lowercase();
}

#[derive(Default)]
struct Run {
    text: String,
    starts: Vec<(usize, usize)>,
}

impl Run {
    fn push(&mut self, row: usize, wrap: Wrap, body: &str, query: &str, hits: &mut Vec<usize>) {
        if wrap == Wrap::Break || body.is_empty() {
            self.finish(query, hits);
        }
        if !body.is_empty() {
            if !self.text.is_empty() && wrap == Wrap::Space {
                self.text.push(' ');
            }
            self.starts.push((self.text.len(), row));
            self.text.push_str(body);
        }
    }

    fn finish(&mut self, query: &str, hits: &mut Vec<usize>) {
        if self.starts.is_empty() {
            return;
        }
        match_run(&self.text, &self.starts, query, hits);
        self.text.clear();
        self.starts.clear();
    }
}

fn matching(rows: impl Iterator<Item = impl std::borrow::Borrow<Row>>, query: &str) -> Vec<usize> {
    let mut prose = Run::default();
    let mut columns = Vec::<Run>::new();
    let mut hits = Vec::new();
    let mut line = String::new();
    let mut normalized = String::new();
    for (i, row) in rows.enumerate() {
        let row = row.borrow();
        line.clear();
        line.extend(row.spans.iter().map(|span| span.text.as_str()));
        if !row.cells.is_empty() {
            prose.finish(query, &mut hits);
            // Follow each cell vertically, not through padding and into its neighbor.
            while columns.len() < row.cells.len() {
                columns.push(Run::default());
            }
            for (run, cell) in columns.iter_mut().zip(&row.cells) {
                normalize_into(&line[cell.bytes.clone()], &mut normalized);
                run.push(i, cell.wrap, &normalized, query, &mut hits);
            }
            continue;
        }
        if !columns.is_empty() {
            for mut run in columns.drain(..) {
                run.finish(query, &mut hits);
            }
        }
        let (prefix, body) = line.split_at(row.prefix);
        // match_run already covers single rows. Only visible markers can add
        // a match that isn't in the body, and they don't join wrapped lines.
        if !prefix.trim().is_empty() {
            normalize_into(&line, &mut normalized);
            if normalized.contains(query) {
                hits.push(i);
            }
        }
        normalize_into(body, &mut normalized);
        prose.push(i, row.wrap, &normalized, query, &mut hits);
    }
    prose.finish(query, &mut hits);
    for run in &mut columns {
        run.finish(query, &mut hits);
    }
    hits.sort_unstable();
    hits.dedup();
    hits
}

fn match_run(text: &str, starts: &[(usize, usize)], query: &str, hits: &mut Vec<usize>) {
    let mut from = 0;
    while let Some(off) = text[from..].find(query) {
        let at = from + off;
        let i = starts.partition_point(|&(start, _)| start <= at) - 1;
        hits.push(starts[i].1);
        // Only one hit per starting row, including overlapping occurrences.
        let Some(&(next, _)) = starts.get(i + 1) else {
            break;
        };
        from = next;
    }
}

pub(crate) fn live_hits(live: [&[Row]; 6], query: &str) -> Vec<Hit> {
    if query.is_empty() {
        return Vec::new();
    }
    matching(live.into_iter().flatten(), query)
        .into_iter()
        .map(|row| Hit {
            anchor: Anchor::LiveTail { row },
            row,
        })
        .collect()
}

impl Viewport {
    pub(crate) fn artifact_version(&self) -> u64 {
        self.artifact_version
    }

    pub(crate) fn item_hit(&mut self, item: &Item) -> Option<Hit> {
        self.group(item)?;
        Some(Hit {
            anchor: Anchor::Item {
                id: item.id,
                source: 0,
                sub_row: 0,
            },
            row: 0,
        })
    }

    pub(crate) fn committed_hits(
        &mut self,
        items: &[Item],
        i: usize,
        query: &str,
        hits: &mut Vec<Hit>,
    ) {
        let layout = self.layout(items, i);
        hits.extend(
            matching(layout.rows(&items[i], 0), query)
                .into_iter()
                .filter_map(|row| {
                    Some(Hit {
                        anchor: layout.anchor(&items[i], row)?,
                        row,
                    })
                }),
        );
    }

    pub(crate) fn nearest_hit(
        &mut self,
        items: &[Item],
        live_rows: usize,
        h: usize,
        committed: &[Hit],
        live: &[Hit],
    ) -> usize {
        let Some((i, row)) = self
            .start(items, live_rows)
            .or_else(|| self.tail(items, live_rows, h))
            .map(|c| c.at)
        else {
            return 0;
        };
        let at = if let Some(item) = items.get(i) {
            committed.partition_point(|hit| matches!(hit.anchor, Anchor::Item { id, .. } if (id, hit.row) < (item.id, row)))
        } else {
            committed.len() + live.partition_point(|hit| hit.row < row)
        };
        if at == committed.len() + live.len() {
            0
        } else {
            at
        }
    }

    pub(crate) fn jump(&mut self, hit: Hit) {
        self.set_anchor(Some(hit.anchor));
        self.at_hit = true;
    }

    pub(crate) fn is_at_hit(&self) -> bool {
        self.at_hit
    }

    pub(crate) fn leave_hit(&mut self) {
        self.at_hit = false;
    }
}

#[test]
fn find_follows_wrapped_table_cells_without_crossing_columns_or_hard_breaks() {
    let table = "| Path | Notes |\n| --- | ---: |\n| src/deep/long_name.rs | alpha beta gamma<br>delta |\n| 界 | [docs](guide/quickstart.md#intro) |";
    for w in [18, 26, 80] {
        let rows = super::markdown::render(table, w).rows;
        let find = |q| matching(rows.iter(), q);
        assert_eq!(find("src/deep/long_name.rs"), [2], "{w}");
        assert_eq!(find("alpha beta gamma"), [2], "{w}");
        assert!(find("gamma delta").is_empty());
        assert!(find("rs alpha").is_empty());
        assert!(find("delta docs").is_empty());
        assert_eq!(find("guide/quickstart.md#intro").len(), 1, "{w}");
        let line = rows
            .iter()
            .position(|row| row.text().split('│').next().unwrap().contains('l'))
            .unwrap();
        assert_eq!(find("long_name.rs"), [line], "{w}");
    }
}

#[test]
fn search_case_is_independent_of_word_wrap() {
    for w in [1, 2, 8] {
        let rows = super::markdown::render("ΟΣΟΣ", w).rows;
        assert_eq!(matching(rows.iter(), &normalize("οσος")), [0], "{w}");
    }
}

#[test]
fn live_search_normalizes_whitespace_and_case_across_wraps() {
    let mut rows = super::LiveRows::default();
    let live = ion_session::LiveTail {
        reasoning: "OTHER\nΟΣ   NEXT\nunchanged".into(),
        ..Default::default()
    };
    rows.update(&live, 5, true, false);
    for (query, row) in [("ος\u{2003}next", 1), ("ΟΣ", 1), ("NEXT", 2)] {
        let hits = live_hits(rows.search_slices(), &normalize(query));
        assert_eq!(hits.len(), 1, "{query}");
        assert!(hits[0].marks(None, row));
    }
}
