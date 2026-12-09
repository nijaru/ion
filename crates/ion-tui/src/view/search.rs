use ion_core::{Item, ItemId};

use super::{Anchor, Row, Viewport, row::Wrap};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Hit {
    anchor: Anchor,
    row: usize,
}

impl Hit {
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
            text.push_str(&body);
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

    /// Item-level hit for a full-content match whose text is not in any
    /// previewed row; prefers a matching row when one exists.
    pub(crate) fn item_hit(&mut self, items: &[Item], i: usize, query: &str) -> Option<Hit> {
        let item = items.get(i)?;
        let layout = self.layout(items, i);
        let row = matching(layout.rows.iter(), query)
            .first()
            .copied()
            .unwrap_or(0);
        Some(Hit {
            anchor: layout.anchor(item.id, row)?,
            row,
        })
    }

    pub(crate) fn committed_hits(&mut self, items: &[Item], query: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        if query.is_empty() {
            return hits;
        }
        for (i, item) in items.iter().enumerate() {
            let layout = self.layout(items, i);
            hits.extend(
                matching(layout.rows.iter(), query)
                    .into_iter()
                    .filter_map(|row| {
                        Some(Hit {
                            anchor: layout.anchor(item.id, row)?,
                            row,
                        })
                    }),
            );
        }
        hits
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
        self.anchor = Some(hit.anchor);
        self.at_hit = true;
    }

    pub(crate) fn is_at_hit(&self) -> bool {
        self.at_hit
    }

    pub(crate) fn leave_hit(&mut self) {
        self.at_hit = false;
    }
}
