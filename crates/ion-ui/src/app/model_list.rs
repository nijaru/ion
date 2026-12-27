use std::{collections::BTreeMap, ops::Range};

use super::commands::{Choice, Menu, MenuKind};
use crate::{
    Frame, PickerRow, Style,
    display::{clip_left, clip_middle, content_width, margin, width},
    view::style::{BRAND, DIM, SELECT},
};

pub(super) type Facts = BTreeMap<String, crate::ModelFacts>;

#[derive(Default)]
pub(super) struct Models {
    pub facts: Facts,
    pub filter: Option<String>,
    pub navigated: bool,
    name: u16,
    provider: u16,
}

pub(super) fn elide_model(name: &str, max_width: u16) -> String {
    if width(name, max_width) <= usize::from(max_width) {
        return name.into();
    }
    if name
        .rsplit_once('/')
        .is_some_and(|(_, leaf)| width(leaf, max_width) < usize::from(max_width))
    {
        clip_left(name, max_width)
    } else {
        clip_middle(name, max_width)
    }
}

impl Models {
    pub fn conflict(&self, id: &str) -> bool {
        self.facts.get(id).is_some_and(|f| f.connection_conflict)
    }

    pub fn detail(&self, id: &str, explain_default: bool) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(facts) = self.facts.get(id) {
            if let Some(context) = facts.context {
                parts.push(format!("{} context", super::usage::count(context)));
            }
            if let Some(date) = &facts.released {
                parts.push(format!("Released {date}"));
            }
        }
        if explain_default {
            parts.push("Default model".into());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    // Measure the matching list, not a single page or the entire offline catalog.
    // Hidden providers shouldn't push columns apart, nor should scrolling move them.
    pub fn measure<'a>(&mut self, ids: impl Iterator<Item = &'a str>) {
        self.name = 0;
        self.provider = 0;
        for id in ids {
            let (provider, name) = id.split_once('/').unwrap_or(("", id));
            self.name = self.name.max(width(name, 40).min(40) as u16);
            self.provider = self.provider.max(width(provider, 24).min(24) as u16);
        }
    }

    pub fn measure_rows(&mut self, rows: &[PickerRow<Choice>]) {
        self.measure(rows.iter().filter_map(|row| match &row.id {
            Choice::Model(id) => Some(id.as_str()),
            _ => None,
        }));
    }

    pub fn paint(&self, frame: &mut Frame, y: u16, row: Entry<'_>) {
        let w = frame.size().0;
        let pad = margin(w);
        let (provider, name) = row.id.split_once('/').unwrap_or(("", row.id));
        let mark = row.mark;
        let prefix = 2 + width(mark, w) as u16;
        let room = content_width(w).saturating_sub(prefix);
        let gap = if room >= 42 { 3 } else { 1 };
        let note_gap = if room >= 42 { 2 } else { 1 };
        // A status belongs to the row, but its column belongs to the list.
        // Keep room for a compact badge without shifting providers on marked rows.
        let badge = if !mark.is_empty() && room >= 14 {
            note_gap + 1
        } else {
            0
        };
        let columns = room.saturating_sub(badge + gap);
        let provider_budget = (room * 2 / 5).max(4).max(columns.saturating_sub(self.name));
        let provider_width = self.provider.min(provider_budget).min(columns);
        let name_width = self.name.min(columns - provider_width);
        let x = pad + prefix;
        let meta = x + name_width + gap;
        let style = if !row.available {
            DIM
        } else if row.selected {
            SELECT
        } else {
            Style::default()
        };
        if row.selected {
            frame.put_str(pad, y, "›", BRAND);
        }
        frame.put_str(pad + 2, y, mark, if row.current { BRAND } else { DIM });
        let label = elide_model(name, name_width);
        frame.put_str(x, y, &label, style);
        frame.put_str(meta, y, &clip_middle(provider, provider_width), DIM);
        let end = meta + provider_width;
        let tail = w.saturating_sub(pad + end + note_gap);
        let note = if width(row.note, w) <= usize::from(tail) {
            row.note
        } else {
            row.short_note
        };
        if !note.is_empty() && width(note, w) <= usize::from(tail) {
            frame.put_str(end + note_gap, y, note, DIM);
        }
    }
}

pub(super) struct Entry<'a> {
    pub id: &'a str,
    pub mark: &'a str,
    pub note: &'a str,
    pub short_note: &'a str,
    pub selected: bool,
    pub current: bool,
    pub available: bool,
}

pub(super) fn paint(frame: &mut Frame, menu: &mut Menu, list: Range<u16>) {
    let pad = margin(frame.size().0);
    let empty = menu.empty_text();
    menu.picker.paint_with(
        frame,
        pad,
        list,
        Some(empty),
        |frame, area, rows, selected| {
            for (i, (y, row)) in area.zip(rows).enumerate() {
                let Choice::Model(id) = &row.id else { continue };
                let current = menu.active.as_ref() == Some(&row.id);
                let default = menu.default_model.as_ref() == Some(&row.id);
                let mark = if menu.kind == MenuKind::Scoped {
                    &row.label
                } else if let Some(scope) = &menu.scoped_rows {
                    match (current, scope.iter().any(|r| r.id == row.id)) {
                        (true, true) => "✓♥ ",
                        (true, false) => "✓  ",
                        (false, true) => " ♥ ",
                        (false, false) => "   ",
                    }
                } else if current {
                    "✓ "
                } else {
                    "  "
                };
                let (note, short_note) = if !row.available {
                    if menu.models.conflict(id) {
                        ("conflict", "!")
                    } else {
                        ("unavailable", "!")
                    }
                } else if default {
                    ("★ default", "★")
                } else {
                    ("", "")
                };
                menu.models.paint(
                    frame,
                    y,
                    Entry {
                        id,
                        mark,
                        note,
                        short_note,
                        selected: selected == Some(i),
                        current,
                        available: row.available,
                    },
                );
            }
        },
    );
}
