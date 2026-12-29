use std::{collections::BTreeMap, ops::Range};

use super::commands::{Choice, Menu, MenuScreen};
use crate::{
    Frame, PickerRow, Style,
    display::{clip_left, clip_middle, margin, width},
    view::style::{BRAND, DIM, SELECT},
};

pub(super) type Facts = BTreeMap<String, crate::ModelFacts>;

#[derive(Default)]
pub(super) struct Models {
    pub facts: Facts,
    pub agents: std::collections::BTreeSet<String>,
    pub agent_owners: BTreeMap<String, String>,
    name: u16,
    provider: u16,
    context: u16,
    acp: bool,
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
    pub fn peer<'a>(&self, id: &'a str) -> Option<&'a str> {
        id.split_once('/')
            .map(|(p, _)| p)
            .filter(|p| self.agents.contains(*p))
    }

    pub fn peer_owner(&self, id: &str) -> Option<&str> {
        self.peer(id)
            .and_then(|p| self.agent_owners.get(p).map(String::as_str))
    }

    // Preserve favorites and break search ties in the active owner's favor.
    pub fn prioritize(&self, rows: &mut [PickerRow<Choice>], owner: Option<&str>) {
        if !self.agents.is_empty() {
            rows.sort_by_key(|r| match &r.id {
                Choice::Model(id) => self.peer(id) != owner,
                _ => false,
            });
        }
    }

    pub fn conflict(&self, id: &str) -> bool {
        self.facts.get(id).is_some_and(|f| f.connection_conflict)
    }

    pub fn detail(&self, id: &str, explain_default: bool) -> Option<String> {
        let mut parts = Vec::new();
        if self.peer(id).is_some() {
            parts.push("External ACP agent · peer tools".into());
        }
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
        self.context = 0;
        self.acp = false;
        for id in ids {
            self.acp |= self.peer(id).is_some();
            if let Some(n) = self.facts.get(id).and_then(|f| f.context) {
                self.context = self.context.max(super::usage::count(n).len() as u16);
            }
            let (provider, name) = id.split_once('/').unwrap_or(("", id));
            self.name = self
                .name
                .max(width(name, u16::MAX).min(usize::from(u16::MAX)) as u16);
            self.provider = self.provider.max(width(provider, 24).min(24) as u16);
        }
    }

    pub fn measure_rows(&mut self, rows: &[PickerRow<Choice>]) {
        self.measure(rows.iter().filter_map(|row| match &row.id {
            Choice::Model(id) => Some(id.as_str()),
            _ => None,
        }));
    }

    fn columns(&self, room: u16) -> Columns {
        let gap = if room >= 42 { 3 } else { 1 };
        let note_gap = if room >= 42 { 2 } else { 1 };
        // Budget for the whole filtered list, including peers and unknown contexts.
        // On very small screens preserve the route identity ahead of metadata.
        let mut columns = room.saturating_sub(gap);
        let acp = self.acp && columns >= 8 + note_gap + 3;
        if acp {
            columns -= note_gap + 3;
        }
        let context = self.context > 0
            && columns >= self.name.min(8) + self.provider.min(5) + note_gap + self.context;
        if context {
            columns -= note_gap + self.context;
        }
        // Five cells keep both ends of a clipped model; three identify a provider.
        let provider_budget = columns
            .saturating_mul(2)
            .div_ceil(5)
            .min(columns.saturating_sub(5))
            .max(3)
            .max(columns.saturating_sub(self.name));
        let provider_width = self.provider.min(provider_budget).min(columns);
        let name_width = self.name.min(columns - provider_width);
        Columns {
            name_width,
            provider_width,
            gap,
            note_gap,
            context,
            acp,
        }
    }

    pub fn paint(&self, frame: &mut Frame, y: u16, row: Entry<'_>) {
        let w = frame.size().0;
        let pad = margin(w);
        let (provider, name) = row.id.split_once('/').unwrap_or(("", row.id));
        let status_x = pad + 2 + width(row.mark, w) as u16;
        let x = status_x + width(row.status, w) as u16;
        let Columns {
            name_width,
            provider_width,
            gap,
            note_gap,
            context,
            acp,
        } = self.columns(w.saturating_sub(pad + x));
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
        frame.put_str(pad + 2, y, row.mark, if row.current { BRAND } else { DIM });
        frame.put_str(status_x, y, row.status, DIM);
        let label = elide_model(name, name_width);
        frame.put_str(x, y, &label, style);
        frame.put_str(meta, y, &clip_middle(provider, provider_width), DIM);
        let mut note_x = meta + provider_width + note_gap;
        if context {
            let right = note_x + self.context;
            if let Some(n) = self.facts.get(row.id).and_then(|f| f.context) {
                let text = super::usage::count(n);
                frame.put_str(right - text.len() as u16, y, &text, DIM);
            }
            note_x = right + note_gap;
        }
        if acp && self.peer(row.id).is_some() {
            frame.put_str(note_x, y, "ACP", DIM);
            note_x += 3 + note_gap;
        }
        if row.available {
            return;
        }
        let note = if self.conflict(row.id) {
            "conflict"
        } else {
            "unavailable"
        };
        if note.len() <= usize::from(w.saturating_sub(pad + note_x)) {
            frame.put_str(note_x, y, note, DIM);
        }
    }
}

struct Columns {
    name_width: u16,
    provider_width: u16,
    gap: u16,
    note_gap: u16,
    context: bool,
    acp: bool,
}

impl Menu {
    /// Detail and row start after the same cursor gutter. Only the row also
    /// reserves space for the active/default badges or numbered scope mark.
    pub(super) fn elided_model(&self, room: u16) -> Option<&str> {
        let models = self.screen.model_list()?;
        let row = self.picker.selected()?;
        let Choice::Model(id) = &row.id else {
            return None;
        };
        let mark = if matches!(self.screen, MenuScreen::Scoped(_)) {
            width(&row.label, room) as u16
        } else {
            3
        };
        let columns = models.columns(room.saturating_sub(mark));
        let (provider, name) = id.split_once('/').unwrap_or(("", id));
        (width(name, room) > usize::from(columns.name_width)
            || width(provider, room) > usize::from(columns.provider_width))
        .then_some(id)
    }
}

pub(super) struct Entry<'a> {
    pub id: &'a str,
    pub mark: &'a str,
    pub status: &'a str,
    pub selected: bool,
    pub current: bool,
    pub available: bool,
}

pub(super) fn paint(frame: &mut Frame, menu: &mut Menu, list: Range<u16>, ready: bool) {
    let pad = margin(frame.size().0);
    let empty = menu.empty_text();
    let (models, default, promoted) = match &menu.screen {
        MenuScreen::Models(b) => (&b.models, b.default_model.as_ref(), Some(&b.promoted)),
        MenuScreen::Scoped(b) => (&b.models, None, None),
        _ => return,
    };
    menu.picker.paint_with(
        frame,
        pad,
        list,
        Some(empty),
        ready,
        |frame, area, rows, selected| {
            for (i, (y, row)) in area.zip(rows).enumerate() {
                let Choice::Model(id) = &row.id else { continue };
                let current = menu.active.as_ref() == Some(&row.id);
                let (mark, status) = if let Some(promoted) = promoted {
                    let status = if !row.available {
                        "! "
                    } else if default == Some(&row.id) {
                        "★ "
                    } else if promoted.contains(id) {
                        "• "
                    } else {
                        "  "
                    };
                    (if current { "✓" } else { " " }, status)
                } else {
                    (row.label.as_str(), "")
                };
                models.paint(
                    frame,
                    y,
                    Entry {
                        id,
                        mark,
                        status,
                        selected: selected == Some(i),
                        current,
                        available: row.available,
                    },
                );
            }
        },
    );
}
