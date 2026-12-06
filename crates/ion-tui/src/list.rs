use std::ops::Range;

use crate::{
    Frame, Style,
    display::{clip, clip_left, width},
    view::style::{BRAND, DIM, SELECT},
};

#[derive(Default)]
pub(crate) struct Window {
    top: usize,
}

impl Window {
    pub(crate) fn reveal(&mut self, index: usize, len: usize, visible: usize) -> Range<usize> {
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

    pub(crate) fn range(&self, len: usize, visible: usize) -> Range<usize> {
        let top = self.top.min(len);
        top..top + visible.min(len - top)
    }
}

pub(crate) struct ListRow<'a> {
    pub label: &'a str,
    pub detail: Option<&'a str>,
    pub selected: bool,
    pub available: bool,
    pub active: bool,
    pub elide_left: bool,
}

pub(crate) fn paint_list(
    frame: &mut Frame,
    area: Range<u16>,
    x: u16,
    rows: &[ListRow<'_>],
    empty_text: Option<&str>,
) {
    paint_rows(frame, area, x, rows, empty_text, false);
}

pub(crate) fn paint_values(
    frame: &mut Frame,
    area: Range<u16>,
    x: u16,
    rows: &[ListRow<'_>],
    empty_text: Option<&str>,
) {
    paint_rows(frame, area, x, rows, empty_text, true);
}

fn paint_rows(
    frame: &mut Frame,
    area: Range<u16>,
    x: u16,
    rows: &[ListRow<'_>],
    empty_text: Option<&str>,
    values: bool,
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
    let col = if values {
        (room >= 5).then(|| room - 3)
    } else {
        (w > 40 && rows.iter().any(|r| r.detail.is_some() || !r.available))
            .then(|| {
                let max = rows
                    .iter()
                    .map(|r| width(r.label, room) + 2 * usize::from(r.active))
                    .max()
                    .unwrap_or_default();
                (max + 2).clamp(10, usize::from(w) * 45 / 100) as u16
            })
            .filter(|&col| room.saturating_sub(col) >= 8)
    };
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
        let active = row.active && width(row.label, label_room) + 2 <= usize::from(label_room);
        let mut label = if row.elide_left {
            clip_left(row.label, label_room)
        } else {
            clip(row.label, label_room)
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
            frame.put_str(
                x + 2 + col,
                y,
                &clip(detail, room - col),
                if values { BRAND } else { DIM },
            );
        }
    }
}

#[cfg(test)]
mod tests;
