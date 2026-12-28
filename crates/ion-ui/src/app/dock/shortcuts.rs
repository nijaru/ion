use super::{Choice, MenuScreen, Row, clip, width};
use crate::app::keys::*;
use crate::{
    app::commands::Menu,
    view::style::{BOLD, DIM},
};

fn line_limit(kind: &MenuScreen, w: u16, h: u16) -> u16 {
    let limit = (h / 5).max(1);
    match kind {
        MenuScreen::Settings => 1,
        MenuScreen::Models(_) | MenuScreen::Scoped(_) | MenuScreen::Sessions(_) => match w {
            0..36 => limit,
            36..72 => limit.min(3),
            _ => limit.min(2),
        },
        MenuScreen::Thinking if w >= 44 => limit.min(2),
        MenuScreen::Prompts if w >= 38 => 1,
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
    let filtered = menu.filtered();
    let leave = if menu.parent.is_some() {
        "back"
    } else {
        "close"
    };
    let exit: &str = &hint(BACK, if filtered { "clear" } else { leave });
    let cancel: &str = if filtered { &hint(CANCEL, leave) } else { "" };
    let provider_filter: &str =
        if matches!(menu.screen, MenuScreen::Models(_)) && menu.multiple_providers() {
            &hint(SCOPE, "provider")
        } else {
            ""
        };
    const REORDER: &str = "Alt+↑↓ reorder";
    let mut move_favorite = "";
    let favorite: &str = match selected.map(|r| &r.id) {
        Some(Choice::Model(id)) => match menu.favorite_list(id) {
            Some(list) if list.contains(id) => {
                if list.len() > 1
                    && (menu.favorite_neighbor(list, true).is_some()
                        || menu.favorite_neighbor(list, false).is_some())
                {
                    move_favorite = REORDER;
                }
                &hint(FAVORITE, "unfavorite")
            }
            Some(_) => &hint(FAVORITE, "favorite"),
            None => "",
        },
        _ => "",
    };
    let conflict = matches!(selected.map(|r| &r.id), Some(Choice::Model(id)) if menu.screen.model_list().is_some_and(|models| models.conflict(id)));
    let choice = selected.filter(|row| row.available).map(|row| &row.id);
    let verb = match choice {
        _ if matches!(menu.screen, MenuScreen::ControlInput) => "send",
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
    let select: &str = if matches!(menu.screen, MenuScreen::Handoff(_)) && choice.is_none() {
        "↑↓ choose"
    } else {
        &hint(ACCEPT, verb)
    };
    let preference = match choice {
        Some(Choice::Thinking(level)) if meta.marks_default(*level) => "Backspace remove default",
        Some(Choice::Thinking(Some(_))) => "Ctrl+S save default",
        _ => "",
    };
    let saving = menu.staged().is_some_and(|pick| pick.save);
    let level = matches!(menu.screen, MenuScreen::Thinking) && menu.staged().is_none();
    let pin = menu.staged().map_or_else(
        || {
            if choice.is_some() && choice == menu.screen.default_model() {
                "unpin default"
            } else {
                "pin default"
            }
        },
        |pick| pick.save_label(),
    );
    let scroll = if menu
        .screen
        .request()
        .is_some_and(|r| r.view.len() > usize::from(h.saturating_sub(8)))
    {
        "PgUp/PgDn scroll"
    } else {
        ""
    };
    // Keep the model list still as the cursor moves. Drop optional actions in
    // priority order rather than growing a second line on a favorite or default.
    if matches!(menu.screen, MenuScreen::Models(_)) && choice.is_some() {
        let variants: &[&[&str]] = &[
            &[
                select,
                provider_filter,
                favorite,
                move_favorite,
                &hint(SAVE, pin),
                exit,
            ],
            &[select, provider_filter, favorite, move_favorite, exit],
            &[select, provider_filter, favorite, exit],
            &[select, provider_filter, favorite, esc],
            &[select, favorite, exit],
            &[select, favorite, esc],
            &[select, exit],
            &[select, esc],
            &[&label(ACCEPT), esc],
        ];
        return variants
            .iter()
            .find_map(|fields| layout(fields, w, 1))
            .unwrap_or_else(|| vec![Row::plain(clip(esc, w), DIM)]);
    }
    let actions: &[&str] = match &menu.screen {
        MenuScreen::Handoff(h) if h.view.is_some() => {
            &[select, "Tab hide", "PgUp/PgDn scroll", "Esc cancel"]
        }
        MenuScreen::Handoff(_) => &[select, "Tab preview", "Esc cancel"],
        MenuScreen::Agents if matches!(choice, Some(Choice::Agent(id)) if id != "ion") => {
            &["Enter switch", "→ manage", exit]
        }
        _ if saving => &[select, exit],
        MenuScreen::ControlInput => &[select, exit],
        MenuScreen::Question(_) | MenuScreen::Review(_) => {
            &["↑↓ choose", "Enter confirm", scroll, "Esc park"]
        }
        MenuScreen::Settings if selected.is_none() => &[cancel, exit],
        MenuScreen::Settings if selected.is_some_and(|r| !r.available) => {
            &["↑↓ move", "Locked", exit]
        }
        MenuScreen::Settings => &[
            "↑↓ move",
            &hint(OFF, "off"),
            &hint(ON, "on"),
            &hint(ACCEPT, "toggle"),
            exit,
        ],
        MenuScreen::Models(b) if b.failed() => &[&hint(MODELS, "retry"), cancel, exit],
        MenuScreen::Models(_) if conflict => &[
            provider_filter,
            "Connection conflict: ion use PROVIDER MODEL --endpoint URL",
            exit,
        ],
        MenuScreen::Models(b) if menu.selected_peer() => {
            let reason = selected.and_then(|row| match &row.id {
                Choice::Model(id) => b.models.facts.get(id)?.restriction,
                _ => None,
            });
            &[reason.unwrap_or("Unavailable: refresh in /agent"), exit]
        }
        MenuScreen::Models(_) if selected.is_some() => &[
            "Unavailable: check /login or /providers",
            favorite,
            move_favorite,
            &hint(PROVIDERS, "providers"),
            exit,
        ],
        MenuScreen::Models(_) => &[provider_filter, &hint(PROVIDERS, "providers"), cancel, exit],
        MenuScreen::ModelProvider if choice.is_some() => &[select, exit],
        // Offline models can still be edited in a saved list, not selected for inference.
        MenuScreen::Scoped(_) if selected.is_none() => &[&hint(SAVE, "save"), cancel, exit],
        MenuScreen::Scoped(_) => &[
            &hint(ACCEPT, "toggle"),
            &hint(ALL, "all"),
            &hint(CLEAR_LIST, "clear"),
            &hint(PROVIDER, "provider"),
            REORDER,
            &hint(SAVE, "save"),
            exit,
        ],
        MenuScreen::Thinking if choice.is_none() => &[exit],
        MenuScreen::Thinking if level => &["↑↓ navigate", select, preference, exit],
        MenuScreen::Thinking => &[select, &hint(SAVE, pin), exit],
        MenuScreen::Speed => match choice {
            Some(Choice::Pick(pick)) => &[select, &hint(SAVE, pick.save_label()), exit],
            _ => &[exit],
        },
        MenuScreen::Manage(_) | MenuScreen::Providers if choice.is_some() => &[select, exit],
        MenuScreen::Sessions(_) => {
            let (path, action): (&str, &str) = match choice {
                Some(Choice::Session(_)) => (path_hint, select),
                Some(Choice::MoreSessions) => ("", select),
                _ => ("", cancel),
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
        _ if choice.is_none() => &[cancel, exit],
        MenuScreen::Commands => &[select, exit],
        MenuScreen::Changes => &[select, &hint(REVISE, "revise"), exit],
        MenuScreen::Prompts => match menu.picker.position() {
            None | Some((_, 1)) => &[select, exit],
            Some((i, n)) if i == n => &["↑ newer", select, exit],
            _ => &[&hint(OLDER, "older"), select, exit],
        },
        MenuScreen::Help | MenuScreen::SessionInfo => &["↑↓ navigate", "PgUp/PgDn scroll", exit],
        _ => &["↑↓ navigate", select, exit],
    };
    let compact: &[&str] = match &menu.screen {
        _ if saving || level => actions,
        MenuScreen::Question(_) | MenuScreen::Review(_) => &["Enter confirm", scroll, "Esc park"],
        MenuScreen::Settings if choice.is_some() => &["↑↓ move", &hint(ACCEPT, "toggle"), exit],
        MenuScreen::Handoff(_) => &["Tab preview", "Esc cancel"],
        MenuScreen::Models(_) if menu.selected_peer() => actions,
        MenuScreen::Models(_) if conflict => &["Conflict: ion use", exit],
        MenuScreen::Models(_) if selected.is_some() => {
            &["Unavailable", favorite, &hint(PROVIDERS, "providers"), exit]
        }
        MenuScreen::Scoped(_) if selected.is_some() => {
            &[&hint(ACCEPT, "toggle"), REORDER, &hint(SAVE, "save"), exit]
        }
        MenuScreen::Thinking | MenuScreen::Speed if choice.is_some() => {
            &[select, &hint(SAVE, pin), exit]
        }
        MenuScreen::Sessions(_) if choice == Some(&Choice::MoreSessions) => &[select, exit],
        MenuScreen::Sessions(_) if choice.is_none() && filtered => {
            &[&hint(SCOPE, "scope"), cancel, exit]
        }
        MenuScreen::Sessions(_) if choice.is_some() => {
            &[&hint(SCOPE, "scope"), &hint(SORT, "sort"), select, exit]
        }
        MenuScreen::Sessions(_) => &[&hint(SCOPE, "scope"), &hint(SORT, "sort"), exit],
        _ => actions,
    };
    let minimal: &[&str] = match &menu.screen {
        _ if saving => &[select, esc],
        _ if level => &[select, preference, esc],
        MenuScreen::Models(_) if conflict => &["ion use", esc],
        MenuScreen::Thinking | MenuScreen::Speed if choice.is_some() => {
            &[select, &hint(SAVE, pin.trim_end_matches(" default")), esc]
        }
        MenuScreen::Models(b) if b.failed() => &[&hint(MODELS, "retry"), esc],
        MenuScreen::Models(_) => &[&hint(PROVIDERS, "providers"), esc],
        MenuScreen::Scoped(_) if selected.is_some() => {
            &[&hint(ACCEPT, "toggle"), &hint(SAVE, "save"), esc]
        }
        MenuScreen::Scoped(_) => &[&hint(SAVE, "save"), esc],
        MenuScreen::Question(_) | MenuScreen::Review(_) => &["Enter confirm", esc],
        MenuScreen::Settings if selected.is_some() && choice.is_none() => &["Locked", esc],
        MenuScreen::Settings if choice.is_some() => &[&hint(ACCEPT, "toggle"), esc],
        MenuScreen::Help | MenuScreen::SessionInfo if choice.is_some() => &[esc],
        _ if choice.is_some() => &[&hint(ACCEPT, verb.trim_end_matches(" and edit")), esc],
        _ if filtered => &[exit],
        MenuScreen::Sessions(_) => &[&hint(SCOPE, "scope"), esc],
        _ => &[esc],
    };
    // Preserve the selected action's verb before falling back to bare keys.
    // A disabled row must never advertise confirmation.
    let primary: &[&str] = match &menu.screen {
        MenuScreen::Help | MenuScreen::SessionInfo => &[esc],
        MenuScreen::ControlInput => &[select, esc],
        MenuScreen::Scoped(_) if selected.is_some() => &[&hint(ACCEPT, "toggle"), esc],
        _ if choice.is_some() => &[select, esc],
        _ => minimal,
    };
    let tiny: &[&str] = match &menu.screen {
        _ if saving || level => &[&label(ACCEPT), esc],
        MenuScreen::Models(_) if conflict => &["ion use", esc],
        MenuScreen::Thinking | MenuScreen::Speed if choice.is_some() => {
            &[&label(ACCEPT), &label(SAVE), esc]
        }
        MenuScreen::Models(_) => &[&label(PROVIDERS), esc],
        MenuScreen::Scoped(_) => &[&label(SAVE), esc],
        MenuScreen::Help | MenuScreen::SessionInfo => &[esc],
        _ if choice.is_some() => &[&label(ACCEPT), esc],
        _ => &[esc],
    };
    let lines = line_limit(&menu.screen, w, h);
    for (fields, limit) in [
        (actions, 1),
        (compact, 1),
        (actions, lines),
        (compact, lines),
        (minimal, 1),
        (primary, lines),
        (tiny, 1),
    ] {
        if let Some(rows) = layout(fields, w, limit) {
            return rows;
        }
    }
    vec![Row::plain(clip(esc, w), DIM)]
}

fn layout(fields: &[&str], w: u16, limit: u16) -> Option<Vec<Row>> {
    // Tighten spacing before dropping actions or wrapping the footer.
    if limit == 1
        && let Some(rows) = spaced(fields, w, limit, "    ")
    {
        return Some(rows);
    }
    spaced(fields, w, limit, "  ")
}

fn spaced(fields: &[&str], w: u16, limit: u16, gap: &str) -> Option<Vec<Row>> {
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
