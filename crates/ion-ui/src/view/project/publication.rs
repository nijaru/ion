use std::collections::VecDeque;

use ion_session::Item;

use super::{Detail, Preview, Row, Rows, prompt, render_item, tool};
use crate::view::{artifact::Artifacts, row::Checkpoint};

/// The first staged row owns the restart position. Only an acknowledged
/// publication removes it. A cancelled write can change width any number
/// of times without changing which source is still owed to the terminal.
pub(crate) struct Compact {
    width: u16,
    blank: Option<Row>,
    pending: Pending,
}

enum Pending {
    Prompt {
        start: prompt::Cursor,
        end: prompt::Cursor,
        row: Option<Row>,
    },
    Blocks {
        detail: Detail,
        // Pin the chosen evidence for the lifetime of this publication. A
        // later artifact cache fill or eviction must not move its boundaries.
        previews: Vec<Option<Preview>>,
        staged: VecDeque<(Row, Checkpoint)>,
    },
}

impl Compact {
    pub(crate) fn new(
        item: &Item,
        w: u16,
        lead: bool,
        detail: Detail,
        preview: Option<&Preview>,
    ) -> Self {
        Self::stage(
            std::slice::from_ref(item),
            w,
            lead,
            detail,
            vec![preview.cloned()],
        )
    }

    pub(crate) fn batch(
        items: &[Item],
        w: u16,
        lead: bool,
        diffs: bool,
        artifacts: &Artifacts,
    ) -> Self {
        let detail = Detail::Single { diffs };
        let previews = items
            .iter()
            .map(|item| {
                let req = detail.request(item)?;
                artifacts.get(&req.artifact.id).cloned()
            })
            .collect();
        Self::stage(items, w, lead, detail, previews)
    }

    fn stage(
        items: &[Item],
        width: u16,
        lead: bool,
        detail: Detail,
        previews: Vec<Option<Preview>>,
    ) -> Self {
        let mut out = Rows::recording(Checkpoint::default());
        let pending = if let Some(start) = render(&mut out, items, width, detail, &previews) {
            let mut end = start.clone();
            let row = end.next(&items[0]).map(prompt::Line::render);
            Pending::Prompt { start, end, row }
        } else {
            Pending::Blocks {
                detail,
                previews,
                staged: staged(out),
            }
        };
        let mut this = Self {
            width,
            blank: None,
            pending,
        };
        if lead && !this.done() {
            this.blank = Some(Row::default());
        }
        this
    }

    pub(crate) fn resize(&mut self, items: &[Item], w: u16) {
        if self.width == w {
            return;
        }
        self.width = w;
        match &mut self.pending {
            Pending::Prompt { start, end, row } => {
                start.resize(w);
                end.clone_from(start);
                *row = end.next(&items[0]).map(prompt::Line::render);
            }
            Pending::Blocks {
                detail,
                previews,
                staged: rows,
            } => {
                let Some((_, cursor)) = rows.front() else {
                    return;
                };
                let mut out = Rows::recording(cursor.clone());
                render(&mut out, items, w, *detail, previews);
                *rows = staged(out);
            }
        }
    }

    pub(crate) fn row(&self) -> Option<&Row> {
        self.blank.as_ref().or_else(|| match &self.pending {
            Pending::Prompt { row, .. } => row.as_ref(),
            Pending::Blocks { staged, .. } => staged.front().map(|(row, _)| row),
        })
    }

    #[cfg(test)]
    pub(crate) fn staged_len(&self) -> usize {
        usize::from(self.blank.is_some())
            + match &self.pending {
                Pending::Prompt { row, .. } => usize::from(row.is_some()),
                Pending::Blocks { staged, .. } => staged.len(),
            }
    }

    pub(crate) fn advance(&mut self, item: &Item) {
        if self.blank.take().is_some() {
            return;
        }
        match &mut self.pending {
            Pending::Prompt { start, end, row } => {
                start.clone_from(end);
                *row = end.next(item).map(prompt::Line::render);
            }
            Pending::Blocks { staged, .. } => {
                staged.pop_front();
            }
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.row().is_none()
    }
}

fn staged(out: Rows) -> VecDeque<(Row, Checkpoint)> {
    let Some(trace) = out.trace else {
        unreachable!("publication always records source checkpoints")
    };
    debug_assert_eq!(out.rows.len(), trace.positions.len());
    out.rows.into_iter().zip(trace.positions).collect()
}

fn render(
    out: &mut Rows,
    items: &[Item],
    w: u16,
    detail: Detail,
    previews: &[Option<Preview>],
) -> Option<prompt::Cursor> {
    if let [item] = items {
        return render_item(out, item, w, detail, false, previews[0].as_ref());
    }
    let Detail::Single { diffs } = detail else {
        unreachable!("only tools publish in groups")
    };
    out.push(tool::group_head(items, w, None), 0);
    for (i, (item, preview)) in items.iter().zip(previews).enumerate() {
        let branch = Detail::Branch {
            last: i + 1 == items.len(),
            diffs,
        };
        tool::render_into(out, &item.kind, w, branch, preview.as_ref(), usize::MAX);
    }
    None
}
