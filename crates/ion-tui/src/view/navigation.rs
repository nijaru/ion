use ion_core::{Item, ItemKind};
use ion_wire::ContentPart;

use super::{Anchor, LiveRows, Viewport};

impl Viewport {
    pub(crate) fn top(&mut self, items: &[Item], live: usize, h: usize) {
        let Some(tail) = self.tail(items, live, h) else {
            return;
        };
        let i = (0..items.len())
            .find(|&i| !self.layout(items, i).rows.is_empty())
            .unwrap_or(items.len());
        self.position(items, (i, 0), tail);
    }

    pub(crate) fn prompt(&mut self, items: &[Item], live: &LiveRows, h: usize, back: bool) {
        let rows = live.slices();
        let n = rows.iter().map(|r| r.len()).sum();
        let Some(tail) = self.tail(items, n, h) else {
            return;
        };
        let (i, row) = self.start(items, n).unwrap_or(tail);
        let live_prompt = rows[4].is_empty() && rows[1..4].iter().any(|r| !r.is_empty());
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
            prompt && !self.layout(items, i).rows.is_empty()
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
        self.leave_hit();
        self.anchor = if at >= tail {
            None
        } else if let Some(item) = items.get(at.0) {
            self.layout(items, at.0).anchor(item.id, at.1)
        } else {
            Some(Anchor::LiveTail { row: at.1 })
        };
    }
}
