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

impl Viewport {
    pub(crate) fn find(&mut self, items: &[Item], live: [&[Row]; 2], query: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        if query.is_empty() {
            return hits;
        }
        let matches = |r: &Row| r.text().to_lowercase().contains(query);
        self.first = items.first().map(|item| item.id);
        for item in items {
            let layout = self.layout(item);
            hits.extend(
                layout
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| matches(r))
                    .map(|(row, _)| Hit {
                        anchor: Anchor::Item {
                            id: item.id,
                            source: layout.starts[row],
                        },
                        row,
                    }),
            );
        }
        hits.extend(
            live.into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, r)| matches(r))
                .map(|(row, _)| Hit {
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
