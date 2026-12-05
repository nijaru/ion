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
    label: String,
}

impl Footer {
    pub async fn read(session: &Session) -> Result<Self, ion_runtime::RuntimeError> {
        let settings = session.settings().await?;
        let label = if session.history_path().is_some() {
            session
                .id()
                .0
                .rsplit('-')
                .next()
                .unwrap_or(&session.id().0)
                .chars()
                .take(8)
                .collect()
        } else {
            "ephemeral".into()
        };
        Ok(Self {
            settings: Some(settings),
            label,
        })
    }

    pub fn header(&self) -> Row {
        let mut row = Row::plain("ion", BRAND);
        if let Some(s) = &self.settings {
            let cwd = s
                .cwd
                .file_name()
                .unwrap_or(s.cwd.as_os_str())
                .to_string_lossy();
            row.push(
                &format!(" · {}/{} · {cwd}", s.model.provider.0, s.model.model.0),
                DIM,
            );
        }
        row
    }

    pub fn paint_line(&self, w: u16, usage: Option<Usage>, thinking: bool) -> String {
        let mut out = String::new();
        if let Some(s) = &self.settings {
            let model = format!("{}/{}", s.model.provider.0, s.model.model.0);
            if width(&model, w) > usize::from(w) {
                return clip(&model, w);
            }
            out = model;
            if let Some(effort) = s.effort {
                append(&mut out, effort.label(), w);
            }
            let cwd = s
                .cwd
                .file_name()
                .unwrap_or(s.cwd.as_os_str())
                .to_string_lossy();
            let tokens = if let Some(win) = s.context_window.filter(|&n| n != 0) {
                usage.map_or_else(
                    || {
                        s.context_tokens.map_or_else(
                            || format!("ctx —/{}", count(win)),
                            |n| format!("ctx ~{}%", n.saturating_mul(100) / win),
                        )
                    },
                    |u| {
                        format!(
                            "ctx {}%",
                            u.input.saturating_add(u.output).saturating_mul(100) / win
                        )
                    },
                )
            } else {
                usage.map_or_else(String::new, |u| {
                    format!("in/out {}/{}", count(u.input), count(u.output))
                })
            };
            append(&mut out, &tokens, w);
            append(&mut out, &cwd, w);
            append(&mut out, &self.label, w);
        }
        if thinking {
            append(&mut out, "[thinking shown]", w);
        }
        for hint in ["Ctrl+O details · /help", "Ctrl+O · /help", "/help"] {
            if append(&mut out, hint, w) {
                break;
            }
        }
        out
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

fn append(out: &mut String, text: &str, w: u16) -> bool {
    let sep = if out.is_empty() { "" } else { " · " };
    if text.is_empty() || width(out, w) + sep.chars().count() + width(text, w) > usize::from(w) {
        return false;
    }
    out.push_str(sep);
    out.push_str(text);
    true
}

fn count(n: u64) -> String {
    if n >= 1000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}
