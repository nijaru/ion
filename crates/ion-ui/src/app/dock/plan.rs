use super::{Body, BottomDock, MenuKind, Range, shortcuts};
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
        // Never spend the last warning or selected-choice row on chrome.
        let warning = u16::from(menu.warning.is_some() || has_status);
        let request = u16::from(menu.request.len() > 0);
        let framed = h >= 4 && y > reserve + 1 + warning + request;
        let room = y.saturating_sub(reserve + 1 + u16::from(framed));
        let filter = menu.filterable() && room > warning + request;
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
        let detail_room = w.saturating_sub(2);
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
        let bottom = (framed && room > description_rows + request).then(|| take(&mut y, 1).start);
        let description = take(&mut y, description_rows);
        let cap = y - u16::from(framed) - u16::from(filter);
        let detail_lines = detail_lines(menu, detail_room.max(1));
        let available = cap.saturating_sub(reserve).max(1);
        // Anchor the filter to the unfiltered catalog, not today's match count.
        // A shorter shortcut legend gives its rows back to the list above it.
        let catalog = match menu.kind {
            MenuKind::Model => menu.browse_len,
            _ => menu.all_rows.len(),
        };
        let extra = if matches!(menu.kind, MenuKind::Help | MenuKind::SessionInfo) {
            MAX_DETAIL - 1
        } else {
            0
        };
        let spare = if filter && menu.request.len() == 0 {
            shortcuts::line_limit(menu.kind, w, h).saturating_sub(h - self.end)
        } else {
            0
        };
        let choices =
            (catalog.max(menu.picker.len()).max(1) + extra).min(usize::from(available)) as u16;
        let reserve_context = u16::from(menu.request.len() > 0 && available > 1);
        // Keep model search compact even with a large catalog. Don't pad a short
        // list with unused shortcut rows.
        let rows = match menu.kind {
            MenuKind::Model | MenuKind::Scoped | MenuKind::ModelProvider => choices.min(12),
            _ => choices + spare,
        }
        .min(available - reserve_context);
        // Separators are optional. Never trade a choice for whitespace.
        let gaps = if menu.kind == MenuKind::Settings {
            available - rows
        } else {
            0
        };
        y -= u16::from(gaps >= 1);
        let list = take(&mut y, rows);
        y -= u16::from(gaps >= 2);
        let filter = filter.then(|| take(&mut y, 1).start);
        y -= u16::from(gaps >= 3);
        let context = take(
            &mut y,
            menu.request.len().min(usize::from(available - rows)) as u16,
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

    pub fn draft(
        self,
        rows: usize,
        suggestions: usize,
        active: bool,
        notices: u16,
        compact: bool,
    ) -> BottomDock {
        let Self {
            width: w,
            height: h,
            end: mut y,
            reserve,
        } = self;
        // Protect the caret, warnings and selected completion before rules,
        // extra draft context, more suggestions or queue previews.
        let phone = w <= crate::app::footer::PHONE;
        let selected = u16::from(phone && suggestions != 0 && w > 2);
        let required = reserve + notices + selected + 1;
        let framed = !compact && h >= 4 && y >= 3 && (!phone || y >= required + 2);
        let keep = reserve + u16::from(active && (!phone || y > required + 2 * u16::from(framed)));
        let rule = u16::from(framed);
        let body = y - 2 * rule;
        let draft = body.saturating_sub(keep + notices + selected);
        let max = (h.saturating_mul(3) / 10)
            .max(5)
            .min(if draft > 2 { draft - rule } else { draft })
            .max(1);
        let n = rows.min(usize::from(if compact { max.min(2) } else { max })) as u16;
        let room = body - n;
        // Removing the rules and gap buys reflow room, not more completions.
        let gap = u16::from(
            (framed || compact) && active && (!phone || room > keep + notices + selected),
        );
        let cap = if w > 2 {
            room.saturating_sub(keep + gap + notices + 2 * u16::from(compact))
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

const MAX_DETAIL: usize = 4;

fn detail_lines(menu: &Menu, w: u16) -> usize {
    if matches!(menu.kind, MenuKind::Help | MenuKind::SessionInfo)
        && let Some(row) = menu.picker.selected()
    {
        return crate::view::flow(&row.label, w).take(MAX_DETAIL).count();
    }
    1
}
