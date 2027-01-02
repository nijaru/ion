use std::collections::VecDeque;

use ion_session::Item;
use ion_tui::screen::{PublicationUnit, geometry};

use super::{Detail, Preview, Row, Rows, prompt, render_item, tool};
use crate::view::{
    artifact::Artifacts,
    row::{Checkpoint, Position},
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Layout {
    width: u16,
    native: bool,
}

// Width-only callers (including Projector::compact) request physical rows.
impl From<u16> for Layout {
    fn from(width: u16) -> Self {
        Self {
            width,
            native: false,
        }
    }
}

impl From<(u16, u16)> for Layout {
    fn from(size: (u16, u16)) -> Self {
        let capped = geometry(size.0, size.1);
        Self {
            width: crate::display::content_width(capped.0),
            native: capped == size,
        }
    }
}

/// The first staged unit owns the restart position. Only an acknowledged
/// publication removes it. A cancelled write can change width any number
/// of times without changing which source is still owed to the terminal.
pub(crate) struct Compact {
    layout: Layout,
    blank: Option<Row>,
    pending: Pending,
}

enum Pending {
    Prompt {
        start: prompt::Cursor,
        end: prompt::Cursor,
        row: Option<prompt::Publication>,
    },
    Blocks {
        detail: Detail,
        // Pin the chosen evidence for the lifetime of this publication. A
        // later artifact cache fill or eviction must not move its boundaries.
        previews: Vec<Option<Preview>>,
        staged: VecDeque<(Row, Position)>,
    },
}

impl Compact {
    pub(crate) fn new(
        item: &Item,
        layout: impl Into<Layout>,
        lead: bool,
        detail: Detail,
        preview: Option<&Preview>,
    ) -> Self {
        Self::stage(
            std::slice::from_ref(item),
            layout.into(),
            lead,
            detail,
            vec![preview.cloned()],
        )
    }

    pub(crate) fn batch(
        items: &[Item],
        layout: impl Into<Layout>,
        lead: bool,
        diffs: bool,
        artifacts: &Artifacts,
    ) -> Self {
        let detail = Detail::Single { diffs };
        let previews = items
            .iter()
            .map(|item| {
                let req = detail.request(item)?;
                artifacts.get(&req.item).cloned()
            })
            .collect();
        Self::stage(items, layout.into(), lead, detail, previews)
    }

    fn stage(
        items: &[Item],
        layout: Layout,
        lead: bool,
        detail: Detail,
        previews: Vec<Option<Preview>>,
    ) -> Self {
        let mut out = Rows::recording(Checkpoint::default(), layout.native);
        let pending = if let Some(start) = render(&mut out, items, layout.width, detail, &previews)
        {
            let mut end = start.clone();
            let row = end.publication(&items[0], layout.native);
            Pending::Prompt { start, end, row }
        } else {
            Pending::Blocks {
                detail,
                previews,
                staged: staged(out),
            }
        };
        let mut this = Self {
            layout,
            blank: None,
            pending,
        };
        if lead && !this.done() {
            this.blank = Some(Row::default());
        }
        this
    }

    pub(crate) fn resize(&mut self, items: &[Item], layout: impl Into<Layout>) {
        let layout = layout.into();
        if self.layout == layout {
            return;
        }
        self.layout = layout;
        let w = layout.width;
        match &mut self.pending {
            Pending::Prompt { start, end, row } => {
                start.resize(w);
                end.clone_from(start);
                *row = end.publication(&items[0], layout.native);
            }
            Pending::Blocks {
                detail,
                previews,
                staged: rows,
            } => {
                let Some((_, cursor)) = rows.front() else {
                    return;
                };
                let mut out = Rows::recording(cursor.start.clone(), layout.native);
                render(&mut out, items, w, *detail, previews);
                *rows = staged(out);
            }
        }
    }

    pub(crate) fn unit(&self) -> Option<PublicationUnit<'_>> {
        if let Some(blank) = &self.blank {
            return Some(PublicationUnit::Fixed(&blank.spans));
        }
        match &self.pending {
            Pending::Prompt { row, .. } => match row.as_ref()? {
                prompt::Publication::Native(lines) => Some(PublicationUnit::Prompt(lines)),
                prompt::Publication::Fixed(row) => Some(PublicationUnit::Fixed(&row.spans)),
            },
            Pending::Blocks { staged, .. } => {
                let (row, position) = staged.front()?;
                Some(if position.prose {
                    PublicationUnit::Prose(&row.spans)
                } else {
                    PublicationUnit::Fixed(&row.spans)
                })
            }
        }
    }

    pub(crate) fn row(&self) -> Option<&Row> {
        self.blank.as_ref().or_else(|| match &self.pending {
            Pending::Prompt { row, .. } => match row.as_ref()? {
                prompt::Publication::Fixed(row) => Some(row),
                prompt::Publication::Native(_) => None,
            },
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
                *row = end.publication(item, self.layout.native);
            }
            Pending::Blocks { staged, .. } => {
                staged.pop_front();
            }
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.unit().is_none()
    }
}

fn staged(out: Rows) -> VecDeque<(Row, Position)> {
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
    let mut order = tool::BranchOrder::default();
    for i in 0..items.len() {
        let source = order.source(items, i);
        let (item, preview) = (&items[source], &previews[source]);
        let branch = Detail::Branch {
            last: i + 1 == items.len(),
            diffs,
        };
        tool::render_into(out, &item.kind, w, branch, preview.as_ref(), usize::MAX);
    }
    None
}
