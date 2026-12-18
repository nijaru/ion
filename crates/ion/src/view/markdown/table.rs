use pulldown_cmark::Alignment;

use crate::display::width;

use super::{Row, Rows, Style};
use crate::view::{row::CellRun, style::BORDER};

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

    pub fn render(self, out: &mut Rows, w: u16) {
        let n = self.align.len();
        let w = w.max(1);
        let sep = if 4 * n <= usize::from(w) + 3 {
            " │ "
        } else {
            "│"
        };
        let gap = sep.chars().count();
        let room = usize::from(w).saturating_sub(n.saturating_sub(1) * gap);
        let empty = Row::default();
        if room < n {
            for (at, cells) in self.rows {
                let mut line = Row::default();
                for (i, cell) in cells.into_iter().enumerate() {
                    if i != 0 {
                        line.push(" │ ", BORDER);
                    }
                    line.spans.extend(cell.spans);
                }
                out.wrap(&line.spans, |_, _| at, (&empty, &empty), w, true);
            }
            return;
        }
        let mut cols = vec![1; n];
        for (_, cells) in &self.rows {
            for (col, cell) in cols.iter_mut().zip(cells) {
                for line in cell.text().split('\n') {
                    *col = (*col).max(width(line, w).min(room));
                }
            }
        }
        if cols.iter().sum::<usize>() > room {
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
            let wrapped: Vec<_> = cells
                .into_iter()
                .zip(&cols)
                .map(|(mut cell, &col)| {
                    if let Some(first) = cell.spans.first_mut() {
                        let start =
                            first.text.len() - first.text.trim_start_matches([' ', '\t']).len();
                        first.text.drain(..start);
                    }
                    if let Some(last) = cell.spans.last_mut() {
                        last.text
                            .truncate(last.text.trim_end_matches([' ', '\t']).len());
                    }
                    let mut cell_rows = Rows::default();
                    cell_rows.wrap(&cell.spans, |_, _| at, (&empty, &empty), col as u16, true);
                    cell_rows.rows
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                let mut row = Row::default();
                let mut runs = Vec::new();
                let mut offset = 0;
                for (j, &col) in cols.iter().enumerate() {
                    if j != 0 {
                        row.push(sep, BORDER);
                        offset += sep.len();
                    }
                    let cell = wrapped
                        .get(j)
                        .and_then(|rows| rows.get(y))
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
                out.push(row, at);
            }
            if i == 0 {
                let bar = cols
                    .iter()
                    .map(|&col| "─".repeat(col))
                    .collect::<Vec<_>>()
                    .join(if gap == 3 { "─┼─" } else { "┼" });
                out.push(Row::plain(bar, BORDER), at);
            }
        }
    }
}
