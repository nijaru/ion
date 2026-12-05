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
        if thinking {
            let hint = "[thinking shown]";
            let n = width(hint, w) as u16;
            let other = self.line(w.saturating_sub(n + 3), usage);
            if other.is_empty() {
                clip(hint, w)
            } else {
                format!("{other} · {hint}")
            }
        } else {
            self.line(w, usage)
        }
    }

    pub fn line(&self, w: u16, usage: Option<Usage>) -> String {
        let mut out = String::new();
        if let Some(s) = &self.settings {
            let mut model = format!("{}/{}", s.model.provider.0, s.model.model.0);
            if let Some(effort) = s.effort {
                model.push_str(" · ");
                model.push_str(effort.label());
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
            let suffix = if tokens.is_empty() {
                String::new()
            } else {
                format!(" · {tokens}")
            };
            let rest = format!(" · {}{suffix}", self.label);
            let space = usize::from(w).saturating_sub(width(&rest, w) + 3);
            let cwd = clip(&cwd, u16::try_from(space / 3).unwrap_or(w));
            let rest = format!(" · {cwd}{rest}");
            let left = usize::from(w).saturating_sub(width(&rest, w));
            out = format!("{}{rest}", clip(&model, u16::try_from(left).unwrap_or(w)));
        }
        let hint = "Ctrl+O details · /help";
        for hint in [hint, "/help"] {
            let sep = if out.is_empty() { "" } else { " · " };
            if width(&out, w) + width(sep, w) + width(hint, w) <= usize::from(w) {
                out.push_str(sep);
                out.push_str(hint);
                break;
            }
        }
        clip(&out, w)
    }
}

fn count(n: u64) -> String {
    if n >= 1000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}
