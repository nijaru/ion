use ion_core::{ItemKind, ToolStatus, transcript::ImageInfo};

use crate::{
    Style,
    display::{spans, width},
};

use super::{
    artifact::Preview,
    row::{Row, Rows},
    style::{ACCENT, BOLD, DIM, ERR, OK, WARN},
};

pub(super) fn image(img: &ImageInfo) -> String {
    let size = if img.bytes < 1024 {
        format!("{} B", img.bytes)
    } else {
        format!("{} KiB", img.bytes.div_ceil(1024))
    };
    format!("[image: {}, {size}]", img.media_type)
}

pub(super) fn render(kind: &ItemKind, w: u16, detail: bool, captured: Option<&Preview>) -> Rows {
    let ItemKind::Tool {
        tool,
        status,
        preview,
        artifact,
        target,
        images,
        ..
    } = kind
    else {
        return Rows::default();
    };
    let mut out = Rows::default();
    let color = match status {
        ToolStatus::Ok => OK,
        ToolStatus::Error => ERR,
        ToolStatus::Skipped | ToolStatus::Unknown => WARN,
    };
    let mut head = Row::plain("• ", color);
    head.push(tool, BOLD);
    if let Some(target) = target {
        head.push(" ", DIM);
        head.push(target, DIM);
    }
    let text = captured.map_or(preview.as_str(), |p| &p.text);
    let partial = artifact.as_ref().is_some_and(|a| !a.complete);
    let diff = tool == "edit" && *status == ToolStatus::Ok;
    let mut changes = Vec::new();
    if diff {
        let mut hunk = false;
        let mut add = 0;
        let mut del = 0;
        for line in text.lines() {
            hunk |= line.starts_with("@@");
            if !hunk {
                continue;
            }
            let style = diff_style(line, true);
            add += usize::from(style == OK);
            del += usize::from(style == ERR);
            if style != Style::default() {
                changes.push((line, style));
            }
        }
        if !changes.is_empty() {
            head.push(" (", DIM);
            head.push(&format!("+{add}"), OK);
            head.push(" ", DIM);
            head.push(&format!("-{del}"), ERR);
            if partial || captured.is_some_and(|p| p.clipped) {
                head.push("…", DIM);
            }
            head.push(")", DIM);
        }
    }
    match status {
        ToolStatus::Skipped => head.push(" · skipped", WARN),
        ToolStatus::Unknown => head.push(" · outcome unknown", WARN),
        ToolStatus::Ok
            if partial || (captured.is_none() && preview.contains("[output omitted]")) =>
        {
            head.push(" · partial output", DIM);
        }
        _ => {}
    }
    out.push(head, 0);

    let rail = Row::plain("  │ ", DIM);
    if *status == ToolStatus::Error {
        let line = preview
            .lines()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("Tool failed");
        let error_rail = Row::plain("  │ ", Style { dim: true, ..ERR });
        line_row(&mut out, line, ERR, &error_rail, w);
    }
    if detail {
        let mut hunk = false;
        let mut at = 1;
        for line in text.lines() {
            hunk |= line.starts_with("@@");
            let style = if diff {
                diff_style(line, hunk)
            } else {
                Style::default()
            };
            out.literal(line, style, &rail, &rail, w, at);
            at += line.len() + 1;
        }
        if let Some(tail) = captured.and_then(|p| p.tail.as_deref()) {
            out.push(Row::plain("  │ …", DIM), at);
            at += 1;
            out.literal(tail, Style::default(), &rail, &rail, w, at);
            at += tail.len() + 1;
        }
        for img in images {
            out.push(Row::plain(image(img), DIM), at);
            at += 1;
        }
        if let Some(a) = artifact {
            if captured.is_some_and(|p| p.clipped) {
                out.push(Row::plain("[Preview limited to 64 KiB]", DIM), at);
            } else if captured.is_none() {
                let id: String = a.id.0.chars().take(12).collect();
                let label = if a.complete {
                    "full output captured"
                } else {
                    "partial output captured"
                };
                out.push(Row::plain(format!("[{label}: artifact {id}]"), DIM), at);
            }
        }
    } else if diff {
        for &(line, style) in changes.iter().take(8) {
            line_row(&mut out, line, style, &rail, w);
        }
        if changes.len() > 8 || captured.is_some_and(|p| p.clipped) {
            let more = if captured.is_some_and(|p| p.clipped) {
                "≥"
            } else {
                ""
            };
            line_row(
                &mut out,
                &format!(
                    "… {more}+{} more lines (Ctrl+O)",
                    changes.len().saturating_sub(8)
                ),
                DIM,
                &rail,
                w,
            );
        }
    } else if tool == "bash"
        && *status == ToolStatus::Ok
        && (captured.is_some() || preview != "[output omitted]")
    {
        let tail_text = captured.and_then(|p| p.tail.as_deref()).unwrap_or(text);
        let tail = tail_text.lines().filter(|s| !s.trim().is_empty()).rev();
        let lines: Vec<_> = tail.take(3).collect();
        let total = tail_text.lines().count()
            + captured
                .filter(|p| p.tail.is_some())
                .map_or(0, |p| p.text.lines().count());
        let mut clipped = false;
        for line in lines.into_iter().rev() {
            clipped |= line_row(&mut out, line, Style::default(), &rail, w);
        }
        if total > 3 || captured.is_some_and(|p| p.clipped) {
            let n = if captured.is_some_and(|p| p.clipped) {
                "≥"
            } else {
                ""
            };
            line_row(
                &mut out,
                &format!("… Ctrl+O: {n}{total} lines total"),
                DIM,
                &rail,
                w,
            );
        } else if clipped {
            line_row(&mut out, "… Ctrl+O for details", DIM, &rail, w);
        }
    }
    out
}

fn diff_style(line: &str, hunk: bool) -> Style {
    match line.as_bytes().first() {
        Some(b'@') if line.starts_with("@@") => ACCENT,
        Some(b'+') if hunk => OK,
        Some(b'-') if hunk => ERR,
        _ => Style::default(),
    }
}

fn line_row(out: &mut Rows, line: &str, style: Style, rail: &Row, w: u16) -> bool {
    let mut rows = Rows::default();
    let w = w.max(1);
    let margin = width(&rail.text(), w) as u16;
    let inner = if margin < w { w - margin } else { w };
    let end = spans(line, inner).next().map_or(0, |r| r.end);
    rows.literal(&line[..end], style, rail, rail, w, 0);
    if let Some(row) = rows.rows.into_iter().next() {
        out.push(row, out.rows.len());
    }
    end < line.len()
}
