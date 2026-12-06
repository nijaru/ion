use ion_core::{Item, ItemKind, ToolStatus, transcript::ImageInfo};

use crate::{
    Style,
    display::{spans, width},
};

use super::{
    artifact::{Artifacts, Preview},
    row::{Row, Rows},
    style::{ACCENT, BOLD, BORDER, DIM, ERR, OK, WARN},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolDisplay {
    #[default]
    Compact,
    Grouped,
}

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
    let mut head = Row::plain("• ", status_style(*status));
    name(&mut head, tool, target.as_deref());
    let text = captured.map_or(preview.as_str(), |p| &p.text);
    let partial = artifact.as_ref().is_some_and(|a| !a.complete);
    let diff = tool == "edit" && *status == ToolStatus::Ok;
    let clipped = captured.is_some_and(|p| p.clipped);
    let changes: Vec<_> = if diff {
        changes(text).collect()
    } else {
        Vec::new()
    };
    stats(
        &mut head,
        changes.iter().map(|&(_, style)| style),
        partial || clipped,
    );
    let head = if *status != ToolStatus::Ok {
        status_head(head, *status, w)
    } else if partial || (captured.is_none() && preview.contains("[output omitted]")) {
        suffix(
            head,
            w,
            &[" · partial output", " · partial", "partial", "P"],
            DIM,
        )
    } else {
        head.clipped(w)
    };
    out.push(head, 0);

    let error = *status == ToolStatus::Error;
    let rail = rail(
        w,
        if error {
            Style { dim: true, ..ERR }
        } else {
            BORDER
        },
    );
    if detail {
        let mut hunk = false;
        let mut at = 1;
        let tail = captured.and_then(|p| p.tail.as_deref());
        if error
            && captured.is_some()
            && let Some(err) = diagnostic(preview)
            && !text.contains(err)
            && !tail.is_some_and(|s| s.contains(err))
        {
            out.literal(err, ERR, &rail, &rail, w, at);
            at += err.len() + 1;
        }
        let text = if error
            && out.rows.len() == 1
            && text.trim().is_empty()
            && tail.is_none_or(|s| s.trim().is_empty())
        {
            "Tool failed"
        } else {
            text
        };
        for line in text.lines() {
            hunk |= line.starts_with("@@");
            let style = if error {
                ERR
            } else if diff {
                diff_style(line, hunk)
            } else {
                Style::default()
            };
            out.literal(line, style, &rail, &rail, w, at);
            at += line.len() + 1;
        }
        if let Some(tail) = tail {
            out.literal("…", DIM, &rail, &rail, w, at);
            at += 1;
            let style = if error { ERR } else { Style::default() };
            out.literal(tail, style, &rail, &rail, w, at);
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
    } else if error {
        line_row(&mut out, first_error(preview, text), ERR, &rail, w);
    } else if diff {
        for &(line, style) in changes.iter().take(8) {
            line_row(&mut out, line, style, &rail, w);
        }
        let extra = changes.len().saturating_sub(8);
        if extra > 0 {
            let more = if partial || clipped { "≥" } else { "" };
            line_row(
                &mut out,
                &format!("… {more}+{extra} more lines (Ctrl+O)"),
                DIM,
                &rail,
                w,
            );
        } else if partial || clipped {
            line_row(&mut out, "… more lines clipped (Ctrl+O)", DIM, &rail, w);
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

fn first_error<'a>(preview: &'a str, text: &'a str) -> &'a str {
    diagnostic(preview)
        .or_else(|| diagnostic(text))
        .unwrap_or("Tool failed")
}

fn diagnostic(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|s| !s.is_empty() && *s != "[output omitted]")
}

fn suffix(head: Row, w: u16, labels: &[&str], style: Style) -> Row {
    for &label in labels {
        let n = width(label, w);
        if let Some(room) = usize::from(w).checked_sub(n) {
            if label.starts_with(' ') && room < 2 {
                continue;
            }
            let mut row = if label.starts_with(' ') {
                head.clipped(room as u16)
            } else {
                Row::default()
            };
            row.push(label, style);
            return row;
        }
    }
    Row::default()
}

fn status_head(head: Row, status: ToolStatus, w: u16) -> Row {
    let labels = match status {
        ToolStatus::Error => [" · error", " · err", "error", "err", "E"],
        ToolStatus::Skipped => [" · skipped", " · skip", "skipped", "skip", "S"],
        ToolStatus::Unknown => [" · outcome unknown", " · unknown", "unknown", "unk", "U"],
        ToolStatus::Ok => return head.clipped(w),
    };
    suffix(head, w, &labels, status_style(status))
}

fn status_style(status: ToolStatus) -> Style {
    match status {
        ToolStatus::Ok => OK,
        ToolStatus::Error => ERR,
        ToolStatus::Skipped | ToolStatus::Unknown => WARN,
    }
}

fn name(row: &mut Row, tool: &str, target: Option<&str>) {
    row.push(tool, BOLD);
    if let Some(target) = target {
        row.push(" ", DIM);
        row.push(target, DIM);
    }
}

fn changes(text: &str) -> impl Iterator<Item = (&str, Style)> {
    let mut hunk = false;
    text.lines().filter_map(move |line| {
        hunk |= line.starts_with("@@");
        let style = diff_style(line, hunk);
        (style != Style::default()).then_some((line, style))
    })
}

fn stats(head: &mut Row, styles: impl Iterator<Item = Style>, clipped: bool) {
    let (mut n, mut add, mut del) = (0, 0, 0);
    for style in styles {
        n += 1;
        add += usize::from(style == OK);
        del += usize::from(style == ERR);
    }
    if n > 0 {
        head.push(" (", DIM);
        head.push(&format!("+{add}"), OK);
        head.push(" ", DIM);
        head.push(&format!("-{del}"), ERR);
        head.push(if clipped { "…)" } else { ")" }, DIM);
    }
}

pub(crate) fn render_group(
    items: &[&Item],
    w: u16,
    lead_blank: bool,
    artifacts: &Artifacts,
) -> Rows {
    let mut out = Rows::default();
    group_head(&mut out, items, w, lead_blank);
    for (i, item) in items.iter().enumerate() {
        group_child(&mut out, item, w, i + 1 == items.len(), artifacts);
    }
    out
}

pub(super) fn group_head(out: &mut Rows, items: &[&Item], w: u16, lead_blank: bool) {
    let mut counts = Vec::<(&str, usize)>::new();
    let mut positions = std::collections::HashMap::new();
    let (mut failed, mut warned) = (0, false);
    for item in items {
        let ItemKind::Tool { tool, status, .. } = &item.kind else {
            unreachable!()
        };
        let i = *positions.entry(tool.as_str()).or_insert_with(|| {
            counts.push((tool, 0));
            counts.len() - 1
        });
        counts[i].1 += 1;
        failed += usize::from(*status == ToolStatus::Error);
        warned |= matches!(status, ToolStatus::Skipped | ToolStatus::Unknown);
    }
    if lead_blank {
        out.push(Row::default(), 0);
    }
    let style = if failed > 0 {
        ERR
    } else if warned {
        WARN
    } else {
        OK
    };
    let mut row = Row::plain("● ", style);
    let n = items.len();
    let plural = if n == 1 { "" } else { "s" };
    row.push(&format!("{n} tool call{plural}"), BOLD);
    for (i, (tool, n)) in counts.into_iter().enumerate() {
        row.push(if i == 0 { " · " } else { ", " }, DIM);
        row.push(&format!("{tool} {n}"), DIM);
    }
    let title = format!("{n} tool call{plural}");
    let short = format!("{n} calls");
    let count = n.to_string();
    let fit_head = |room| {
        if width(&title, w) <= usize::from(room) {
            if width(&row.text(), w) <= usize::from(room) {
                row.clone()
            } else {
                Row::plain(&title, BOLD)
            }
        } else if width(&short, w) <= usize::from(room) {
            Row::plain(&short, BOLD)
        } else {
            Row::plain(&count, BOLD).clipped(room)
        }
    };
    let mut head = fit_head(w);
    if failed > 0 {
        let full = format!(" · {failed} failed");
        let short = format!(" · {failed}!");
        let tiny = format!(" {failed}!");
        let total = width(&count, w);
        if let Some(label) = [&full, &short, &tiny]
            .into_iter()
            .find(|s| total + width(s, w) <= usize::from(w))
        {
            head = fit_head(w - width(label, w) as u16);
            head.push(label, ERR);
        } else {
            head = suffix(head, w, &[tiny.trim(), "!"], ERR);
        }
    }
    out.push(head, 0);
}

pub(super) fn group_child(out: &mut Rows, item: &Item, w: u16, last: bool, artifacts: &Artifacts) {
    let ItemKind::Tool {
        tool,
        status,
        preview,
        artifact,
        target,
        ..
    } = &item.kind
    else {
        unreachable!()
    };
    let captured = artifact.as_ref().and_then(|a| artifacts.get(&a.id));
    let text = captured.map_or(preview.as_str(), |p| &p.text);
    let mut row = Row::plain(if last { "└ " } else { "├ " }, BORDER);
    name(&mut row, tool, target.as_deref());
    match status {
        ToolStatus::Ok if tool == "edit" => stats(
            &mut row,
            changes(text).map(|(_, style)| style),
            captured.is_some_and(|p| p.clipped) || artifact.as_ref().is_some_and(|a| !a.complete),
        ),
        ToolStatus::Error => {
            let diagnostic = format!(" · {}", first_error(preview, text));
            let min_head = width(tool, w) + 2;
            let room = usize::from(w).saturating_sub(min_head);
            if room >= 10 || width(&diagnostic, w) <= room {
                let diagnostic = Row::plain(diagnostic, ERR).clipped(room as u16);
                row = row.clipped(w - width(&diagnostic.text(), w) as u16);
                row.push(&diagnostic.text(), ERR);
            } else {
                row = status_head(row, *status, w);
            }
        }
        ToolStatus::Skipped | ToolStatus::Unknown => row = status_head(row, *status, w),
        ToolStatus::Ok => {}
    }
    out.push(row.clipped(w), 1);
}

fn rail(w: u16, style: Style) -> Row {
    match w {
        0..=8 => Row::default(),
        9..=16 => Row::plain("│ ", style),
        _ => Row::plain("  │ ", style),
    }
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
