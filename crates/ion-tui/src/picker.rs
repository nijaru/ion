use std::{io::Write, ops::Range};

use crate::{
    Frame, Key, ShadowDiff,
    list::{ListRow, Window, paint_list},
};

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
    window: Window,
    limit: usize,
    choice: crate::screen::Presentation<PickerRow<Id>>,
}

impl<Id: Eq + Clone> Default for Picker<Id> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            anchor: None,
            index: 0,
            window: Window::default(),
            limit: Self::MAX_VISIBLE,
            choice: Default::default(),
        }
    }
}

impl<Id: Eq + Clone> Picker<Id> {
    pub const MAX_VISIBLE: usize = 10;

    pub fn select(&mut self, id: Option<Id>) {
        self.anchor = id;
    }

    pub fn rows(&self) -> &[PickerRow<Id>] {
        &self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn len(&self) -> usize {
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
        self.invalidate_paint();
        self.window.reveal(self.index, self.rows.len(), self.limit);
    }

    pub fn selected(&self) -> Option<&PickerRow<Id>> {
        self.rows
            .get(self.index)
            .filter(|row| self.anchor.as_ref().is_none_or(|id| &row.id == id))
    }

    pub fn position(&self) -> Option<(usize, usize)> {
        self.selected().map(|_| (self.index + 1, self.rows.len()))
    }

    pub fn visible(&self) -> &[PickerRow<Id>] {
        &self.rows[self.window.range(self.rows.len(), self.limit)]
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let Some(last) = self.rows.len().checked_sub(1) else {
            return;
        };
        let i = self.index.saturating_add_signed(delta).min(last);
        if i == self.index && self.selected().is_some() {
            return;
        }
        self.index = i;
        self.anchor = Some(self.rows[self.index].id.clone());
        self.invalidate_paint();
        self.window.reveal(self.index, self.rows.len(), self.limit);
    }

    pub fn painted_selection(&self) -> Option<&PickerRow<Id>> {
        self.selected()
            .filter(|row| Some(*row) == self.choice.visible())
    }

    pub fn key(&mut self, key: Key) -> Option<Id> {
        match key {
            Key::Escape => *self = Self::default(),
            Key::Enter => {
                return self
                    .painted_selection()
                    .filter(|row| row.available)
                    .map(|row| row.id.clone());
            }
            Key::Up if self.index == 0 && self.selected().is_some() => self.scroll_by(isize::MAX),
            Key::Down if self.index + 1 == self.len() && self.selected().is_some() => {
                self.scroll_by(-isize::MAX)
            }
            Key::Up => self.scroll_by(-1),
            Key::Down => self.scroll_by(1),
            Key::Home => self.scroll_by(-isize::MAX),
            Key::End => self.scroll_by(isize::MAX),
            Key::PageUp => self.scroll_by(-(self.limit as isize)),
            Key::PageDown => self.scroll_by(self.limit as isize),
            _ => {}
        }
        None
    }

    pub fn paint(&mut self, frame: &mut Frame, x: u16, y: u16) {
        self.paint_until(frame, x, y..frame.size().1, None, None);
    }

    pub fn reveal(&mut self, height: usize) -> &[PickerRow<Id>] {
        self.limit = height;
        let range = self.window.reveal(self.index, self.rows.len(), self.limit);
        &self.rows[range]
    }

    pub fn paint_until(
        &mut self,
        frame: &mut Frame,
        x: u16,
        area: Range<u16>,
        active: Option<&Id>,
        empty_text: Option<&str>,
    ) {
        self.paint_with(
            frame,
            x,
            area,
            empty_text,
            |frame, area, visible, selected| {
                let rows: Vec<_> = visible
                    .iter()
                    .enumerate()
                    .map(|(i, row)| ListRow {
                        label: &row.label,
                        detail: None,
                        selected: selected == Some(i),
                        available: row.available,
                        active: active == Some(&row.id),
                        elide_left: false,
                    })
                    .collect();
                paint_list(frame, area, x, &rows, empty_text);
            },
        );
    }

    pub fn paint_with(
        &mut self,
        frame: &mut Frame,
        x: u16,
        area: Range<u16>,
        empty_text: Option<&str>,
        paint: impl FnOnce(&mut Frame, Range<u16>, &[PickerRow<Id>], Option<usize>),
    ) {
        // A spinner repaint doesn't revoke an already visible choice. Row
        // replacement, navigation and resize invalidate it at the source.
        let (w, h) = frame.size();
        let area = area.start..area.end.min(h);
        if area.is_empty() || w.saturating_sub(x) <= 2 {
            self.choice.invalidate();
            return;
        }
        if self.rows.is_empty() {
            self.choice.invalidate();
            return paint_list(frame, area, x, &[], empty_text);
        }
        // Standalone callers can paint without measuring a page first.
        let limit = area.len().min(Self::MAX_VISIBLE);
        if self.limit != limit {
            self.reveal(limit);
        }
        let range = self.window.range(self.rows.len(), limit);
        let selected = self.selected();
        paint(
            frame,
            area,
            &self.rows[range.clone()],
            selected.map(|_| self.index - range.start),
        );
        if let Some(row) = selected.filter(|_| range.contains(&self.index)) {
            self.choice.stage(frame, row.clone());
        } else {
            self.choice.invalidate();
        }
    }

    pub fn acknowledge<W: Write>(&mut self, out: &ShadowDiff<W>) {
        self.choice.acknowledge(out);
    }

    pub fn confirmation_id(&mut self) -> u64 {
        self.choice.confirmation_id()
    }

    pub fn invalidate_paint(&mut self) {
        self.choice.invalidate();
    }
}
