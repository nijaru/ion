use super::{Choice, MenuScreen, Row, clip, width};
use crate::app::keys::*;
use crate::{
    Key,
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
        MenuScreen::SearchProviders(_) => limit.min(2),
        MenuScreen::Thinking if w >= 44 => limit.min(2),
        MenuScreen::Prompts if w >= 38 => 1,
        _ if w >= 44 => 1,
        _ => limit.min(3),
    }
}

// Dispatch owns the available actions and their verbs. This layer chooses
// priority, spacing and shorter forms for the same actions on small screens.
pub(super) fn rows(menu: &Menu, w: u16, h: u16, meta: crate::ModelMeta) -> Vec<Row> {
    use MenuScreen::*;
    let verb = |key| menu.shortcut(key, meta);
    let hint = |key| match (key, verb(key)) {
        (_, None) => String::new(),
        (Key::Left, Some(v)) => format!("← {v}"),
        (Key::Right, Some(v)) => format!("→ {v}"),
        (_, Some(v)) => format!("{} {v}", label(key)),
    };
    let bare = |key| verb(key).map(|_| label(key)).unwrap_or_default();
    let esc: &str = &label(BACK);
    let exit: &str = &hint(BACK);
    let filtered = menu.filtered();
    let cancel: &str = if filtered { &hint(CANCEL) } else { "" };
    let selected = menu.picker.selected();
    let choice = menu.available_choice();
    let select: &str = if matches!(menu.screen, Handoff(_)) && choice.is_none() {
        "↑↓ choose"
    } else {
        &hint(ACCEPT)
    };
    let save: &str = &hint(SAVE);
    let provider_filter: &str = if matches!(menu.screen, Models(_)) && menu.multiple_providers() {
        &hint(SCOPE)
    } else {
        ""
    };
    let favorite: &str = &hint(FAVORITE);
    let reorder = if verb(MOVE_UP).is_some() || verb(MOVE_DOWN).is_some() {
        "Alt+↑↓ reorder"
    } else {
        ""
    };
    let conflict = matches!(selected.map(|r| &r.id), Some(Choice::Model(id)) if menu.screen.model_list().is_some_and(|models| models.conflict(id)));
    let level = matches!(menu.screen, Thinking) && menu.staged().is_none();
    let preference: &str = if save.is_empty() {
        &hint(Key::Backspace)
    } else {
        save
    };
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
    if matches!(menu.screen, Models(_)) && choice.is_some() {
        let options: &str = if verb(ACCEPT) == verb(Key::Right) {
            ""
        } else {
            &hint(Key::Right)
        };
        let variants: &[&[&str]] = &[
            &[
                select,
                options,
                provider_filter,
                favorite,
                reorder,
                save,
                exit,
            ],
            &[select, options, provider_filter, favorite, reorder, exit],
            &[select, options, provider_filter, favorite, exit],
            &[select, options, provider_filter, favorite, esc],
            &[select, options, favorite, exit],
            &[select, options, favorite, esc],
            &[select, options, exit],
            &[select, options, esc],
            &[select, exit],
            &[select, esc],
            &[&bare(ACCEPT), esc],
        ];
        return variants
            .iter()
            .find_map(|fields| layout(fields, w, 1))
            .unwrap_or_else(|| vec![Row::plain(clip(esc, w), DIM)]);
    }
    if matches!(menu.screen, Changes) && h >= 10 && w < 72 && verb(REVISE).is_some() {
        let before = if verb(Key::Left).is_some() {
            "← before"
        } else {
            ""
        };
        let after = if verb(Key::Right).is_some() {
            "→ after"
        } else {
            ""
        };
        if let Some(mut first) = layout(&[select, exit], w, 1)
            && let Some(second) = spaced(&[before, after, &hint(REVISE)], w, 1, "  ")
        {
            first.extend(second);
            return first;
        }
    }
    let actions: &[&str] = match &menu.screen {
        Handoff(h) if h.view.is_some() => &[select, &hint(Key::Tab), "PgUp/PgDn scroll", exit],
        Handoff(_) => &[select, &hint(Key::Tab), exit],
        Agents if choice.is_some() => &[select, &hint(Key::Right), exit],
        ControlInput => &[select, exit],
        Question(_) | Review(_) => &["↑↓ choose", select, scroll, exit],
        SearchProviders(_) => &[select, save, exit, reorder],
        Settings
            if matches!(
                choice,
                Some(Choice::Setting(
                    crate::app::commands::Setting::SearchProviders
                ))
            ) =>
        {
            &["↑↓ move", select, exit]
        }
        Settings if selected.is_none() => &[cancel, exit],
        Settings if choice.is_none() => &["↑↓ move", "Locked", exit],
        Settings => &["↑↓ move", &hint(OFF), &hint(ON), select, exit],
        Models(b) if b.failed() => &[&hint(PROVIDERS), &hint(RETRY_MODELS), cancel, exit],
        Models(_) if conflict => &[
            provider_filter,
            "Connection conflict: ion use PROVIDER MODEL --endpoint URL",
            exit,
        ],
        Models(b) if menu.selected_peer() => {
            let reason = selected.and_then(|row| match &row.id {
                Choice::Model(id) => b.models.facts.get(id)?.restriction,
                _ => None,
            });
            &[reason.unwrap_or("Unavailable: refresh in /agent"), exit]
        }
        Models(_) if selected.is_some() => &[
            "Unavailable: check /login or /providers",
            favorite,
            reorder,
            &hint(PROVIDERS),
            exit,
        ],
        Models(_) => &[provider_filter, &hint(PROVIDERS), cancel, exit],
        // Offline models can still be edited in a saved list, not selected for inference.
        Scoped(_) if selected.is_none() => &[save, cancel, exit],
        Scoped(_) => &[
            select,
            &hint(ALL),
            &hint(CLEAR_LIST),
            &hint(PROVIDER),
            reorder,
            save,
            exit,
        ],
        Thinking | Speed if choice.is_none() => &[exit],
        Thinking if level => &[&hint(EFFORT), select, preference, exit],
        Thinking | Speed => &[select, save, exit],
        Sessions(_) => &[
            &hint(SORT),
            &hint(SCOPE),
            &hint(NAMED),
            &hint(PATH),
            if choice.is_some() { select } else { cancel },
            exit,
        ],
        _ if choice.is_none() => &[cancel, exit],
        ModelProvider | Manage(_) | Providers | Commands => &[select, exit],
        Changes => &[
            select,
            &hint(Key::Left),
            &hint(Key::Right),
            &hint(REVISE),
            exit,
        ],
        Prompts if verb(OLDER).is_some() => &[&hint(OLDER), select, exit],
        Prompts if verb(NEWER).is_some() => &["↑ newer", select, exit],
        Prompts => &[select, exit],
        Help | SessionInfo => &["↑↓ navigate", "PgUp/PgDn scroll", exit],
        _ => &["↑↓ navigate", select, exit],
    };
    let compact: &[&str] = match &menu.screen {
        _ if level => actions,
        Question(_) | Review(_) => &[select, scroll, exit],
        Settings if choice.is_some() => &["↑↓ move", select, exit],
        Handoff(_) => &[&hint(Key::Tab), exit],
        Models(_) if menu.selected_peer() => actions,
        Models(_) if conflict => &["Conflict: ion use", exit],
        Models(_) if selected.is_some() => &["Unavailable", favorite, &hint(PROVIDERS), exit],
        Scoped(_) if selected.is_some() => &[select, reorder, save, exit],
        Changes => &[select, &hint(Key::Left), &hint(Key::Right), esc],
        Sessions(_) if choice == Some(&Choice::MoreSessions) => &[select, exit],
        Sessions(_) if choice.is_none() && filtered => &[&hint(SCOPE), cancel, exit],
        Sessions(_) => &[&hint(SCOPE), &hint(SORT), select, exit],
        _ => actions,
    };
    let minimal: &[&str] = match &menu.screen {
        _ if level => &[select, preference, esc],
        Models(_) if conflict => &["ion use", esc],
        Thinking | Speed if choice.is_some() => &[select, save.trim_end_matches(" default"), esc],
        Models(_) => &[&hint(PROVIDERS), esc],
        Scoped(_) | SearchProviders(_) => &[select, save, esc],
        Question(_) | Review(_) => &[select, esc],
        Settings if selected.is_some() && choice.is_none() => &["Locked", esc],
        Help | SessionInfo if choice.is_some() => &[esc],
        _ if choice.is_some() => &[select.trim_end_matches(" and edit"), esc],
        _ if filtered => &[exit],
        Sessions(_) => &[&hint(SCOPE), esc],
        _ => &[esc],
    };
    // Preserve the selected action's verb before falling back to bare keys.
    let primary: &[&str] = if select.is_empty() {
        minimal
    } else {
        &[select, esc]
    };
    let tiny: &[&str] = match &menu.screen {
        _ if level => &[&bare(ACCEPT), esc],
        Models(_) if conflict => &["ion use", esc],
        Thinking | Speed if choice.is_some() => &[&bare(ACCEPT), &bare(SAVE), esc],
        Models(_) => &[&bare(PROVIDERS), esc],
        Scoped(_) | SearchProviders(_) => &[&bare(SAVE), esc],
        _ => &[&bare(ACCEPT), esc],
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
