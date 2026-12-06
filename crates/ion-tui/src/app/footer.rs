use std::{env, fs::File, io::Read, path::Path};

use ion_runtime::{Session, SessionSettings};

use super::{
    ModelMeta, TuiHost,
    usage::{self, SessionUsage},
};
use crate::{
    Style,
    display::{clip, width},
    view::{
        Row,
        style::{BRAND, DIM, ERR, WARN},
    },
};

#[derive(Default)]
pub(super) struct Footer {
    pub settings: Option<SessionSettings>,
    pub meta: ModelMeta,
    dir: String,
    ephemeral: bool,
    pub multi_provider: bool,
}

impl Footer {
    pub async fn read(
        session: &Session,
        host: &impl TuiHost,
        multi_provider: bool,
    ) -> Result<Self, ion_runtime::RuntimeError> {
        let settings = session.settings().await?;
        let meta = host.model_meta(&settings.model);
        let cwd = settings.cwd.clone();
        let branch = tokio::task::spawn_blocking(move || branch(&cwd))
            .await
            .ok()
            .flatten();
        let home = env::var_os("HOME");
        let dir = if home.as_deref().map(Path::new) == Some(settings.cwd.as_path()) {
            "~".into()
        } else {
            settings
                .cwd
                .file_name()
                .unwrap_or(settings.cwd.as_os_str())
                .to_string_lossy()
        };
        let dir = match branch {
            Some(branch) => format!("{dir} ({branch})"),
            None => dir.into_owned(),
        };
        Ok(Self {
            settings: Some(settings),
            meta,
            dir: single_line(&dir),
            ephemeral: session.history_path().is_none(),
            multi_provider,
        })
    }

    pub fn header() -> Row {
        let mut row = Row::plain("ion", BRAND);
        row.push(concat!(" v", env!("CARGO_PKG_VERSION")), DIM);
        row
    }

    pub fn lines(
        &self,
        w: u16,
        h: u16,
        usage: &SessionUsage,
        context_active: bool,
        thinking: bool,
    ) -> [Option<Row>; 2] {
        let ws = [
            (!self.dir.is_empty()).then_some(self.dir.as_str()),
            self.ephemeral.then_some("ephemeral"),
            thinking.then_some("thinking"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let right = self.model();
        let parts = self.stats(usage);
        let ctx = self.context(usage, context_active);
        let mut stats = Row::default();
        for text in &parts {
            append(&mut stats, " ", text, DIM);
        }
        if let Some((text, style)) = &ctx {
            append(&mut stats, " ", text, *style);
        }

        let mut left = Row::default();
        left.push(&ws, DIM);
        if !ws.is_empty() && !stats.spans.is_empty() {
            left.push(" · ", DIM);
        }
        for span in &stats.spans {
            left.push(&span.text, span.style);
        }
        let sep = if left.spans.is_empty() || right.is_empty() {
            0
        } else {
            2
        };
        if cols(&left, w) + sep + width(&right, w) <= usize::from(w) {
            return [Some(split(left, &right, w)), None];
        }
        let room =
            usize::from(w).saturating_sub(width(&right, w) + usize::from(!right.is_empty()) * 2);
        if h >= 8 && !ws.is_empty() {
            let stats = if ctx.is_some() && cols(&stats, w) > room {
                priority(w, room, ctx.as_ref(), &parts, "")
            } else {
                stats
            };
            return [
                Some(Row::plain(clip(&ws, w), DIM)),
                Some(split(stats, &right, w)),
            ];
        }
        let left = priority(w, room, ctx.as_ref(), &parts, &ws);
        [Some(split(left, &right, w)), None]
    }

    fn stats(&self, u: &SessionUsage) -> Vec<String> {
        let mut parts = Vec::new();
        let t = u.totals;
        if t != Default::default() {
            parts.push(format!("↑{}", count(t.input)));
            parts.push(format!("↓{}", count(t.output)));
            if t.cache_read > 0 {
                parts.push(format!("R{}", count(t.cache_read)));
            }
            if t.cache_write > 0 {
                parts.push(format!("W{}", count(t.cache_write)));
            }
            if let Some(pct) = u.last.and_then(usage::cache_hit) {
                parts.push(format!("CH{pct:.0}%"));
            }
        }
        if u.cost_usd > 0.0 || self.meta.pricing.is_some() {
            parts.push(format!("${:.3}", u.cost_usd));
        }
        parts
    }

    fn context(&self, u: &SessionUsage, active: bool) -> Option<(String, Style)> {
        let s = self.settings.as_ref()?;
        let used = u
            .last
            .map(usage::context)
            .or(s.context_tokens.filter(|&n| active || n > 0));
        let Some(win) = s
            .context_window
            .or(self.meta.context_window)
            .filter(|&n| n > 0)
        else {
            return used.map(|n| (format!("ctx {}", count(n)), DIM));
        };
        let auto = if s.auto_compact { " (auto)" } else { "" };
        if u.compacted && used.is_none() {
            return Some((format!("?/{}{auto}", count(win)), DIM));
        }
        let pct = 100.0 * used.unwrap_or(0) as f64 / win as f64;
        let style = if pct > 90.0 {
            ERR
        } else if pct > 70.0 {
            WARN
        } else {
            DIM
        };
        Some((format!("{pct:.1}%/{}{auto}", count(win)), style))
    }

    fn model(&self) -> String {
        let Some(s) = &self.settings else {
            return String::new();
        };
        let mut model = if self.multi_provider {
            format!("{}/{}", s.model.provider.0, s.model.model.0)
        } else {
            s.model.model.0.clone()
        };
        if let Some(effort) = s.effort {
            model.push_str(" · ");
            model.push_str(effort.label());
        }
        single_line(&model)
    }

    pub fn hints_line(w: u16, filterable: bool) -> String {
        let full = if filterable {
            "Type to filter · ↑↓ · Enter · Esc close"
        } else {
            "↑↓ select · Enter confirm · Esc close"
        };
        [
            full,
            "↑↓ · Enter · Esc close",
            "Enter · Esc close",
            "Esc close",
            "Esc",
        ]
        .into_iter()
        .find(|s| width(s, w) <= usize::from(w))
        .map_or_else(|| clip("Esc", w), str::to_owned)
    }
}

fn priority(w: u16, room: usize, ctx: Option<&(String, Style)>, parts: &[String], ws: &str) -> Row {
    let mut row = Row::default();
    if let Some((text, style)) = ctx {
        let short = text.trim_end_matches(" (auto)");
        let pct = short.split_once('/').map_or(short, |(pct, _)| pct);
        if let Some(text) = [text.as_str(), short, pct]
            .into_iter()
            .find(|s| width(s, w) <= room)
        {
            row.push(text, *style);
        }
    }
    for (text, sep) in parts.iter().map(|s| (s.as_str(), " ")).chain([(ws, " · ")]) {
        let pad = if row.spans.is_empty() {
            0
        } else {
            width(sep, w)
        };
        if cols(&row, w) + pad + width(text, w) <= room {
            append(&mut row, sep, text, DIM);
        }
    }
    row
}

fn append(row: &mut Row, sep: &str, text: &str, style: Style) {
    if !text.is_empty() {
        if !row.spans.is_empty() {
            row.push(sep, DIM);
        }
        row.push(text, style);
    }
}

fn cols(row: &Row, w: u16) -> usize {
    width(&row.text(), w)
}

fn split(mut left: Row, right: &str, w: u16) -> Row {
    if right.is_empty() {
        return left.clipped(w);
    }
    let right = clip(right, w);
    let room = usize::from(w) - width(&right, w);
    let cap = room.saturating_sub(2);
    if cols(&left, w) > cap {
        left = left.clipped(cap as u16);
        if cols(&left, w) > cap {
            left = Row::plain("…", DIM);
        }
    }
    left.push(&" ".repeat(room - cols(&left, w)), DIM);
    left.push(&right, DIM);
    left
}

fn single_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

fn count(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{:.1}k", n as f64 / 1_000.0),
        10_000..1_000_000 => format!("{:.0}k", n as f64 / 1_000.0),
        1_000_000..10_000_000 => format!("{:.1}M", n as f64 / 1_000_000.0),
        _ => format!("{:.0}M", n as f64 / 1_000_000.0),
    }
}

fn branch(cwd: &Path) -> Option<String> {
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        let Ok(meta) = git.metadata() else { continue };
        let head = if meta.is_dir() {
            git.join("HEAD")
        } else {
            let link = git_text(&git)?;
            dir.join(link.trim().strip_prefix("gitdir: ")?).join("HEAD")
        };
        let text = git_text(&head)?;
        let text = text.trim();
        return if let Some(name) = text
            .strip_prefix("ref: refs/heads/")
            .filter(|s| !s.is_empty())
        {
            Some(name.into())
        } else if matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(text[..7].into())
        } else {
            None
        };
    }
    None
}

fn git_text(path: &Path) -> Option<String> {
    const LIMIT: u64 = 8192;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
}

#[cfg(test)]
mod tests;
