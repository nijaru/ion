use ion_core::{Item, ItemKind, ToolStatus, transcript::ImageInfo};

use crate::{
    Style,
    display::{spans, width},
};

use super::{
    artifact::{Artifacts, Preview, Request, TAIL},
    row::{Row, Rows},
    style::{ACCENT, BOLD, BORDER, DIM, ERR, OK, WARN},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolDisplay {
    pub grouped: bool,
    pub inline_diffs: bool,
}

impl Default for ToolDisplay {
    fn default() -> Self {
        Self {
            grouped: true,
            inline_diffs: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Detail {
    Expanded,
    Inline(bool),
    Branch { last: bool, diffs: bool },
}

impl Detail {
    pub(crate) fn request(self, item: &Item) -> Option<Request> {
        let ItemKind::Tool {
            tool,
            status,
            operator,
            ..
        } = &item.kind
        else {
            return None;
        };
        let needed = match (self, status) {
            (Self::Expanded, _) | (_, ToolStatus::Error | ToolStatus::Unknown) => true,
            (Self::Inline(_), ToolStatus::Ok) if *operator => true,
            (Self::Inline(true), ToolStatus::Ok) => {
                matches!(tool.as_str(), "edit" | "write" | "bash")
            }
            (Self::Branch { diffs: true, .. }, ToolStatus::Ok) => {
                matches!(tool.as_str(), "edit" | "write")
            }
            _ => false,
        };
        needed.then(|| Request::for_item(item)).flatten()
    }
}

pub(super) fn image(img: &ImageInfo) -> String {
    let size = if img.bytes < 1024 {
        format!("{} B", img.bytes)
    } else {
        format!("{} KiB", img.bytes.div_ceil(1024))
    };
    format!("[image: {}, {size}]", img.media_type)
}

pub(super) fn render(kind: &ItemKind, w: u16, detail: Detail, captured: Option<&Preview>) -> Rows {
    let ItemKind::Tool {
        tool,
        status,
        preview,
        operator,
        artifact,
        target,
        images,
        ..
    } = kind
    else {
        return Rows::default();
    };
    let mut out = Rows::default();
    let branch = match detail {
        Detail::Branch { last, .. } => Some(last),
        _ => None,
    };
    let mut head = match branch {
        Some(last) => Row::plain(if last { "└ " } else { "├ " }, BORDER),
        None => Row::plain("• ", status_style(*status)),
    };
    name(&mut head, tool, target.as_deref());
    let text = captured.map_or(preview.as_str(), |p| &p.text);
    let partial = artifact.as_ref().is_some_and(|a| !a.complete);
    let diff = matches!(tool.as_str(), "edit" | "write")
        && *status == ToolStatus::Ok
        && !matches!(
            detail,
            Detail::Inline(false) | Detail::Branch { diffs: false, .. }
        );
    let clipped = captured.is_some_and(|p| p.clipped);
    // Past the capture limit the artifact ends in the middle of the
    // command. Only the committed tool preview still has the observed tail.
    let tail = if partial
        && clipped
        && tool == "bash"
        && !preview.is_empty()
        && preview != "[output omitted]"
    {
        let start = preview.ceil_char_boundary(preview.len().saturating_sub(TAIL));
        Some(&preview[start..])
    } else {
        captured.and_then(|p| p.tail.as_deref())
    };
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
    } else if branch.is_none()
        && (partial || (captured.is_none() && preview.contains("[output omitted]")))
    {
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
    let rail = match branch {
        Some(last) if w > 2 => Row::plain(if last { "  " } else { "│ " }, BORDER),
        Some(_) => Row::default(),
        None => rail(
            w,
            if error {
                Style { dim: true, ..ERR }
            } else {
                BORDER
            },
        ),
    };
    if detail == Detail::Expanded {
        let mut hunk = false;
        let mut at = 1;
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
    } else if matches!(status, ToolStatus::Error | ToolStatus::Unknown) {
        let fallback = if error {
            "Tool failed"
        } else {
            "No outcome recorded"
        };
        let text = diagnostic(preview)
            .or_else(|| diagnostic(text))
            .unwrap_or(fallback);
        line_row(&mut out, text, status_style(*status), &rail, w);
    } else if diff && (tool == "edit" || !changes.is_empty()) {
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
    } else if (detail == Detail::Inline(true) || (matches!(detail, Detail::Inline(_)) && *operator))
        && tool == "bash"
        && *status == ToolStatus::Ok
        && (captured.is_some() || preview != "[output omitted]")
    {
        let tail_text = tail.unwrap_or(text);
        let lines: Vec<_> = tail_text
            .lines()
            .rev()
            .filter(|s| !s.trim().is_empty())
            .take(3)
            .collect();
        // A single long line can span both slices. Only count terminated
        // lines in the head when the middle of the capture is missing.
        let total = tail_text.lines().count()
            + if tail.is_some() {
                text.matches('\n').count()
            } else {
                0
            };
        let mut shortened = false;
        for line in lines.into_iter().rev() {
            shortened |= line_row(&mut out, line, Style::default(), &rail, w);
        }
        if total > 3 && !partial {
            let bound = if clipped { "≥" } else { "" };
            line_row(
                &mut out,
                &format!("… Ctrl+O: {bound}{total} lines total"),
                DIM,
                &rail,
                w,
            );
        } else if shortened || clipped || total > 3 {
            line_row(&mut out, "… Ctrl+O for details", DIM, &rail, w);
        }
    }
    out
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
    diffs: bool,
    artifacts: &Artifacts,
    cap: usize,
) -> Rows {
    let mut out = Rows::default();
    if cap == 0 {
        return out;
    }
    let mut room = cap - 1;
    let mut children = Vec::new();
    for (i, item) in items.iter().rev().enumerate() {
        if room == 0 {
            break;
        }
        let mut child = group_child(
            item,
            w,
            Detail::Branch {
                last: i == 0,
                diffs,
            },
            artifacts,
        );
        // Trim detail only for the newest child; never leave detail without its branch.
        if i != 0 && child.rows.len() > room {
            room = 0;
            break;
        }
        child.rows.truncate(room);
        child.starts.truncate(room);
        room -= child.rows.len();
        children.push(child);
    }
    group_head(&mut out, items, w, lead_blank && room > 0);
    for child in children.into_iter().rev() {
        out.append(child);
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

pub(super) fn group_child(item: &Item, w: u16, detail: Detail, artifacts: &Artifacts) -> Rows {
    let req = detail.request(item);
    let captured = req.as_ref().and_then(|r| artifacts.get(&r.artifact.id));
    render(&item.kind, w, detail, captured)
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
