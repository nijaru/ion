use super::{Body, BottomDock, Choice, MenuKind, Picker, Range};
use crate::app::commands::Menu;

// Input can arrive after a resize but before the next paint. Resolve the
// current page from the same constraints in both paths, without projecting
// transcript rows or formatting status messages.
pub(super) struct Space {
    pub width: u16,
    pub height: u16,
    pub end: u16,
    pub reserve: u16,
}

impl Space {
    pub fn picker(self, menu: &Menu, has_status: bool) -> BottomDock {
        let Self {
            width: w,
            height: h,
            end: mut y,
            reserve,
        } = self;
        let framed = h >= 4;
        let room = y.saturating_sub(reserve + 1 + u16::from(framed));
        let filter = menu.filterable() && room >= 1;
        let room = room.saturating_sub(u16::from(filter));
        let describe = (matches!(
            menu.kind,
            MenuKind::Settings | MenuKind::Sessions | MenuKind::Manage
        ) || (matches!(menu.kind, MenuKind::Model | MenuKind::Scoped)
            && (!menu.models.facts.is_empty() || (w < 36 && menu.default_model.is_some()))
            && room >= 4)
            || menu.detail.is_some()
            || menu.staged().is_some()
            || menu.warning.is_some()
            || has_status)
            && room > 0;
        let detail_room = crate::display::content_width(w).saturating_sub(2);
        let description_rows: u16 = if !describe {
            0
        } else if menu.warning.is_none()
            && !has_status
            && let Some(staged) = menu.staged()
            && room >= 5
        {
            (staged.lines(menu.kind, detail_room, 2).len() as u16)
                .min(room.saturating_sub(u16::from(framed)))
                .max(1)
        } else {
            1
        };
        let bottom = (framed && room > description_rows).then(|| take(&mut y, 1).start);
        let description = take(&mut y, description_rows);
        let cap = y - u16::from(framed) - u16::from(filter);
        let detail_lines = detail_lines(menu, w.saturating_sub(2).max(1));
        let extra = detail_lines.saturating_sub(1);
        let limit = Picker::<Choice>::MAX_VISIBLE;
        // Keep the filter, list origin and help stationary while typing.
        // Settings has a fixed catalog, even when the filter matches nothing.
        let count = match menu.kind {
            MenuKind::Settings => menu.all_rows.len(),
            MenuKind::Model => menu.browse_len.max(menu.picker.len()),
            _ => menu.picker.len(),
        };
        let n = (count + extra).clamp(1, limit) as u16;
        let available = cap.saturating_sub(reserve).max(1);
        // The list scrolls independently of its filter and help. Keep three
        // choices on short screens before spending rows on separators.
        let (help_gap, list_gap, title_gap) = if menu.kind == MenuKind::Settings {
            let gaps = available.saturating_sub(3);
            (gaps >= 1, gaps >= 2, gaps >= 3)
        } else {
            // Give the filter breathing room only after reserving a full page
            // and some transcript. Filtering must not change this decision.
            let spacious = filter && menu.request.len() == 0 && available >= limit as u16 + 6;
            (false, spacious, spacious)
        };
        let gaps = u16::from(help_gap) + u16::from(list_gap) + u16::from(title_gap);
        y -= u16::from(help_gap);
        let room = available - gaps;
        let reserve_context = u16::from(menu.request.len() > 0 && room > 1);
        let list = take(&mut y, n.min(room - reserve_context));
        y -= u16::from(list_gap);
        let filter = filter.then(|| take(&mut y, 1).start);
        y -= u16::from(title_gap);
        let context = take(
            &mut y,
            menu.request
                .len()
                .min(limit)
                .min(usize::from(room) - list.len()) as u16,
        );
        let top = framed.then(|| take(&mut y, 1).start);

        BottomDock {
            top,
            bottom,
            body: Body::Picker {
                context,
                filter,
                list,
                description,
                detail_lines,
            },
            remaining: y,
            keep: reserve,
        }
    }

    pub fn draft(self, rows: usize, suggestions: usize, active: bool) -> BottomDock {
        let Self {
            width: w,
            height: h,
            end: mut y,
            reserve,
        } = self;
        let framed = h >= 4;
        // Protect the active tool and an inline publication row before
        // allocating more editing context, suggestions or queue previews.
        let keep = reserve + u16::from(active);
        let gap = u16::from(framed && active);
        let rule = u16::from(framed);
        let body = y - 2 * rule;
        // Keep two lines of editing context on tiny idle terminals before
        // reserving a decorative gap. A running tool takes priority.
        let draft = body.saturating_sub(keep);
        let max = (h.saturating_mul(3) / 10)
            .max(5)
            .min(if draft > 2 { draft - rule } else { draft })
            .max(1);
        let n = rows.min(usize::from(max)) as u16;
        let room = y - n - 2 * rule;
        let cap = if w > 2 {
            room.saturating_sub(keep + gap)
        } else {
            0
        };
        let popup = take(&mut y, (suggestions as u16).min(cap));
        let bottom = framed.then(|| take(&mut y, 1).start);
        let input = take(&mut y, n);
        let top = framed.then(|| take(&mut y, 1).start);

        BottomDock {
            top,
            bottom,
            body: Body::Composer {
                input,
                popup,
                status_cap: y.saturating_sub(keep + gap).min(6),
            },
            remaining: y,
            keep,
        }
    }
}

fn take(y: &mut u16, n: u16) -> Range<u16> {
    let end = *y;
    *y -= n;
    *y..end
}

fn detail_lines(menu: &Menu, w: u16) -> usize {
    if matches!(menu.kind, MenuKind::Help | MenuKind::SessionInfo)
        && let Some(row) = menu.picker.selected()
    {
        return crate::view::flow(&row.label, w).take(4).count();
    }
    1
}
