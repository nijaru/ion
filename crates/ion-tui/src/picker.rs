use std::{
    io::Write,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{Frame, Key, ShadowDiff, Style, view::style::BRAND};

static NEXT_PAINT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PickerRow<Id> {
    pub id: Id,
    pub label: String,
    pub available: bool,
}

pub struct Picker<Id> {
    rows: Vec<PickerRow<Id>>,
    anchor: Option<Id>,
    index: usize,
    top: usize,
    painted: Option<PickerRow<Id>>,
    pending: Option<(u64, PickerRow<Id>)>,
}

impl<Id: Eq + Clone> Default for Picker<Id> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            anchor: None,
            index: 0,
            top: 0,
            painted: None,
            pending: None,
        }
    }
}

impl<Id: Eq + Clone> Picker<Id> {
    pub const MAX_VISIBLE: usize = 10;

    pub(crate) fn select(&mut self, id: Option<Id>) {
        self.anchor = id;
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn replace(&mut self, rows: Vec<PickerRow<Id>>) {
        self.rows = rows;
        if self.anchor.is_none() {
            self.anchor = self.rows.first().map(|row| row.id.clone());
        }
        self.index = self
            .anchor
            .as_ref()
            .and_then(|id| self.rows.iter().position(|row| &row.id == id))
            .unwrap_or(0);
        self.invalidate();
        self.reveal(Self::MAX_VISIBLE);
    }

    pub fn selected(&self) -> Option<&PickerRow<Id>> {
        self.rows
            .get(self.index)
            .filter(|row| self.anchor.as_ref().is_none_or(|id| &row.id == id))
    }

    pub fn visible(&self) -> &[PickerRow<Id>] {
        &self.rows[self.top..(self.top + Self::MAX_VISIBLE).min(self.rows.len())]
    }

    pub fn key(&mut self, key: Key) -> Option<Id> {
        if key == Key::Escape {
            self.rows.clear();
            self.anchor = None;
            self.top = 0;
            self.index = 0;
            self.invalidate();
            return None;
        }
        let n = self.rows.len().checked_sub(1)?;
        self.index = match key {
            Key::Enter => {
                return self
                    .selected()
                    .filter(|row| row.available && Some(*row) == self.painted.as_ref())
                    .map(|row| row.id.clone());
            }
            Key::Up => self.index.saturating_sub(1),
            Key::Down => self.index.saturating_add(1).min(n),
            _ => return None,
        };
        self.anchor = self.rows.get(self.index).map(|row| row.id.clone());
        self.invalidate();
        self.reveal(Self::MAX_VISIBLE);
        None
    }

    pub fn paint(&mut self, frame: &mut Frame, x: u16, y: u16) {
        self.paint_until(frame, x, y, frame.size().1);
    }

    pub(crate) fn paint_until(&mut self, frame: &mut Frame, x: u16, y: u16, bottom: u16) {
        let n = usize::from(bottom.saturating_sub(y)).min(Self::MAX_VISIBLE);
        self.invalidate();
        frame.picker = None;
        if n == 0 || x >= frame.size().0 {
            return;
        }
        self.reveal(n);
        for (i, row) in self.rows[self.top..].iter().take(n).enumerate() {
            let selected =
                self.top + i == self.index && self.anchor.as_ref().is_none_or(|id| &row.id == id);
            let style = Style {
                dim: !row.available,
                reverse: selected,
                ..Style::default()
            };
            let label = if row.available {
                row.label.clone()
            } else {
                format!("{} · unavailable", row.label)
            };
            if selected {
                frame.put_str(x, y + i as u16, "›", BRAND);
            }
            frame.put_str(x + 2, y + i as u16, &label, style);
            if selected && row.available {
                let id = NEXT_PAINT.fetch_add(1, Ordering::Relaxed);
                frame.picker = Some(id);
                self.pending = Some((id, row.clone()));
            }
        }
    }

    pub fn acknowledge<W: Write>(&mut self, out: &ShadowDiff<W>) {
        if self
            .pending
            .as_ref()
            .is_some_and(|(id, _)| out.shadow().and_then(|frame| frame.picker) == Some(*id))
        {
            self.painted = self.pending.take().map(|(_, row)| row);
        }
    }

    fn invalidate(&mut self) {
        self.pending = None;
        self.painted = None;
    }

    fn reveal(&mut self, n: usize) {
        self.top = self.top.min(self.index);
        if self.index >= self.top + n {
            self.top = self.index + 1 - n;
        }
        self.top = self.top.min(self.rows.len().saturating_sub(n));
    }
}
