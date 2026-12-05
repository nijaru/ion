use ion_core::{Item, ItemId};

use super::{Anchor, Row, Viewport};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Hit {
    anchor: Anchor,
    row: usize,
}

impl Hit {
    pub fn marks(self, id: Option<ItemId>, row: usize) -> bool {
        let item = match self.anchor {
            Anchor::Item { id, .. } => Some(id),
            Anchor::LiveTail { .. } => None,
        };
        (item, self.row) == (id, row)
    }

    pub(super) fn exact_row(self, anchor: Anchor, starts: &[usize]) -> Option<usize> {
        let Anchor::Item { source, .. } = anchor else {
            return None;
        };
        (self.anchor == anchor && starts.get(self.row) == Some(&source)).then_some(self.row)
    }
}

fn normalize(s: &str) -> String {
    s.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn matching<'a>(rows: impl Iterator<Item = &'a Row>, query: &str) -> Vec<usize> {
    let mut text = String::new();
    let mut starts = Vec::new();
    let mut hits = Vec::new();
    for (i, row) in rows.enumerate() {
        if normalize(&row.text()).contains(query) {
            hits.push(i);
        }
        let body = normalize(&row.content());
        if !body.is_empty() {
            if !text.is_empty() && !row.joins_word {
                text.push(' ');
            }
            starts.push((text.len(), i));
            text.push_str(&body);
        }
    }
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
    hits.sort_unstable();
    hits.dedup();
    hits
}

impl Viewport {
    pub(crate) fn find(&mut self, items: &[Item], live: [&[Row]; 3], query: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        let query = normalize(query);
        if query.is_empty() {
            return hits;
        }
        for (i, item) in items.iter().enumerate() {
            let layout = self.layout(items, i);
            hits.extend(
                matching(layout.rows.iter(), &query)
                    .into_iter()
                    .map(|row| Hit {
                        anchor: Anchor::Item {
                            id: item.id,
                            source: layout.starts[row],
                        },
                        row,
                    }),
            );
        }
        hits.extend(
            matching(live.into_iter().flatten(), &query)
                .into_iter()
                .map(|row| Hit {
                    anchor: Anchor::LiveTail { row },
                    row,
                }),
        );
        hits
    }

    pub(crate) fn jump(&mut self, hit: Hit) {
        self.anchor = Some(hit.anchor);
        self.jump = Some(hit);
    }

    pub(crate) fn is_at_hit(&self) -> bool {
        self.jump.is_some()
    }

    pub(crate) fn leave_hit(&mut self) {
        self.jump = None;
    }
}
