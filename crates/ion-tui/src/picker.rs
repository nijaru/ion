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
    // Only progressive results can temporarily lose the focused row.
    missing: Option<Id>,
    index: Option<usize>,
    window: Window,
    limit: usize,
    choice: crate::screen::Presentation<usize>,
}

impl<Id: Eq + Clone> Default for Picker<Id> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            missing: None,
            index: None,
            window: Window::default(),
            limit: Self::MAX_VISIBLE,
            choice: Default::default(),
        }
    }
}

impl<Id: Eq + Clone> Picker<Id> {
    pub const MAX_VISIBLE: usize = 10;

    pub fn rows(&self) -> &[PickerRow<Id>] {
        &self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Start a new result set, falling back to the first row if the preference is absent.
    pub fn reset(&mut self, rows: Vec<PickerRow<Id>>, preferred: Option<&Id>) {
        let index = preferred.and_then(|id| rows.iter().position(|row| &row.id == id));
        self.rows = rows;
        self.focus(index.unwrap_or(0), None);
    }

    /// Chronological lists open at the newest matching entry.
    pub fn reset_last(&mut self, rows: Vec<PickerRow<Id>>) {
        self.rows = rows;
        self.focus(self.rows.len().saturating_sub(1), None);
    }

    /// Refresh progressive results. Never substitute a different choice while
    /// the focused identity is missing; it may reappear on the next page.
    pub fn replace(&mut self, rows: Vec<PickerRow<Id>>) {
        let anchor = self
            .missing
            .as_ref()
            .or_else(|| self.selected().map(|row| &row.id));
        let index = anchor.and_then(|id| rows.iter().position(|row| &row.id == id));
        let missing = anchor.filter(|_| index.is_none()).cloned();
        self.rows = rows;
        self.focus(index.unwrap_or(0), missing);
    }

    fn focus(&mut self, index: usize, missing: Option<Id>) {
        // Even the same index needs a fresh paint after the rows change.
        self.invalidate_paint();
        self.index = (missing.is_none() && index < self.rows.len()).then_some(index);
        self.missing = missing;
        self.window.reveal(index, self.rows.len(), self.limit);
    }

    /// Require an explicit choice before accepting Enter.
    pub fn clear_selection(&mut self) {
        self.invalidate_paint();
        self.index = None;
        self.missing = None;
    }

    pub fn selected(&self) -> Option<&PickerRow<Id>> {
        self.rows.get(self.index?)
    }

    pub fn position(&self) -> Option<(usize, usize)> {
        self.index.map(|i| (i + 1, self.rows.len()))
    }

    pub fn visible(&self) -> &[PickerRow<Id>] {
        &self.rows[self.window.range(self.rows.len(), self.limit)]
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let Some(last) = self.rows.len().checked_sub(1) else {
            return;
        };
        let i = self
            .index
            .unwrap_or(0)
            .saturating_add_signed(delta)
            .min(last);
        if Some(i) == self.index {
            return;
        }
        self.focus(i, None);
    }

    pub fn painted_selection(&self) -> Option<&PickerRow<Id>> {
        self.selected()
            .filter(|_| self.choice.visible() == self.index.as_ref())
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
            Key::Home => self.scroll_by(-isize::MAX),
            Key::End => self.scroll_by(isize::MAX),
            _ => {
                let selected = self.index;
                let index = crate::list::navigate(key, selected, self.len(), self.limit)?;
                if selected != Some(index) {
                    self.focus(index, None);
                }
            }
        }
        None
    }

    pub fn paint(&mut self, frame: &mut Frame, x: u16, y: u16) {
        self.paint_until(frame, x, y..frame.size().1, None, None);
    }

    pub fn reveal(&mut self, height: usize) -> &[PickerRow<Id>] {
        self.limit = height;
        let range = self
            .window
            .reveal(self.index.unwrap_or(0), self.rows.len(), self.limit);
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
        let selected = self.index.map(|i| i - range.start);
        paint(frame, area, &self.rows[range], selected);
        if let Some(index) = self.index {
            self.choice.stage(frame, index);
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

#[test]
fn reset_cannot_confirm_a_new_row_with_an_old_frame() -> std::io::Result<()> {
    let row = |id| PickerRow {
        id,
        label: format!("item {id}"),
        available: true,
    };
    let mut picker = Picker::default();
    let mut out = ShadowDiff::new(Vec::new());
    picker.reset(vec![row(1), row(2)], Some(&2));
    assert_eq!(picker.position(), Some((2, 2)));
    let mut frame = Frame::new(20, 2);
    picker.paint(&mut frame, 0, 0);
    out.paint(frame)?;
    picker.acknowledge(&out);
    assert_eq!(picker.key(Key::Enter), Some(2));

    let mut pending = Frame::new(20, 2);
    picker.paint(&mut pending, 0, 0);
    picker.reset(vec![row(1), row(3)], Some(&3));
    assert_eq!(picker.key(Key::Enter), None);
    out.paint(pending)?;
    picker.acknowledge(&out);
    assert_eq!(picker.key(Key::Enter), None);

    picker.reset(vec![row(4)], Some(&3));
    assert_eq!(picker.selected().map(|row| row.id), Some(4));
    assert_eq!(picker.key(Key::Enter), None);
    Ok(())
}
