use std::ops::Range;

use crate::{
    Frame, Style,
    display::{clip, clip_left, width},
    style::{BOLD, BRAND, DIM, SELECT},
};

/// Arrows wrap a focused list; paging stops at the ends. A temporarily
/// missing selection starts at the top without wrapping to the last row.
pub fn navigate(
    key: crate::Key,
    selected: Option<usize>,
    len: usize,
    page: usize,
) -> Option<usize> {
    use crate::Key;
    let last = len.checked_sub(1)?;
    let index = selected.unwrap_or(0).min(last);
    Some(match key {
        Key::Up if selected == Some(0) => last,
        Key::Up => index.saturating_sub(1),
        Key::Down if selected.is_none() || selected == Some(last) => 0,
        Key::Down => (index + 1).min(last),
        Key::PageUp => index.saturating_sub(page),
        Key::PageDown => index.saturating_add(page).min(last),
        _ => return None,
    })
}

#[derive(Clone, Copy, Default)]
pub struct Window {
    top: usize,
}

impl Window {
    pub fn reveal(&mut self, index: usize, len: usize, visible: usize) -> Range<usize> {
        if visible != 0 {
            let index = index.min(len.saturating_sub(1));
            self.top = self
                .top
                .clamp((index + 1).saturating_sub(visible), index)
                .min(len.saturating_sub(visible));
        } else {
            self.top = self.top.min(len);
        }
        self.range(len, visible)
    }

    pub fn range(&self, len: usize, visible: usize) -> Range<usize> {
        let top = self.top.min(len);
        top..top + visible.min(len - top)
    }
}

pub struct ListRow<'a> {
    pub label: &'a str,
    pub detail: Option<&'a str>,
    pub selected: bool,
    pub available: bool,
    pub active: bool,
    pub elide_left: bool,
}

pub struct SettingsRow<'a> {
    pub label: &'a str,
    pub value: SettingValue<'a>,
    pub selected: bool,
}

pub enum SettingValue<'a> {
    Text(&'a str),
    Custom { locked: bool },
    Toggle { on: bool, locked: bool },
}

pub fn paint_settings(
    frame: &mut Frame,
    area: Range<u16>,
    x: u16,
    rows: &[SettingsRow<'_>],
    columns: (u16, bool),
    empty_text: Option<&str>,
) {
    if rows.is_empty() {
        return paint_list(frame, area, x, &[], empty_text);
    }
    let w = frame.size().0;
    let room = w.saturating_sub(2 * x + 2);
    let (label, locked) = columns;
    // Reserve the brackets in both columns, so neither label moves when
    // the value changes. Keep the current value even on very narrow panes.
    let both = room >= if locked { 24 } else { 22 };
    let value_width = if both { 10 } else { 5 };
    let lock = if !locked {
        ""
    } else if room >= label + 1 + value_width + 8 {
        "  locked"
    } else {
        " *"
    };
    let state = value_width + lock.len() as u16;
    let show_state = room >= state + 5;
    let col = if show_state {
        (label + 3).min(room - state)
    } else {
        room + 1
    };
    for (y, row) in area.zip(rows) {
        if row.selected {
            frame.put_str(x, y, "›", BRAND);
        }
        let style = if row.selected {
            SELECT
        } else {
            Style::default()
        };
        frame.put_str(x + 2, y, &clip(row.label, col.saturating_sub(1)), style);
        if !show_state {
            continue;
        }
        let start = x + 2 + col;
        let locked = match row.value {
            SettingValue::Toggle { on, locked } => {
                if both {
                    frame.put_str(
                        start,
                        y,
                        if on { " off" } else { "[off]" },
                        if on { DIM } else { BOLD },
                    );
                    frame.put_str(
                        start + 6,
                        y,
                        if on { "[on]" } else { " on" },
                        if on { BOLD } else { DIM },
                    );
                } else {
                    frame.put_str(start, y, if on { "[on]" } else { "[off]" }, BOLD);
                }
                locked
            }
            SettingValue::Text(value) => {
                frame.put_str(start, y, &clip(value, room.saturating_sub(col)), BOLD);
                false
            }
            SettingValue::Custom { locked } => {
                frame.put_str(start, y, if both { "[custom]" } else { "[mix]" }, BOLD);
                locked
            }
        };
        if locked {
            frame.put_str(start + value_width, y, lock, DIM);
        }
    }
}

pub fn paint_list(
    frame: &mut Frame,
    area: Range<u16>,
    x: u16,
    rows: &[ListRow<'_>],
    empty_text: Option<&str>,
) {
    let w = frame.size().0.saturating_sub(x);
    let area = area.start..area.end.min(frame.size().1);
    let rows = &rows[..rows.len().min(area.len())];
    let room = w.saturating_sub(2);
    if room == 0 || area.is_empty() {
        return;
    }
    if rows.is_empty() {
        if let Some(msg) = empty_text {
            frame.put_str(x + 2, area.start, &clip(msg, room), DIM);
        }
        return;
    }
    let col = (w > 40 && rows.iter().any(|r| r.detail.is_some() || !r.available))
        .then(|| {
            let max = rows
                .iter()
                .map(|r| width(r.label, room) + 2 * usize::from(r.active))
                .max()
                .unwrap_or_default();
            (max + 2).clamp(10, usize::from(w) * 45 / 100) as u16
        })
        .filter(|&col| room.saturating_sub(col) >= 8);
    for (y, row) in area.zip(rows) {
        let style = match (row.available, row.selected) {
            (false, _) => DIM,
            (true, true) => SELECT,
            _ => Style::default(),
        };
        if row.selected {
            frame.put_str(x, y, "›", if row.available { BRAND } else { DIM });
        }
        let label_room = col.map_or(room, |col| col - 2);
        // Keep the active marker distinct from the cursor even on clipped rows.
        let active = row.active && label_room >= 4;
        let text_room = label_room - 2 * u16::from(active);
        let mut label = if row.elide_left {
            clip_left(row.label, text_room)
        } else {
            clip(row.label, text_room)
        };
        if active {
            label.push_str(" ✓");
        }
        frame.put_str_width(x + 2, y, &label, style, label_room);
        let detail = if row.available {
            row.detail
        } else {
            Some("· unavailable")
        };
        if let (Some(col), Some(detail)) = (col, detail) {
            frame.put_str(x + 2 + col, y, &clip(detail, room - col), DIM);
        }
    }
}

#[cfg(test)]
mod tests;
