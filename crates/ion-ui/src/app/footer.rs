use super::{
    StatusOptions,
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
use ion_ai::QuotaWindow;
use ion_harness::routes::is_unconfigured;
use std::{path::Path, sync::Arc};

pub(super) const PHONE: u16 = 42;

pub(super) fn workspace(cwd: &Path, branch: Option<String>) -> String {
    let dir = cwd.file_name().unwrap_or(cwd.as_os_str());
    let suffix = branch.map_or_else(String::new, |b| format!(" ({b})"));
    single_line(&format!("{}{suffix}", dir.to_string_lossy()))
}

impl Snapshot {
    pub fn lines(
        &self,
        w: u16,
        h: u16,
        usage: &SessionUsage,
        opts: StatusOptions,
        editable: usize,
    ) -> Vec<Row> {
        // Accepted steers belong to the transcript, never the recall hint.
        let queue = (editable > 0).then(|| format!("{editable} queued"));
        let unsent = (editable > 0).then(|| format!("{editable} unsent"));
        if let Some(settings) = self.settings.as_ref().filter(|s| s.peer_id.is_some()) {
            let owner = format!("ACP · {}", single_line(&settings.model.provider.0));
            let full = format!("{owner}/{}", single_line(&settings.model.model.0));
            let label = if width(&full, w) <= usize::from(w) {
                full
            } else if w >= 7 {
                clip(&owner, w)
            } else {
                clip("ACP", w)
            };
            let mut left = Row::default();
            add_fitting(
                &mut left,
                [
                    unsent.as_deref(),
                    Some(self.dir.as_str()),
                    self.ephemeral.then_some("ephemeral"),
                ],
                width(&label, w),
                w,
            );
            let mut lines = Vec::new();
            if editable > 0 && h >= 10 {
                lines.push(Row::plain(clip("Alt+↑ restore unsent", w), DIM));
            }
            lines.push(align(left, Row::plain(label, DIM), w));
            return lines;
        }
        let ctx = self.context(usage);
        let (model, right, qualified) = self.model();
        let full = qualified.as_deref().unwrap_or(&right);
        let (mut context, style) = ctx.map_or_else(|| (String::new(), DIM), Context::status);
        let manual = self.settings.as_ref().is_some_and(|s| !s.auto_compact);
        if manual {
            context.push_str(if context.is_empty() {
                "manual"
            } else {
                " (manual)"
            });
        }
        let subscription = self.settings.as_ref().and_then(|s| s.quota.as_ref());
        let cost = match subscription {
            Some(feed) => quota_label(&feed.latest(), unix_now()),
            None => usage.cost_label(),
        };
        let tokens = opts.show_tokens.then(|| usage.tokens_label()).flatten();
        let cache = usage
            .last
            .filter(|_| opts.show_cache_hit)
            .and_then(usage::cache_hit)
            .map(|pct| format!("CH{pct:.1}%"));
        let ttft = usage
            .ttft
            .filter(|_| opts.show_ttft)
            .map(|t| format!("{:.2}s", t.as_secs_f64()));
        let tps = usage
            .tps
            .filter(|_| opts.show_tps)
            .map(|n| format!("{n:.1} tok/s"));
        // Give unsent input priority over optional telemetry. On phones the
        // action can need its own row; don't displace the editor on tiny screens.
        let restore = |left: &mut Row, right: &Row| {
            let hint = "Alt+↑ restore unsent";
            if editable == 0 || width(hint, w) > usize::from(w) {
                return None;
            }
            let mut combined = left.clone();
            append(&mut combined, hint, DIM);
            if fits(&combined, &right.text(), w) {
                *left = combined;
                None
            } else {
                (h >= 10).then(|| Row::plain(hint, DIM))
            }
        };
        let metrics = [
            cost.as_deref(),
            tokens.as_deref(),
            cache.as_deref(),
            ttft.as_deref(),
            tps.as_deref(),
        ];
        let access = self.access.map(|access| match access {
            ion_harness::Access::ReadOnly => ("read-only", "RO"),
            ion_harness::Access::WorkspaceWrite => ("workspace-write", "WS"),
            ion_harness::Access::FullAccess => ("full-access", "host"),
        });
        let ephemeral = self.ephemeral.then_some("ephemeral");
        let name = self
            .name
            .as_deref()
            .map(single_line)
            .map(|s| clip(&s, w / 3));
        let mut workspace = Row::default();
        for field in [Some(self.dir.as_str()), name.as_deref()]
            .into_iter()
            .chain([access.map(|(label, _)| label), ephemeral, queue.as_deref()])
            .flatten()
        {
            append(&mut workspace, field, DIM);
        }
        // Budget for the fields before the first usage report so streaming
        // updates don't move the composer. Leave a visible gutter on wide rows.
        let context_room = if (h < 10 || workspace.spans.is_empty()) && ctx.is_none() {
            0
        } else {
            14 + 9 * usize::from(manual)
        };
        let budget = cols(&workspace, w)
            + width(full, w)
            + if h < 10 { 2 } else { 8 }
            + if subscription.is_some() {
                38
            } else if self.meta.pricing.is_some() {
                10
            } else {
                0
            }
            + if opts.show_tokens { 16 } else { 0 }
            + if opts.show_cache_hit { 11 } else { 0 }
            + if opts.show_ttft { 10 } else { 0 }
            + if opts.show_tps { 15 } else { 0 }
            + context_room.max(width(&context, w) + 3 * usize::from(!context.is_empty()));
        let mut status = Row::default();
        append(&mut status, &context, style);
        if budget <= usize::from(w) && (w > PHONE || editable == 0) {
            append(&mut status, full, DIM);
            let hint = restore(&mut workspace, &status);
            add_fitting(&mut workspace, metrics, cols(&status, w), w);
            return hint
                .into_iter()
                .chain([align(workspace, status, w)])
                .collect();
        }
        // Compact layout allocates the operating state and model first. The
        // restore hint gets a separate row when needed.
        // Leave room for the live command tail even when the access badge
        // makes the normal workspace row too wide.
        let single = h < 8 || (h < 10 && access.is_some() && editable == 0);
        let mut details = badges(
            w,
            access,
            unsent.as_deref(),
            if single { width(&model, w).min(6) } else { 0 },
        );
        if single {
            if details.spans.is_empty() {
                let (left, label) = priority(w, &right, &model, &context, style, cost.as_deref());
                return vec![align(left, Row::plain(label, DIM), w)];
            }
            let room = w.saturating_sub(cols(&details, w) as u16 + 2);
            let label = clip_model(&model, &right, room);
            return vec![align(details, Row::plain(label, DIM), w)];
        }
        if !fits(&details, &context, w) {
            status = Row::default();
        }
        let mut label = full.to_owned();
        if !details.spans.is_empty() || !fits(&workspace, full, w) {
            workspace = Row::plain(clip(&self.dir, w), DIM);
            if !fits(&workspace, full, w) {
                label = right.clone();
            }
            if !fits(&workspace, &label, w) {
                label = clip_model(&model, &right, w);
                workspace = Row::plain(
                    clip(&self.dir, w.saturating_sub(width(&label, w) as u16 + 2)),
                    DIM,
                );
            }
            add_fitting(&mut details, [ephemeral], cols(&status, w), w);
        }
        let hint = restore(&mut details, &status);
        add_fitting(&mut details, metrics, cols(&status, w), w);
        if details.spans.is_empty() && status.spans.is_empty() {
            // Unknown window before the first usage report: keep the reserved
            // row useful without inventing a token count.
            if h >= 10 && !workspace.spans.is_empty() && !full.is_empty() {
                let label = if width(full, w) <= usize::from(w) {
                    full.to_owned()
                } else {
                    clip_model(&model, &right, w)
                };
                return vec![workspace, align(Row::default(), Row::plain(label, DIM), w)];
            }
            return vec![align(workspace, Row::plain(label, DIM), w)];
        }
        let top = align(workspace, Row::plain(label, DIM), w);
        hint.into_iter()
            .chain([top, align(details, status, w)])
            .collect()
    }

    pub fn stats(&self, u: &SessionUsage) -> String {
        if let Some(peer) = self.peer() {
            return format!("External ACP agent · {peer} manages tools and context");
        }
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
        if let Some(feed) = self.settings.as_ref().and_then(|s| s.quota.as_ref()) {
            if let Some(label) = quota_label(&feed.latest(), unix_now()) {
                out.push(format!("Subscription remaining (resets in) {label}"));
            }
        } else if u.totals != Default::default() {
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

fn add_fitting<const N: usize>(row: &mut Row, fields: [Option<&str>; N], reserved: usize, w: u16) {
    for field in fields.into_iter().flatten() {
        let separator = if row.spans.is_empty() { 0 } else { 3 };
        let gap = if reserved == 0 { 0 } else { 2 };
        if cols(row, w) + separator + width(field, w) + reserved + gap <= usize::from(w) {
            append(row, field, DIM);
        }
    }
}

fn clip_model(model: &str, right: &str, w: u16) -> String {
    if width(right, w) <= usize::from(w) {
        return right.into();
    }
    if width(model, w) <= usize::from(w) {
        return model.into();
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

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Default)]
pub(super) struct QuotaRefresh {
    snapshot: Option<Arc<[QuotaWindow]>>,
    next: Option<u64>,
}

impl QuotaRefresh {
    pub(super) fn changed(&mut self, session: &Snapshot) -> bool {
        let feed = session.settings.as_ref().and_then(|s| s.quota.as_ref());
        self.update(feed.map(|f| f.latest()), unix_now)
    }

    fn update(
        &mut self,
        snapshot: Option<Arc<[QuotaWindow]>>,
        clock: impl FnOnce() -> u64,
    ) -> bool {
        let Some(windows) = snapshot else {
            self.next = None;
            return self.snapshot.take().is_some();
        };
        // Compare the current snapshot, not a subscription retained from a
        // previous provider. An empty or expired snapshot has no deadline.
        let same = self
            .snapshot
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &windows));
        if same && self.next.is_none() {
            return false;
        }
        let now = clock();
        if same && self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = windows
            .iter()
            .filter_map(|w| countdown(w, now).map(|(_, next)| next))
            .min();
        self.snapshot = Some(windows);
        true
    }
}

// Minutes are rounded up. Day labels omit minutes, so they change only
// when the rounded count falls below the displayed whole hour.
fn countdown(window: &QuotaWindow, now: u64) -> Option<(u64, u64)> {
    let seconds = window.reset_unix.saturating_sub(now);
    if seconds == 0 || seconds > u64::from(window.minutes) * 60 + 60 {
        return None;
    }
    let mins = seconds.div_ceil(60);
    let first = if mins >= 1440 { mins / 60 * 60 } else { mins };
    Some((mins, window.reset_unix - (first - 1) * 60))
}

fn quota_label(quota: &[QuotaWindow], now: u64) -> Option<String> {
    let mut parts = Vec::new();
    for window in quota {
        let Some((mins, _)) = countdown(window, now) else {
            continue;
        };
        let duration = match window.minutes {
            10080 => "wk".to_owned(),
            m if m.is_multiple_of(1440) => format!("{}d", m / 1440),
            m if m.is_multiple_of(60) => format!("{}h", m / 60),
            m => format!("{m}m"),
        };
        let reset = if mins >= 1440 {
            format!("{}d{}h", mins / 1440, mins % 1440 / 60)
        } else if mins >= 60 {
            format!("{}h{:02}m", mins / 60, mins % 60)
        } else {
            format!("{mins}m")
        };
        parts.push(format!(
            "{duration} {:.0}% ({reset})",
            100.0 - window.used_percent
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn badges(w: u16, access: Option<(&str, &str)>, count: Option<&str>, model: usize) -> Row {
    if access.is_none() && count.is_none() {
        return Row::default();
    }
    let count = count.unwrap_or_default();
    let room = usize::from(w).saturating_sub(model + 2 * usize::from(model != 0));
    let Some((full, short)) = access else {
        return Row::plain(clip(count, room as u16), DIM);
    };
    for (label, gap) in [(full, " · "), (full, " "), (short, " ")] {
        let gap = if count.is_empty() { "" } else { gap };
        let text = format!("{label}{gap}{count}");
        if width(&text, w) <= room {
            return Row::plain(text, DIM);
        }
    }
    Row::plain(clip(&format!("{short} {count}"), room as u16), DIM)
}

fn priority(
    w: u16,
    right: &str,
    model: &str,
    text: &str,
    style: Style,
    cost: Option<&str>,
) -> (Row, String) {
    let mut row = Row::default();
    append(&mut row, text, style);
    if fits(&row, right, w) {
        add_fitting(&mut row, [cost], width(right, w), w);
        return (row, right.into());
    }
    if model.is_empty() {
        return (row.clipped(w), String::new());
    }
    let label = clip_model(model, right, w);
    if !fits(&row, &label, w) {
        row = Row::default();
    }
    (row, label)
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

fn align(mut left: Row, right: Row, w: u16) -> Row {
    let n = cols(&right, w);
    if n > usize::from(w) {
        return Row::plain(clip(&right.text(), w), DIM);
    }
    if n > 0 {
        let pad = usize::from(w).saturating_sub(n + cols(&left, w));
        left.push(&" ".repeat(pad), DIM);
        left.spans.extend(right.spans);
    }
    left
}

fn single_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests;
