use super::{Choice, MenuKind, Row, clip, width};
use crate::{
    app::commands::Menu,
    view::style::{BOLD, DIM},
};

// Prefer one line. On phones, wrap whole actions rather than clipping the
// action or hiding the way out. A short terminal needs the rows for choices.
pub(super) fn rows(menu: &Menu, w: u16, h: u16) -> Vec<Row> {
    let selected = menu.picker.selected();
    let filtered = !menu.query.is_empty();
    let exit = if filtered && menu.kind == MenuKind::Settings {
        "Esc clear"
    } else if menu.parent.is_some() {
        "Esc back"
    } else {
        "Esc close"
    };
    let scope = match (menu.scoped_rows.is_some(), menu.show_all_models) {
        (false, _) => "",
        (true, true) => "Tab selected",
        (true, false) => "Tab all",
    };
    let choice = selected.filter(|row| row.available).map(|row| &row.id);
    let clear = if filtered { "Ctrl+U clear" } else { "" };
    let actions: &[&str] = match menu.kind {
        MenuKind::Settings if selected.is_none() => &[exit],
        MenuKind::Settings if selected.is_some_and(|r| !r.available) => {
            &["↑↓ move", "Locked", exit]
        }
        MenuKind::Settings => &["↑↓ move", "← off", "→ on", "Enter toggle", exit],
        MenuKind::Model => match selected.map(|r| r.available) {
            Some(true) => &[
                scope,
                "Enter select",
                "Ctrl+S save as default",
                "Ctrl+E edit list",
                "Ctrl+L providers",
                exit,
            ],
            Some(false) if w >= 48 => &[
                scope,
                "Unavailable: check /login or route configuration",
                "Ctrl+L providers",
                exit,
            ],
            Some(false) => &[scope, "Unavailable", "Ctrl+L providers", exit],
            None => &[scope, "Ctrl+E edit list", "Ctrl+L providers", exit],
        },
        MenuKind::Scoped => &[
            "Enter toggle",
            "Ctrl+A all",
            "Ctrl+X clear",
            "Ctrl+P provider",
            "Alt+↑↓ reorder",
            "Ctrl+S save",
            exit,
        ],
        MenuKind::Thinking => &["Enter select", "Ctrl+S save as default", exit],
        MenuKind::Manage => &["Enter choose", "Esc back"],
        MenuKind::Providers => match selected.map(|r| &r.id) {
            None => &[exit],
            Some(Choice::AddProvider) => &["Enter add", exit],
            _ => &["Enter manage", exit],
        },
        MenuKind::Sessions => {
            let (path, action) = match choice {
                Some(Choice::Session(_)) => ("Ctrl+P path", "Enter select"),
                Some(Choice::MoreSessions) => ("", "Enter load more"),
                _ => ("", clear),
            };
            &[
                "Ctrl+S sort",
                "Tab scope",
                "Ctrl+N named",
                path,
                action,
                exit,
            ]
        }
        MenuKind::Commands | MenuKind::Changes if choice.is_none() => &[clear, "Esc back"],
        MenuKind::Commands => &["Enter inspect", "Esc back"],
        MenuKind::Changes => &["Enter inspect", "Ctrl+R revise", "Esc back"],
        MenuKind::Prompts => match menu.picker.position() {
            None => &[clear, "Esc cancel"],
            Some((_, 1)) => &["Enter recall", "Esc cancel"],
            Some((i, n)) if i == n => &["↑ newer", "Enter recall", "Esc cancel"],
            _ => &["Ctrl+R older", "Enter recall", "Esc cancel"],
        },
        MenuKind::Help | MenuKind::SessionInfo => &["↑↓ navigate", "PgUp/PgDn scroll", exit],
        _ if selected.is_none() => &[exit],
        _ => &["↑↓ navigate", "Enter select", exit],
    };
    let compact: &[&str] = match menu.kind {
        MenuKind::Settings if selected.is_some_and(|r| r.available) => {
            &["↑↓ move", "Enter toggle", exit]
        }
        MenuKind::Model if selected.is_some_and(|r| r.available) => &[
            scope,
            "Enter",
            "Ctrl+S set default",
            "Ctrl+E edit list",
            "Ctrl+L providers",
            exit,
        ],
        MenuKind::Scoped => &["Enter toggle", "Ctrl+S save", "Esc"],
        MenuKind::Thinking => &["Enter", "Ctrl+S save", exit],
        MenuKind::Sessions if choice == Some(&Choice::MoreSessions) => &["Enter load more", "Esc"],
        MenuKind::Sessions if choice.is_none() && filtered => &[clear, "Tab scope", "Esc"],
        MenuKind::Sessions => &["Tab scope", "Ctrl+S sort", "Esc"],
        _ => actions,
    };
    let minimal: &[&str] = match menu.kind {
        MenuKind::Model if w >= 22 => &["Ctrl+L providers", "Esc"],
        MenuKind::Model => &["Ctrl+L", "Esc"],
        MenuKind::Scoped | MenuKind::Thinking => &["Ctrl+S", "Esc"],
        MenuKind::Settings if selected.is_some_and(|r| r.available) => &["Enter toggle", "Esc"],
        MenuKind::Sessions => &["Tab scope", "Esc"],
        _ => &["Esc"],
    };
    // A changing hint must not move the Settings filter or the focused row.
    let lines = if menu.kind == MenuKind::Settings {
        1
    } else {
        (h / 5).max(1)
    };
    for (fields, limit) in [
        (actions, 1),
        (compact, 1),
        (actions, lines),
        (compact, lines),
        (minimal, 1),
    ] {
        // Tighten spacing before dropping actions or wrapping the footer.
        if limit == 1
            && let Some(rows) = layout(fields, w, 1, "    ")
        {
            return rows;
        }
        if let Some(rows) = layout(fields, w, limit, "  ") {
            return rows;
        }
    }
    vec![Row::plain(clip("Esc", w), DIM)]
}

fn layout(fields: &[&str], w: u16, limit: u16, gap: &str) -> Option<Vec<Row>> {
    let mut rows = Vec::new();
    let mut row = Row::default();
    let mut used = 0;
    for &field in fields.iter().filter(|s| !s.is_empty()) {
        let n = width(field, w);
        if n > usize::from(w) {
            return None;
        }
        if used > 0 && used + gap.len() + n > usize::from(w) {
            rows.push(std::mem::take(&mut row));
            if rows.len() >= usize::from(limit) {
                return None;
            }
            used = 0;
        }
        if used > 0 {
            row.push(gap, DIM);
            used += gap.len();
        }
        let (key, label) = field.split_at(field.find(' ').unwrap_or(field.len()));
        row.push(key, BOLD);
        if !label.is_empty() {
            row.push(label, DIM);
        }
        used += n;
    }
    rows.push(row);
    Some(rows)
}
