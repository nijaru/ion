use ion_ai::ContentPart;
use ion_session::{Item, ItemKind};

use super::{Anchor, LiveRows, Viewport};

impl Viewport {
    pub(crate) fn first_visible<'a>(
        &mut self,
        items: &'a [Item],
        live: &LiveRows,
        h: usize,
    ) -> Option<&'a Item> {
        let n = live.len();
        let mut cursor = self.start(items, n).or_else(|| self.tail(items, n, h))?;
        let (i, row) = cursor.at;
        let mut left = h;
        for j in i..items.len() {
            let item = self.display_item(items, j);
            let layout = cursor
                .layout
                .take()
                .unwrap_or_else(|| self.layout(items, j));
            for r in layout.rows(item, if i == j { row } else { 0 }) {
                left = left.checked_sub(1)?;
                if r.spans.iter().any(|s| !s.text.trim().is_empty()) {
                    return Some(item);
                }
            }
        }
        None
    }

    pub(crate) fn focus_item(&mut self, id: ion_session::ItemId) {
        self.set_anchor(Some(Anchor::Item {
            id,
            source: 0,
            sub_row: 0,
        }));
    }

    pub(crate) fn top(&mut self, items: &[Item], live: usize, h: usize) {
        let Some(tail) = self.tail(items, live, h) else {
            return;
        };
        let i = (0..items.len())
            .find(|&i| self.layout(items, i).len() != 0)
            .unwrap_or(items.len());
        self.position(items, (i, 0), tail.at);
    }

    pub(crate) fn prompt(&mut self, items: &[Item], live: &LiveRows, h: usize, back: bool) {
        let rows = live.slices();
        let n = rows.iter().map(|r| r.len()).sum();
        let Some(tail) = self.tail(items, n, h) else {
            return;
        };
        let tail = tail.at;
        let (i, row) = self.start(items, n).map_or(tail, |c| c.at);
        let [_, body @ .., tools] = rows;
        let live_prompt = tools.is_empty() && body.iter().any(|r| !r.is_empty());
        let mut marked = |i: usize| {
            let Some(item) = items.get(i) else {
                return live_prompt;
            };
            let prompt = match &item.kind {
                ItemKind::User(_) | ItemKind::Steer(_) | ItemKind::Operator(_) => true,
                ItemKind::Assistant(msg) => !msg
                    .parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ToolCall { .. })),
                _ => false,
            };
            prompt && self.layout(items, i).len() != 0
        };
        let target = if back {
            (0..i + usize::from(row > 0)).rev().find(|&i| marked(i))
        } else {
            (i + 1..=items.len()).find(|&i| marked(i))
        };
        if let Some(i) = target {
            self.position(items, (i, 0), tail);
        }
    }

    pub(super) fn position(&mut self, items: &[Item], at: (usize, usize), tail: (usize, usize)) {
        let anchor = if at >= tail {
            None
        } else if at.0 < items.len() {
            let item = self.display_item(items, at.0);
            self.layout(items, at.0).anchor(item, at.1)
        } else {
            Some(Anchor::LiveTail { row: at.1 })
        };
        self.set_anchor(anchor);
    }
}
