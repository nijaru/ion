use super::{Choice, MenuKind, Row, clip, width};
use crate::app::keys::*;
use crate::{
    app::commands::Menu,
    view::style::{BOLD, DIM},
};

pub(super) fn line_limit(kind: MenuKind, w: u16, h: u16) -> u16 {
    let limit = (h / 5).max(1);
    match kind {
        MenuKind::Settings => 1,
        MenuKind::Model | MenuKind::Scoped | MenuKind::Sessions => match w {
            0..36 => limit,
            36..72 => limit.min(3),
            _ => limit.min(2),
        },
        MenuKind::Thinking if w >= 44 => limit.min(2),
        MenuKind::Prompts if w >= 38 => 1,
        _ if w >= 44 => 1,
        _ => limit.min(3),
    }
}

// Prefer one line. On phones, wrap whole actions rather than clipping the
// action or hiding the way out. A short terminal needs the rows for choices.
pub(super) fn rows(menu: &Menu, w: u16, h: u16, meta: crate::ModelMeta) -> Vec<Row> {
    let hint = |key, verb: &str| match key {
        crate::Key::Left => format!("← {verb}"),
        crate::Key::Right => format!("→ {verb}"),
        _ => format!("{} {verb}", label(key)),
    };
    let esc: &str = &label(BACK);

    let path_hint: &str = &hint(PATH, "path");
    let selected = menu.picker.selected();
    let filtered = !menu.query.is_empty();
    let exit: &str = if filtered && menu.kind == MenuKind::Settings {
        &hint(BACK, "clear")
    } else if menu.parent.is_some() {
        &hint(BACK, "back")
    } else {
        &hint(BACK, "close")
    };
    let provider_filter: &str = &hint(SCOPE, "provider");
    let provider_back = || format!("{}/{}/{} back", label(PROVIDER), label(SCOPE), esc);
    let reorder = || format!("{}/{} reorder", label(MOVE_UP), label(MOVE_DOWN));
    let mut move_favorite = String::new();
    let favorite: &str = match selected.map(|r| &r.id) {
        Some(Choice::Model(id)) => match menu.favorite_list(id) {
            Some(list) if list.contains(id) => {
                if list.len() > 1
                    && (menu.favorite_neighbor(list, true).is_some()
                        || menu.favorite_neighbor(list, false).is_some())
                {
                    move_favorite = reorder();
                }
                &hint(FAVORITE, "unfavorite")
            }
            Some(_) => &hint(FAVORITE, "favorite"),
            None => "",
        },
        _ => "",
    };
    let conflict =
        matches!(selected.map(|r| &r.id), Some(Choice::Model(id)) if menu.models.conflict(id));
    let choice = selected.filter(|row| row.available).map(|row| &row.id);
    let verb = match choice {
        _ if menu.kind == MenuKind::ControlInput => "send",
        Some(Choice::Pick(pick)) => pick.enter_label(),
        Some(Choice::Session(_)) if choice == menu.active.as_ref() => "return",
        Some(Choice::Session(_)) => "resume",
        Some(Choice::MoreSessions) => "load more",
        Some(Choice::Navigate(target)) => target.enter_label(),
        Some(Choice::Recall(_)) => "recall",
        Some(Choice::Command(_) | Choice::Change(_)) => "inspect",
        Some(Choice::Job(_)) => "manage",
        Some(Choice::SendLine(_)) => "compose",
        Some(Choice::Login(_)) => "sign in",
        Some(Choice::Logout(_)) => "remove",
        Some(Choice::Browse(_)) => "browse",
        Some(Choice::Connect(_)) => "connect",
        Some(Choice::ModelProvider(_)) => "filter",
        Some(Choice::Provider(_)) => "manage",
        Some(Choice::AddProvider) => "add",
        _ => "select",
    };
    let select: &str = &hint(ACCEPT, verb);
    let clear: &str = if filtered { &hint(CLEAR, "clear") } else { "" };
    let preference = match choice {
        Some(Choice::Thinking(level)) if meta.marks_default(*level) => "Backspace remove default",
        Some(Choice::Thinking(Some(_))) => "Ctrl+S save default",
        _ => "",
    };
    let saving = menu.staged().is_some_and(|pick| pick.save);
    let level = menu.kind == MenuKind::Thinking && menu.staged().is_none();
    let pin = menu.staged().map_or_else(
        || {
            if choice.is_some() && choice == menu.default_model.as_ref() {
                "unpin default"
            } else {
                "pin default"
            }
        },
        |pick| pick.save_label(),
    );
    let scroll = if menu.request.len() > usize::from(h.saturating_sub(8)) {
        "PgUp/PgDn scroll"
    } else {
        ""
    };
    let actions: &[&str] = match menu.kind {
        _ if saving => &[select, exit],
        MenuKind::ControlInput => &[select, exit],
        MenuKind::Question(_) | MenuKind::Review(_) => {
            &["↑↓ choose", "Enter confirm", scroll, "Esc park"]
        }
        MenuKind::Settings if selected.is_none() => &[exit],
        MenuKind::Settings if selected.is_some_and(|r| !r.available) => {
            &["↑↓ move", "Locked", exit]
        }
        MenuKind::Settings => &[
            "↑↓ move",
            &hint(OFF, "off"),
            &hint(ON, "on"),
            &hint(ACCEPT, "toggle"),
            exit,
        ],
        MenuKind::Model => match selected.map(|r| r.available) {
            Some(true) => &[
                provider_filter,
                favorite,
                &move_favorite,
                select,
                &hint(SAVE, pin),
                &hint(EDIT_LIST, "edit list"),
                &hint(PROVIDERS, "providers"),
                exit,
            ],
            Some(false) if conflict => &[
                provider_filter,
                "Connection conflict: ion use PROVIDER MODEL --endpoint URL",
                exit,
            ],
            Some(false) if w >= 48 => &[
                provider_filter,
                favorite,
                &move_favorite,
                "Unavailable: check /login or /providers",
                &hint(EDIT_LIST, "edit list"),
                &hint(PROVIDERS, "providers"),
                exit,
            ],
            Some(false) => &[
                provider_filter,
                favorite,
                &move_favorite,
                "Unavailable",
                &hint(EDIT_LIST, "edit list"),
                &hint(PROVIDERS, "providers"),
                exit,
            ],
            None => &[
                clear,
                provider_filter,
                &hint(EDIT_LIST, "edit list"),
                &hint(PROVIDERS, "providers"),
                exit,
            ],
        },
        MenuKind::ModelProvider if choice.is_some() => &["↑↓ navigate", select, &provider_back()],
        MenuKind::ModelProvider => &[clear, &provider_back()],
        // Offline models can still be edited in a saved list, not selected for inference.
        MenuKind::Scoped if selected.is_none() => &[clear, &hint(SAVE, "save"), exit],
        MenuKind::Scoped => &[
            &hint(ACCEPT, "toggle"),
            &hint(ALL, "all"),
            &hint(CLEAR_LIST, "clear"),
            &hint(PROVIDER, "provider"),
            &reorder(),
            &hint(SAVE, "save"),
            exit,
        ],
        MenuKind::Thinking | MenuKind::Manage if choice.is_none() => &[clear, exit],
        MenuKind::Thinking if level && menu.models.navigated => {
            &["Shift+Tab / Enter select", preference, "Esc close"]
        }
        MenuKind::Thinking if level => &[&hint(EFFORT, "cycle"), select, preference, "Esc close"],
        MenuKind::Thinking => &[select, &hint(SAVE, pin), exit],
        MenuKind::Speed => match choice {
            Some(Choice::Pick(pick)) => &[select, &hint(SAVE, pick.save_label()), exit],
            _ => &[exit],
        },
        MenuKind::Manage | MenuKind::Providers if choice.is_some() => &[select, exit],
        MenuKind::Sessions => {
            let (path, action): (&str, &str) = match choice {
                Some(Choice::Session(_)) => (path_hint, select),
                Some(Choice::MoreSessions) => ("", select),
                _ => ("", clear),
            };
            &[
                &hint(SORT, "sort"),
                &hint(SCOPE, "scope"),
                &hint(NAMED, "named"),
                path,
                action,
                exit,
            ]
        }
        MenuKind::Commands | MenuKind::Changes if choice.is_none() => &[clear, &hint(BACK, "back")],
        MenuKind::Commands => &[select, &hint(BACK, "back")],
        MenuKind::Changes => &[select, &hint(REVISE, "revise"), &hint(BACK, "back")],
        MenuKind::Prompts => match choice.and(menu.picker.position()) {
            None => &[clear, &hint(BACK, "cancel")],
            Some((_, 1)) => &[select, &hint(BACK, "cancel")],
            Some((i, n)) if i == n => &["↑ newer", select, &hint(BACK, "cancel")],
            _ => &[&hint(OLDER, "older"), select, &hint(BACK, "cancel")],
        },
        _ if choice.is_none() => &[clear, exit],
        MenuKind::Help | MenuKind::SessionInfo => &["↑↓ navigate", "PgUp/PgDn scroll", exit],
        _ => &["↑↓ navigate", select, exit],
    };
    let compact: &[&str] = match menu.kind {
        _ if saving || level => actions,
        MenuKind::Question(_) | MenuKind::Review(_) => &["Enter confirm", scroll, "Esc park"],
        MenuKind::Settings if choice.is_some() => &["↑↓ move", &hint(ACCEPT, "toggle"), exit],
        MenuKind::Model if conflict => &["Conflict: ion use", exit],
        MenuKind::ModelProvider if choice.is_some() => &[select, &provider_back()],
        MenuKind::Model if choice.is_some() && w < 46 => {
            &[provider_filter, favorite, select, &hint(SAVE, pin), exit]
        }
        MenuKind::Scoped if selected.is_some() => {
            &[&hint(ACCEPT, "toggle"), &hint(SAVE, "save"), esc]
        }
        MenuKind::Thinking if level => actions,
        MenuKind::Thinking | MenuKind::Speed if choice.is_some() => {
            &[select, &hint(SAVE, pin), exit]
        }
        MenuKind::Sessions if choice == Some(&Choice::MoreSessions) => &[select, esc],
        MenuKind::Sessions if choice.is_none() && filtered => &[clear, &hint(SCOPE, "scope"), esc],
        MenuKind::Sessions if choice.is_some() => {
            &[&hint(SCOPE, "scope"), &hint(SORT, "sort"), select, esc]
        }
        MenuKind::Sessions => &[&hint(SCOPE, "scope"), &hint(SORT, "sort"), esc],
        _ => actions,
    };
    let minimal: &[&str] = match menu.kind {
        _ if saving => &[select, esc],
        _ if level => &[select, preference, esc],
        MenuKind::Model if conflict => &["ion use", esc],
        MenuKind::Model if choice.is_some() && !favorite.is_empty() && h >= 10 => {
            &[select, favorite, &label(SAVE), esc]
        }
        MenuKind::Model | MenuKind::Thinking | MenuKind::Speed if choice.is_some() => {
            &[select, &hint(SAVE, pin.trim_end_matches(" default")), esc]
        }
        MenuKind::Model if selected.is_some() => &["Unavailable", esc],
        MenuKind::Model => &[clear, provider_filter, esc],
        MenuKind::Scoped if selected.is_some() => &[&hint(ACCEPT, "toggle"), esc],
        MenuKind::Scoped => &[&hint(SAVE, "save"), esc],
        MenuKind::Question(_) | MenuKind::Review(_) => &["Enter confirm", esc],
        MenuKind::Settings if selected.is_some() && choice.is_none() => &["Locked", esc],
        MenuKind::Settings if choice.is_some() => &[&hint(ACCEPT, "toggle"), esc],
        MenuKind::Help | MenuKind::SessionInfo if choice.is_some() => &[esc],
        _ if choice.is_some() => &[&hint(ACCEPT, verb.trim_end_matches(" and edit")), esc],
        _ if filtered => &[clear, esc],
        MenuKind::Sessions => &[&hint(SCOPE, "scope"), esc],
        _ => &[esc],
    };
    // Preserve the selected action's verb before falling back to bare keys.
    // A disabled row must never advertise confirmation.
    let primary: &[&str] = match menu.kind {
        MenuKind::Help | MenuKind::SessionInfo => &[esc],
        MenuKind::ControlInput => &[select, esc],
        _ if choice.is_some() => &[select, esc],
        _ => minimal,
    };
    let tiny: &[&str] = match menu.kind {
        _ if saving || level => &[&label(ACCEPT), esc],
        MenuKind::Model if conflict => &["ion use", esc],
        MenuKind::Model | MenuKind::Thinking | MenuKind::Speed if choice.is_some() => {
            &[&label(ACCEPT), &label(SAVE), esc]
        }
        MenuKind::Model => &[&label(PROVIDERS), esc],
        MenuKind::Scoped => &[&label(SAVE), esc],
        MenuKind::Help | MenuKind::SessionInfo => &[esc],
        _ if choice.is_some() => &[&label(ACCEPT), esc],
        _ => &[esc],
    };
    let lines = line_limit(menu.kind, w, h);
    for (fields, limit) in [
        (actions, 1),
        (compact, 1),
        (actions, lines),
        (compact, lines),
        (
            minimal,
            if menu.kind == MenuKind::Model {
                lines
            } else {
                1
            },
        ),
        (primary, lines),
        (tiny, 1),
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
    vec![Row::plain(clip(esc, w), DIM)]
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
