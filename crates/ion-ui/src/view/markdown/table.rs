use pulldown_cmark::Alignment;

use crate::display::width;

use super::{Row, Rows, Style};
use crate::view::{
    row::{CellRun, Checkpoint, layout_rails},
    style::BORDER,
};

pub(super) struct Table {
    pub at: usize,
    align: Vec<Alignment>,
    rows: Vec<(usize, Vec<Row>)>,
}

impl Table {
    pub fn new(at: usize, align: Vec<Alignment>) -> Self {
        Self {
            at,
            align,
            rows: Vec::new(),
        }
    }

    pub fn row(&mut self, at: usize) {
        self.rows.push((at, Vec::new()));
    }

    pub fn cell(&mut self) {
        if let Some((_, cells)) = self.rows.last_mut() {
            cells.push(Row::default());
        }
    }

    pub fn add(&mut self, text: &str, mut style: Style) {
        style.bold |= self.rows.len() == 1;
        if let Some((_, cells)) = self.rows.last_mut()
            && let Some(cell) = cells.last_mut()
        {
            cell.push(text, style);
        }
    }

    pub fn render(self, out: &mut Rows, w: u16, (first, next): (Row, Row)) {
        let n = self.align.len();
        let (w, prefixed) = layout_rails((&first, &next), w);
        let sep = if 4 * n <= usize::from(w) + 3 {
            " │ "
        } else {
            "│"
        };
        let gap = sep.chars().count();
        let room = usize::from(w).saturating_sub(n.saturating_sub(1) * gap);
        let empty = Row::default();
        // At less than one cell per column, stack the same cell sources.
        // Never flatten them with separators: a later width can fit columns again.
        let stacked = room < n;
        let mut cols = vec![1; n];
        for (_, cells) in &self.rows {
            for (col, cell) in cols.iter_mut().zip(cells) {
                for line in cell.text().split('\n') {
                    *col = (*col).max(width(line, w).min(room));
                }
            }
        }
        if stacked {
            cols.fill(usize::from(w));
        } else if cols.iter().sum::<usize>() > room {
            let mut lo = 1;
            let mut hi = room;
            while lo < hi {
                let cap = (lo + hi).div_ceil(2);
                if cols.iter().map(|&n| n.min(cap)).sum::<usize>() <= room {
                    lo = cap;
                } else {
                    hi = cap - 1;
                }
            }
            let mut extra = room - cols.iter().map(|&n| n.min(lo)).sum::<usize>();
            for col in &mut cols {
                if *col > lo {
                    *col = lo + usize::from(extra > 0);
                    extra = extra.saturating_sub(1);
                }
            }
        }
        for (i, (at, cells)) in self.rows.into_iter().enumerate() {
            let mut cursor = out.begin_block();
            if out.published(cursor.block) && i != 0 {
                continue;
            }
            // A resumed header may already have published the list marker.
            let mut marker = i == 0
                && cursor.byte == 0
                && cursor.column.unwrap_or(0) == 0
                && cursor.cells.iter().all(|cell| *cell == Some(0));
            let wrapped: Vec<_> = cells
                .into_iter()
                .zip(&cols)
                .enumerate()
                .map(|(j, (mut cell, &col))| {
                    let offset = match cursor.column {
                        Some(active) if j < active => None,
                        Some(active) if j == active => Some(cursor.byte),
                        _ => cursor.cells.get(j).copied().unwrap_or(Some(0)),
                    };
                    let Some(byte) = offset else {
                        return Rows::default();
                    };
                    if let Some(first) = cell.spans.first_mut() {
                        let start =
                            first.text.len() - first.text.trim_start_matches([' ', '\t']).len();
                        first.text.drain(..start);
                    }
                    if let Some(last) = cell.spans.last_mut() {
                        last.text
                            .truncate(last.text.trim_end_matches([' ', '\t']).len());
                    }
                    let mut cell_rows = if out.trace.is_some() {
                        Rows::recording(
                            Checkpoint {
                                byte,
                                ..Checkpoint::default()
                            },
                            false,
                        )
                    } else {
                        Rows::default()
                    };
                    cell_rows.wrap(&cell.spans, |_, _| at, (&empty, &empty), col as u16, true);
                    cell_rows
                })
                .collect();
            let position =
                |cell: &Rows, y: usize| cell.trace.as_ref()?.positions.get(y).map(|p| p.start.byte);
            if stacked {
                for (j, cell) in wrapped.iter().enumerate() {
                    for (y, row) in cell.rows.iter().enumerate() {
                        if out.trace.is_some() {
                            cursor.column = Some(j);
                            cursor.byte = position(cell, y).unwrap_or_default();
                        }
                        let mut line = prefixed(std::mem::take(&mut marker));
                        line.wrap = row.wrap;
                        line.continuation.gap = row.continuation.gap;
                        line.spans.extend_from_slice(&row.spans);
                        out.emit(line, at, cursor.clone());
                    }
                }
                if i == 0 {
                    out.begin_block();
                }
                continue;
            }
            let height = wrapped
                .iter()
                .map(|cell| cell.rows.len())
                .max()
                .unwrap_or(1);
            for y in 0..height {
                if out.trace.is_some() {
                    cursor.column = None;
                    cursor.cells = wrapped.iter().map(|cell| position(cell, y)).collect();
                }
                let mut row = prefixed(std::mem::take(&mut marker));
                let mut runs = Vec::new();
                let mut offset = row.prefix;
                for (j, &col) in cols.iter().enumerate() {
                    if j != 0 {
                        row.push(sep, BORDER);
                        offset += sep.len();
                    }
                    let cell = wrapped
                        .get(j)
                        .and_then(|cell| cell.rows.get(y))
                        .unwrap_or(&empty);
                    let text = cell.text();
                    let pad = col.saturating_sub(width(&text, col as u16));
                    let left = match self.align[j] {
                        Alignment::Right => pad,
                        Alignment::Center => pad / 2,
                        _ => 0,
                    };
                    if height > 1 {
                        let start = offset + left;
                        runs.push(CellRun {
                            bytes: start..start + text.len(),
                            wrap: cell.wrap,
                        });
                        offset += pad + text.len();
                    }
                    row.push(&" ".repeat(left), Style::default());
                    for span in &cell.spans {
                        row.push(&span.text, span.style);
                    }
                    if j + 1 < n {
                        row.push(&" ".repeat(pad - left), Style::default());
                    }
                }
                row.cells = runs.into_boxed_slice();
                out.emit(row, at, cursor.clone());
            }
            if i == 0 {
                let bar = cols
                    .iter()
                    .map(|&col| "─".repeat(col))
                    .collect::<Vec<_>>()
                    .join(if gap == 3 { "─┼─" } else { "┼" });
                let mut row = prefixed(false);
                row.push(&bar, BORDER);
                out.push(row, at);
            }
        }
    }
}
