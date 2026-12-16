use pulldown_cmark::Alignment;

use crate::display::width;

use super::{Row, Rows};
use crate::view::style::{BOLD, BORDER, DIM};

pub(super) struct Table {
    pub at: usize,
    align: Vec<Alignment>,
    rows: Vec<(usize, Vec<String>)>,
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
            cells.push(String::new());
        }
    }

    pub fn add(&mut self, text: &str) {
        if let Some((_, cells)) = self.rows.last_mut()
            && let Some(cell) = cells.last_mut()
        {
            cell.push_str(text);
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
            for (i, (at, cells)) in self.rows.into_iter().enumerate() {
                let style = if i == 0 { BOLD } else { Default::default() };
                let text = cells.join(" │ ");
                out.wrap(
                    &[crate::Span::new(text, style)],
                    |_, _| at,
                    (&empty, &empty),
                    w,
                    true,
                );
            }
            return;
        }
        let mut cols = vec![1; n];
        for (_, cells) in &self.rows {
            for (col, cell) in cols.iter_mut().zip(cells) {
                for line in cell.split('\n') {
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
            let style = if i == 0 { BOLD } else { Default::default() };
            let wrapped: Vec<_> = cells
                .iter()
                .zip(&cols)
                .map(|(cell, &col)| {
                    let mut cell_rows = Rows::default();
                    cell_rows.wrap(
                        &[crate::Span::new(cell.trim_matches([' ', '\t']), style)],
                        |_, _| at,
                        (&empty, &empty),
                        col as u16,
                        true,
                    );
                    cell_rows.rows
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                let mut row = Row::default();
                for (j, &col) in cols.iter().enumerate() {
                    if j != 0 {
                        row.push(sep, BORDER);
                    }
                    let text = wrapped
                        .get(j)
                        .and_then(|rows| rows.get(y))
                        .map(Row::text)
                        .unwrap_or_default();
                    let pad = col.saturating_sub(width(&text, col as u16));
                    let left = match self.align[j] {
                        Alignment::Right => pad,
                        Alignment::Center => pad / 2,
                        _ => 0,
                    };
                    row.push(&" ".repeat(left), style);
                    row.push(&text, style);
                    if j + 1 < n {
                        row.push(&" ".repeat(pad - left), style);
                    }
                }
                out.push(row, at);
            }
            if i == 0 {
                let bar = cols
                    .iter()
                    .map(|&col| "─".repeat(col))
                    .collect::<Vec<_>>()
                    .join(if gap == 3 { "─┼─" } else { "┼" });
                out.push(Row::plain(bar, DIM), at);
            }
        }
    }
}
