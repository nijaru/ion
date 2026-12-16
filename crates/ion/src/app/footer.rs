use super::{
    StatusOptions,
    commands::{Choice, Menu, MenuKind},
    host::is_unconfigured,
    session::Snapshot,
    usage::{self, SessionUsage, count},
};
use crate::{
    Style,
    display::{clip, width},
    view::{
        Row,
        style::{BRAND, DIM, ERR, WARN},
    },
};
use std::{env, path::Path};

pub(super) fn workspace(cwd: &Path, branch: Option<String>) -> (String, String) {
    let home = env::var_os("HOME");
    let path = home
        .as_deref()
        .filter(|p| !p.is_empty())
        .and_then(|p| cwd.strip_prefix(p).ok())
        .map(|p| {
            if p.as_os_str().is_empty() {
                "~".into()
            } else {
                Path::new("~").join(p)
            }
        });
    let path = path.as_deref().unwrap_or(cwd);
    let dir = path.file_name().unwrap_or(path.as_os_str());
    let suffix = branch.map_or_else(String::new, |b| format!(" ({b})"));
    (
        single_line(&format!("{}{suffix}", dir.to_string_lossy())),
        single_line(&format!("{}{suffix}", path.display())),
    )
}

impl Snapshot {
    pub fn lines(
        &self,
        w: u16,
        h: u16,
        usage: &SessionUsage,
        opts: StatusOptions,
        thinking: bool,
        queued: usize,
    ) -> Vec<Row> {
        let queue = (queued > 0).then(|| format!("{queued} queued"));
        let badges = [
            self.read_only.then_some("read-only"),
            self.ephemeral.then_some("ephemeral"),
            self.settings
                .as_ref()
                .is_some_and(|s| !s.auto_compact)
                .then_some("no-compact"),
            thinking.then_some("thinking"),
            queue.as_deref(),
        ];
        let (model, right) = self.model(w);
        let ctx = self.context(usage);
        let (text, style) = ctx.map_or_else(|| (String::new(), DIM), Context::status);
        let cost = usage.cost_label();
        let tokens = opts.show_tokens.then(|| usage.tokens_label()).flatten();
        let cache = usage
            .last
            .filter(|_| opts.show_cache_hit)
            .and_then(usage::cache_hit)
            .map(|pct| format!("{pct:.0}% cached"));
        let stats = std::iter::once((text.as_str(), style)).chain(
            [cost.as_deref(), tokens.as_deref(), cache.as_deref()]
                .into_iter()
                .flatten()
                .map(|s| (s, DIM)),
        );
        let badges = badges.into_iter().flatten().map(|s| (s, DIM));
        let name = self
            .name
            .as_deref()
            .map(single_line)
            .map(|s| clip(&s, (w / 3).max(1)));
        let identity = |dir| std::iter::once((dir, DIM)).chain(name.as_deref().map(|s| (s, DIM)));
        let full = (!self.path.is_empty() && self.path != self.dir).then_some(&self.path);
        for dir in full.into_iter().chain([&self.dir]) {
            let mut left = Row::default();
            for (s, style) in identity(dir.as_str())
                .chain(stats.clone())
                .chain(badges.clone())
            {
                append(&mut left, s, style);
            }
            if fits(&left, &right, w) {
                return vec![split(left, &right, w)];
            }
        }

        let workspace = identity(self.dir.as_str()).chain(badges);
        if h >= 12 {
            return stack(
                w,
                usize::from((h / 4).min(5)),
                wrap(w, workspace),
                wrap(w, stats),
                &model,
                &right,
            );
        }

        let short = match ctx {
            Some(ctx @ Context::Window { .. }) => ctx.label(),
            _ => text.clone(),
        };
        let (mut left, right) =
            priority(w, &right, &model, [&text, &short], style, cost.as_deref());
        if h >= 8 {
            let mut ws = Row::default();
            for (s, style) in workspace {
                append(&mut ws, s, style);
            }
            if ws.spans.is_empty() {
                return vec![split(left, &right, w)];
            }
            for s in [tokens.as_deref(), cache.as_deref()].into_iter().flatten() {
                let mut next = left.clone();
                append(&mut next, s, DIM);
                if fits(&next, &right, w) {
                    left = next;
                }
            }
            vec![Row::plain(clip(&ws.text(), w), DIM), split(left, &right, w)]
        } else {
            vec![split(left, &right, w)]
        }
    }

    pub fn stats(&self, u: &SessionUsage) -> String {
        let mut out = Vec::new();
        if let Some(ctx) = self.context(u) {
            let label = ctx.label();
            out.push(match ctx.percent() {
                Some(pct) => format!("Context {label} ({pct:.0}%)"),
                None => format!("Context {label}"),
            });
        }
        if let Some(tokens) = u.tokens_label() {
            out.push(format!("Session tokens {tokens}"));
            out.push(format!(
                "Cache read {} · Cache write {}",
                u.totals.cache_read, u.totals.cache_write
            ));
        }
        if let Some(pct) = u.last.and_then(usage::cache_hit) {
            out.push(format!("Latest request {pct:.0}% cache hit"));
        }
        if u.totals != Default::default() {
            out.push(format!("Cost {}", u.session_cost()));
        }
        if let Some(s) = &self.settings {
            let state = if s.auto_compact { "on" } else { "off" };
            out.push(format!("Auto-compaction {state}"));
        }
        if out.is_empty() {
            "No session stats yet".into()
        } else {
            out.join(" · ")
        }
    }

    fn context(&self, u: &SessionUsage) -> Option<Context> {
        let used = u
            .last
            .map(usage::context)
            .or(self.settings.as_ref().and_then(|s| s.context_tokens));
        let win = self
            .settings
            .as_ref()
            .and_then(|s| s.context_window)
            .or(self.meta.context_window)
            .filter(|&n| n > 0);
        match win {
            Some(win) => Some(Context::Window {
                used: used.or((!u.compacted).then_some(0)),
                win,
            }),
            None => used.filter(|&n| n > 0).map(Context::Used),
        }
    }

    fn model(&self, w: u16) -> (String, String) {
        let Some(s) = &self.settings else {
            return (String::new(), String::new());
        };
        if !s.model_available {
            return ("no model".into(), "no model".into());
        }
        let mut model = single_line(&s.model.model.0);
        let suffix = s
            .effort
            .map_or_else(String::new, |e| format!(" · {}", e.label()));
        if self.multi_provider && !is_unconfigured(&s.model) {
            let qualified = format!("{}/{model}", single_line(&s.model.provider.0));
            if width(&qualified, w) + width(&suffix, w) <= usize::from(w) {
                model = qualified;
            }
        }
        let right = format!("{model}{suffix}");
        (model, right)
    }
}
pub fn header() -> Row {
    let mut row = Row::plain("ion", BRAND);
    row.push(concat!(" v", env!("CARGO_PKG_VERSION")), DIM);
    row
}

fn model_hints(menu: &Menu, w: u16, h: u16) -> Vec<Row> {
    let scope = match (menu.scoped_rows.is_some(), menu.show_all_models) {
        (false, _) => "",
        (true, true) => "Tab selected",
        (true, false) => "Tab all",
    };
    let selected = menu.picker.selected().map(|row| row.available);
    let exit = if menu.parent.is_some() {
        "Esc back"
    } else {
        "Esc close"
    };
    let providers = "Ctrl+L providers";
    let edit = if selected == Some(false) {
        ""
    } else {
        "Ctrl+E edit list"
    };
    let (action, save) = match selected {
        Some(true) => ("Enter select", "Ctrl+S save as default"),
        Some(false) if w >= 48 => ("Unavailable: check /login or route configuration", ""),
        Some(false) => ("Unavailable", ""),
        None => ("", ""),
    };
    let hints = |fields: [&str; 6]| wrap(w, fields.into_iter().map(|s| (s, DIM)));
    let full = hints([scope, action, save, edit, providers, exit]);
    if full.len() == 1 {
        return full;
    }
    let short_save = if save.is_empty() {
        ""
    } else {
        "Ctrl+S set default"
    };
    let brief = hints([
        scope,
        if selected == Some(true) {
            "Enter"
        } else {
            action
        },
        short_save,
        edit,
        providers,
        exit,
    ]);
    if brief.len() == 1 {
        return brief;
    }
    if h >= 16 && w >= 22 {
        return full;
    }
    let (action, save) = match selected {
        Some(true) => ("Enter", "Ctrl+S save"),
        Some(false) => ("Unavailable", ""),
        None => ("", ""),
    };
    let edit = if edit.is_empty() { "" } else { "Ctrl+E edit" };
    let compact = hints([scope, action, save, edit, providers, "Esc"]);
    if h >= 10 && compact.len() <= 2 {
        return compact;
    }
    let short = if scope.is_empty() {
        "Ctrl+L providers · Esc"
    } else {
        "Tab · Ctrl+L providers · Esc"
    };
    let text = [short, "Ctrl+L · Esc", "Esc"]
        .into_iter()
        .find(|s| width(s, w) <= usize::from(w))
        .unwrap_or("Esc");
    vec![Row::plain(clip(text, w), DIM)]
}

pub fn hints(menu: &Menu, w: u16, h: u16) -> Vec<Row> {
    let filtered = !menu.query.is_empty();
    let tall = h >= 16 && w >= 16;
    let medium = "↑↓ · Enter · Esc close";
    let text = match menu.kind {
        MenuKind::Scoped if !tall => [
            "Enter toggle · Alt+↑↓ reorder · Ctrl+S save · Esc",
            "Enter toggle · Ctrl+S save · Esc",
            "Enter · Ctrl+S · Esc",
        ]
        .into_iter()
        .find(|s| width(s, w) <= usize::from(w))
        .unwrap_or("Enter · Esc"),
        MenuKind::Scoped if menu.parent.is_some() => {
            "Enter toggle · Ctrl+A all · Ctrl+X clear · Ctrl+P provider · Alt+↑↓ reorder · Ctrl+S save · Esc back"
        }
        MenuKind::Scoped => {
            "Enter toggle · Ctrl+A all · Ctrl+X clear · Ctrl+P provider · Alt+↑↓ reorder · Ctrl+S save · Esc close"
        }
        MenuKind::Settings
            if menu
                .picker
                .selected()
                .is_some_and(|r| r.id == Choice::SelectedModels) =>
        {
            if w < 23 {
                "Enter · Esc"
            } else if filtered {
                "Enter edit · Esc clear"
            } else {
                "Enter edit · Esc close"
            }
        }
        MenuKind::Settings if menu.picker.selected().is_none() => "Esc clear",
        MenuKind::Settings if menu.picker.selected().is_some_and(|row| !row.available) => {
            if filtered {
                "Locked · Esc clear"
            } else {
                "Locked · Esc close"
            }
        }
        MenuKind::Settings => {
            let variants: &[&str] = if filtered {
                &[
                    "↑↓ · Space/Enter toggle · Esc clear",
                    "Space/Enter toggle · Esc clear",
                    "Space toggle · Esc clear",
                    "Space toggle · Esc",
                    "Space · Esc",
                ]
            } else {
                &[
                    "Type to filter · ↑↓ · Space/Enter toggle · Esc close",
                    "Type filter · Space/Enter toggle · Esc close",
                    "Space/Enter toggle · Esc close",
                    "Space toggle · Esc close",
                    "Space toggle · Esc",
                    "Space · Esc",
                ]
            };
            variants
                .iter()
                .copied()
                .find(|s| width(s, w) <= usize::from(w))
                .unwrap_or("Esc")
        }
        MenuKind::Model => return model_hints(menu, w, h),
        MenuKind::Thinking if !tall => [
            "Enter select · Ctrl+S save as default · Esc close",
            "Enter · Ctrl+S save · Esc close",
            "Ctrl+S save · Esc close",
            "Ctrl+S · Esc",
            "Esc",
        ]
        .into_iter()
        .find(|s| width(s, w) <= usize::from(w))
        .unwrap_or("Esc"),
        MenuKind::Thinking if w < 22 => "Enter select · Ctrl+S save · Esc close",
        MenuKind::Thinking => "Enter select · Ctrl+S save as default · Esc close",
        MenuKind::Manage => "Enter choose · Esc back",
        MenuKind::Providers if menu.picker.selected().is_none() => "Esc",
        MenuKind::Providers
            if menu
                .picker
                .selected()
                .is_some_and(|r| r.id == Choice::AddProvider) =>
        {
            if menu.parent.is_some() {
                "Enter add · Esc back"
            } else {
                "Enter add · Esc close"
            }
        }
        MenuKind::Providers if menu.parent.is_some() => "Enter manage · Esc back",
        MenuKind::Providers => "Enter manage · Esc close",
        MenuKind::Sessions if !tall => "Tab scope · Ctrl+S sort · Esc",
        MenuKind::Sessions if w < 20 => {
            "Ctrl+S sort · Tab scope · Ctrl+N named · Ctrl+P path · Enter · Esc"
        }
        MenuKind::Sessions => {
            "Ctrl+S sort · Tab scope · Ctrl+N named · Ctrl+P path · ↑↓ · Enter · Esc close"
        }
        MenuKind::Commands => "Enter inspect · Esc back",
        MenuKind::Changes => "Enter inspect · Ctrl+R revise · Esc back",
        MenuKind::Prompts if w < 45 => "Enter recall · Esc cancel",
        MenuKind::Prompts => "Ctrl+R older · ↑↓ · Enter recall · Esc cancel",
        MenuKind::Help | MenuKind::SessionInfo if !tall && w < 42 => "↑↓/PgUp/PgDn · Esc close",
        MenuKind::Help | MenuKind::SessionInfo => "Type to filter · ↑↓/PgUp/PgDn · Esc close",
        _ if menu.picker.selected().is_none() => "Esc close",
        _ => {
            let full = if filtered {
                medium
            } else {
                "Type to filter · ↑↓ · Enter · Esc close"
            };
            if tall {
                full
            } else {
                [full, medium, "Enter · Esc close", "Esc close", "Esc"]
                    .into_iter()
                    .find(|s| width(s, w) <= usize::from(w))
                    .unwrap_or("Esc")
            }
        }
    };
    if !tall && width(text, w) > usize::from(w) {
        let short = match menu.kind {
            MenuKind::Sessions => "Tab scope · Esc",
            MenuKind::Help | MenuKind::SessionInfo => "↑↓ · Esc",
            MenuKind::Scoped => "Enter · Esc",
            _ => "Esc",
        };
        let hint = if width(short, w) <= usize::from(w) {
            short
        } else {
            "Esc"
        };
        vec![Row::plain(clip(hint, w), DIM)]
    } else if tall && width(text, w) > usize::from(w) {
        wrap(w, text.split(" · ").map(|s| (s, DIM)))
    } else {
        vec![Row::plain(clip(text, w), DIM)]
    }
}

#[derive(Clone, Copy)]
enum Context {
    Window { used: Option<u64>, win: u64 },
    Used(u64),
}

impl Context {
    fn label(self) -> String {
        match self {
            Self::Window { used, win } => {
                format!("{}/{}", used.map_or_else(|| "?".into(), count), count(win))
            }
            Self::Used(used) => count(used),
        }
    }

    fn percent(self) -> Option<f64> {
        match self {
            Self::Window {
                used: Some(used),
                win,
            } => Some(100.0 * used as f64 / win as f64),
            _ => None,
        }
    }

    fn status(self) -> (String, Style) {
        let label = self.label();
        if matches!(self, Self::Used(_)) {
            return (format!("ctx {label}"), DIM);
        }
        match self.percent() {
            Some(pct) if pct > 0.0 => {
                let style = if pct > 90.0 {
                    ERR
                } else if pct > 70.0 {
                    WARN
                } else {
                    DIM
                };
                (format!("{label} {pct:.0}%"), style)
            }
            _ => (label, DIM),
        }
    }
}

fn wrap<'a>(w: u16, fields: impl Iterator<Item = (&'a str, Style)>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut row = Row::default();
    for (s, style) in fields.filter(|(s, _)| !s.is_empty()) {
        let s = clip(s, w);
        if !row.spans.is_empty() && cols(&row, w) + 3 + width(&s, w) > usize::from(w) {
            rows.push(std::mem::take(&mut row));
        }
        append(&mut row, &s, style);
    }
    if !row.spans.is_empty() {
        rows.push(row);
    }
    rows
}

fn stack(
    w: u16,
    limit: usize,
    mut rows: Vec<Row>,
    mut usage: Vec<Row>,
    model: &str,
    right: &str,
) -> Vec<Row> {
    // Keep the workspace, context and model ahead of extra badges and telemetry.
    let shared = rows.len() + usage.len() <= limit
        && usage
            .last()
            .or(rows.last())
            .is_some_and(|row| fits(row, right, w));
    let room = limit - usize::from(!right.is_empty() && !shared);
    if rows.len() + usage.len() == room + 1
        && let (Some(last), Some(first)) = (rows.last_mut(), usage.first())
        && cols(last, w) + 3 + cols(first, w) <= usize::from(w)
    {
        last.push(" · ", DIM);
        last.spans.extend(usage.remove(0).spans);
    }
    rows.truncate(room.saturating_sub(usage.len()).max(1));
    usage.truncate(room - rows.len());
    rows.extend(usage);
    if !right.is_empty() {
        if let Some(last) = rows.last_mut()
            && fits(last, right, w)
        {
            *last = split(std::mem::take(last), right, w);
        } else {
            rows.push(split(Row::default(), &clip_model(model, right, w), w));
        }
    }
    rows
}

fn clip_model(model: &str, right: &str, w: u16) -> String {
    if width(right, w) <= usize::from(w) {
        return right.into();
    }
    let suffix = &right[model.len()..];
    let room = usize::from(w).saturating_sub(width(suffix, w));
    if room >= 8 {
        format!("{}{suffix}", clip(model, room as u16))
    } else {
        clip(model, w)
    }
}

fn priority(
    w: u16,
    right: &str,
    model: &str,
    ctx: [&str; 2],
    style: Style,
    cost: Option<&str>,
) -> (Row, String) {
    for cost in cost.into_iter().chain([""]) {
        for text in ctx {
            let mut row = Row::default();
            append(&mut row, text, style);
            append(&mut row, cost, DIM);
            for right in [right, model] {
                if fits(&row, right, w) {
                    return (row, right.into());
                }
            }
            let room = usize::from(w).saturating_sub(cols(&row, w) + 2);
            if room >= 8 {
                return (row, clip(model, room as u16));
            }
        }
    }
    (
        Row::default(),
        clip(if model.is_empty() { ctx[0] } else { model }, w),
    )
}

fn append(row: &mut Row, text: &str, style: Style) {
    if !text.is_empty() {
        if !row.spans.is_empty() {
            row.push(" · ", DIM);
        }
        row.push(text, style);
    }
}

fn cols(row: &Row, w: u16) -> usize {
    width(&row.text(), w)
}

fn fits(left: &Row, right: &str, w: u16) -> bool {
    let gap = usize::from(!left.spans.is_empty() && !right.is_empty()) * 2;
    cols(left, w) + gap + width(right, w) <= usize::from(w)
}

fn split(mut left: Row, right: &str, w: u16) -> Row {
    if !right.is_empty() {
        let pad = usize::from(w) - width(right, w) - cols(&left, w);
        left.push(&" ".repeat(pad), DIM);
        left.push(right, DIM);
    }
    left
}

fn single_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests;
