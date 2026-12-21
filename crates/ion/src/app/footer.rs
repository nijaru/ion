use super::{
    StatusOptions,
    host::is_unconfigured,
    session::Snapshot,
    usage::{self, SessionUsage, count},
};
use crate::{
    Style,
    display::{clip, width},
    view::{
        Row,
        style::{DIM, ERR, WARN},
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
        queued: usize,
    ) -> Vec<Row> {
        let queue = (queued > 0).then(|| format!("{queued} queued"));
        let ctx = self.context(usage);
        let window = matches!(ctx, Some(Context::Window { .. }));
        let badges = [
            self.read_only.then_some("read-only"),
            self.ephemeral.then_some("ephemeral"),
            self.settings
                .as_ref()
                .is_some_and(|s| !window && !s.auto_compact)
                .then_some("no-compact"),
            queue.as_deref(),
        ];
        let (model, right, qualified) = self.model();
        let (short, style) = ctx.map_or_else(|| (String::new(), DIM), Context::status);
        let text = match &self.settings {
            Some(s) if window => {
                format!("{short} ({})", if s.auto_compact { "auto" } else { "off" })
            }
            _ => short.clone(),
        };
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
            for label in qualified.as_deref().into_iter().chain([right.as_str()]) {
                if fits(&left, label, w) {
                    return vec![split(left, label, w)];
                }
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
                qualified.as_deref(),
            );
        }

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

    fn model(&self) -> (String, String, Option<String>) {
        let Some(s) = &self.settings else {
            return Default::default();
        };
        if !s.model_available {
            return ("no model".into(), "no model".into(), None);
        }
        let model = single_line(&s.model.model.0);
        let level = super::commands::effort(s.effort);
        let speed = if self.meta.fast { " · Fast" } else { "" };
        let right = format!("{model} · {level}{speed}");
        let qualified = (!is_unconfigured(&s.model))
            .then(|| format!("{}/{right}", single_line(&s.model.provider.0)));
        (model, right, qualified)
    }
}
pub(super) use crate::view::header;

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
        let Self::Window { win, .. } = self else {
            return (format!("{} tokens", self.label()), DIM);
        };
        let Some(pct) = self.percent() else {
            return (format!("?/{}", count(win)), DIM);
        };
        let style = if pct > 90.0 {
            ERR
        } else if pct > 70.0 {
            WARN
        } else {
            DIM
        };
        (format!("{pct:.1}%/{}", count(win)), style)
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
    qualified: Option<&str>,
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
            let label = qualified.filter(|s| fits(last, s, w)).unwrap_or(right);
            *last = split(std::mem::take(last), label, w);
        } else {
            let label = qualified
                .filter(|s| width(s, w) <= usize::from(w))
                .map_or_else(|| clip_model(model, right, w), str::to_owned);
            rows.push(Row::plain(label, DIM));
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
        format!(
            "{}{suffix}",
            super::model_list::elide_model(model, room as u16)
        )
    } else {
        super::model_list::elide_model(model, w)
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
    let suffix = if right.len() > model.len() {
        &right[model.len()..]
    } else {
        ""
    };
    let suffix_w = width(suffix, w);
    for cost in cost.into_iter().chain([""]) {
        for text in ctx {
            let mut row = Row::default();
            append(&mut row, text, style);
            append(&mut row, cost, DIM);
            if fits(&row, right, w) {
                return (row, right.into());
            }
            let room = usize::from(w).saturating_sub(cols(&row, w) + 2);
            if !model.is_empty() && !suffix.is_empty() && room >= 8 + suffix_w {
                return (row, clip_model(model, right, room as u16));
            }
        }
    }
    for text in ctx {
        let mut row = Row::default();
        append(&mut row, text, style);
        if fits(&row, model, w) {
            return (row, model.into());
        }
        let room = usize::from(w).saturating_sub(cols(&row, w) + 2);
        if text == ctx[1] && !model.is_empty() && room >= 8 {
            return (row, super::model_list::elide_model(model, room as u16));
        }
    }
    (
        Row::default(),
        if model.is_empty() {
            clip(ctx[0], w)
        } else {
            clip_model(model, right, w)
        },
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
        if left.spans.is_empty() {
            return Row::plain(right, DIM);
        }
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
