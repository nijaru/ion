use ion_session::{Item, ItemId};

use super::{Anchor, Row, Viewport, row::Wrap};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Hit {
    anchor: Anchor,
    row: usize,
}

impl Hit {
    pub(crate) fn same_source(self, other: Self) -> bool {
        self.item().is_some() && self.anchor == other.anchor
    }

    pub fn marks(self, id: Option<ItemId>, row: usize) -> bool {
        (self.item(), self.row) == (id, row)
    }

    pub(crate) fn item(self) -> Option<ItemId> {
        match self.anchor {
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
            // Keep contextual casing (e.g. Greek final sigma) within each word.
            out.push_str(&word.to_lowercase());
        }
    }
    out.make_ascii_lowercase();
}

fn matching<'a>(rows: impl Iterator<Item = &'a Row>, query: &str) -> Vec<usize> {
    let mut text = String::new();
    let mut starts = Vec::new();
    let mut hits = Vec::new();
    let mut line = String::new();
    let mut normalized = String::new();
    for (i, row) in rows.enumerate() {
        line.clear();
        line.extend(row.spans.iter().map(|span| span.text.as_str()));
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
        let body = normalized.as_str();
        if row.wrap == Wrap::Break || body.is_empty() {
            match_run(&text, &starts, query, &mut hits);
            text.clear();
            starts.clear();
        }
        if !body.is_empty() {
            if !text.is_empty() && row.wrap == Wrap::Space {
                text.push(' ');
            }
            starts.push((text.len(), i));
            text.push_str(body);
        }
    }
    match_run(&text, &starts, query, &mut hits);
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

pub(crate) fn live_hits(live: [&[Row]; 5], query: &str) -> Vec<Hit> {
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
            matching(layout.rows.iter(), query)
                .into_iter()
                .filter_map(|row| {
                    Some(Hit {
                        anchor: layout.anchor(items[i].id, row)?,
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
fn live_search_normalizes_whitespace_and_contextual_case_across_wraps() {
    let mut rows = super::LiveRows::default();
    let live = ion_session::LiveTail {
        reasoning: "OTHER\nΟΣ   NEXT\nunchanged".into(),
        ..Default::default()
    };
    rows.update(&live, 7, true, false);
    for (query, row) in [("ος\u{2003}next", 1), ("│ ΟΣ", 1), ("NEXT", 2)] {
        let hits = live_hits(rows.search_slices(), &normalize(query));
        assert_eq!(hits.len(), 1, "{query}");
        assert!(hits[0].marks(None, row));
    }
}
