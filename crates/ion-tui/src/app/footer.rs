use std::{env, fs::File, io::Read, path::Path};

use ion_runtime::{Session, SessionSettings};
use ion_wire::Usage;

use crate::{
    display::{clip, width},
    view::{
        Row,
        style::{BRAND, DIM},
    },
};

#[derive(Default)]
pub(super) struct Footer {
    pub settings: Option<SessionSettings>,
    dir: String,
    ephemeral: bool,
    multi_provider: bool,
}

impl Footer {
    pub async fn read(
        session: &Session,
        multi_provider: bool,
    ) -> Result<Self, ion_runtime::RuntimeError> {
        let settings = session.settings().await?;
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
        usage: Option<Usage>,
        context_active: bool,
        thinking: bool,
    ) -> [Option<String>; 2] {
        let tokens = self.tokens(usage, context_active);
        let dir = (!self.dir.is_empty()).then_some(self.dir.as_str());
        let ephemeral = self.ephemeral.then_some("ephemeral");
        let thinking = thinking.then_some("thinking");
        let left = [dir, tokens.as_deref(), ephemeral, thinking]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let mut right = self.model();
        let n = usize::from(w);
        let (l, r) = (width(&left, w), width(&right, w));
        if left.is_empty() || right.is_empty() || l + 2 + r <= n {
            let line = if right.is_empty() {
                clip(&left, w)
            } else {
                let right = clip(&right, w);
                let pad = n - l - width(&right, w);
                format!("{left}{:pad$}{right}", "")
            };
            return [Some(line), None];
        }
        if h >= 8 {
            return [Some(clip(&left, w)), Some(clip(&right, w))];
        }
        if r > n {
            return [Some(clip(&right, w)), None];
        }
        let mut room = n - r;
        for text in [tokens.as_deref(), dir, ephemeral, thinking]
            .into_iter()
            .flatten()
        {
            let cols = 3 + width(text, w);
            if cols <= room {
                right.push_str(" · ");
                right.push_str(text);
                room -= cols;
            }
        }
        [Some(right), None]
    }

    fn tokens(&self, usage: Option<Usage>, context_active: bool) -> Option<String> {
        let s = self.settings.as_ref()?;
        if let Some(win) = s.context_window.filter(|&n| n != 0) {
            let n = usage
                .map(|u| u.input.saturating_add(u.output))
                .or(s.context_tokens.filter(|_| context_active))?;
            let pct = u128::from(n) * 100 / u128::from(win);
            Some(format!("{pct}%/{}", count(win)))
        } else {
            let u = usage?;
            Some(format!("↑{} ↓{}", count(u.input), count(u.output)))
        }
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

fn single_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

fn count(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{}.{}k", n / 1000, n / 100 % 10),
        _ => format!("{}k", n / 1000),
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
