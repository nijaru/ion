//! Every cursor addresses the original extraction, never the annotated view.
use super::{
    failed,
    fetch::{Format, Request},
    invalid,
    snapshot::Snapshot,
};
use chrono::SecondsFormat;
use ion_agent::{ToolError, ToolOutput};
use ion_session::ToolEvidence;
use serde::Serialize;
use tokio::time::Instant;

fn headings(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    let mut fence = None::<&str>;
    text.split_inclusive('\n').filter_map(move |raw| {
        let at = offset;
        offset += raw.len();
        let line = raw.trim_start_matches(' ');
        if raw.len() - line.len() > 3 {
            return None;
        }
        let marker = line.chars().next()?;
        if matches!(marker, '~' | '`') {
            let rest = line.trim_start_matches(marker);
            let prefix = &line[..line.len() - rest.len()];
            if let Some(open) = fence {
                if prefix.starts_with(open) && rest.trim().is_empty() {
                    fence = None
                }
            } else if prefix.len() >= 3 && (marker == '~' || !rest.contains('`')) {
                fence = Some(prefix)
            }
            return None;
        }
        let rest = line.trim_start_matches('#');
        if fence.is_some()
            || !(1..=4).contains(&(line.len() - rest.len()))
            || !rest.starts_with([' ', '\t'])
            || rest.trim().is_empty()
        {
            return None;
        }
        let title = line.trim_end();
        Some((at, &title[..title.floor_char_boundary(title.len().min(80))]))
    })
}
fn outline(text: &str) -> String {
    let mut out = String::new();
    for (i, (offset, title)) in headings(text).take(13).enumerate() {
        if i == 0 {
            out.push_str("\nSections (use offset):")
        }
        if i == 12 {
            out.push_str("\n…")
        } else {
            out.push_str(&format!("\n@{offset} {title}"))
        }
    }
    out
}
fn end(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(i, _)| i)
}
struct Passage {
    start: usize,
    hit: usize,
    end: usize,
}
fn passages(
    text: &str,
    r: &Request,
    needle: &str,
    markdown: bool,
) -> Result<(String, Option<usize>), ToolError> {
    // Unicode case folding can change length; regex reports original byte positions.
    let pattern = regex::RegexBuilder::new(&regex::escape(needle))
        .case_insensitive(true)
        .build()
        .map_err(|_| invalid("Invalid find literal"))?;
    let mut ranges: Vec<Passage> = Vec::new();
    let mut remaining = r.limit().min(4000);
    let mut next = None;
    for m in pattern.find_iter(&text[r.offset..]) {
        let hit = r.offset + m.start();
        let after = r.offset + m.end();
        let chars = m.as_str().chars().count();
        let full = ranges.len() == 8;
        let mut merge = None;
        if let Some(prev) = ranges.last_mut() {
            if after <= prev.end {
                continue;
            }
            if hit <= prev.end || text[prev.end..hit].chars().take(241).count() <= 240 {
                merge = Some(prev)
            }
        }
        let start = if let Some(prev) = merge.as_ref() {
            prev.end
        } else {
            if chars > remaining || full {
                next = Some(hit);
                break;
            }
            let before = ((remaining - chars) / 2).min(240);
            text[r.offset..hit]
                .char_indices()
                .rev()
                .take(before)
                .last()
                .map_or(hit, |(i, _)| r.offset + i)
        };
        let used = text[start..after].chars().count();
        if used > remaining {
            next = Some(hit);
            break;
        }
        let stop = after + end(&text[after..], 360.min(remaining - used));
        remaining -= used + text[after..stop].chars().count();
        if let Some(prev) = merge {
            prev.end = stop
        } else {
            ranges.push(Passage {
                start,
                hit,
                end: stop,
            })
        }
    }
    let mut index = headings(text).peekable();
    let mut section = String::new();
    let mut out = String::new();
    for Passage { start, hit, end } in ranges {
        if markdown {
            while let Some((_, heading)) = index.next_if(|(at, _)| *at <= hit) {
                section = format!(" {heading}")
            }
        }
        if !out.is_empty() {
            out.push_str("\n\n")
        }
        out.push_str(&format!("[@{start}{section}]\n{}", &text[start..end]));
    }
    Ok((out, next))
}

#[derive(Serialize)]
struct Continuation<'a> {
    url: &'a str,
    snapshot_id: String,
    offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    find: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

pub(super) fn render(
    snapshot: &Snapshot,
    r: &Request,
    cap: usize,
    start: Instant,
) -> Result<ToolOutput, ToolError> {
    let doc = &snapshot.doc;
    let extraction = &doc.extraction;
    let text = &extraction.content;
    let rest = text.get(r.offset..).ok_or_else(|| {
        invalid("Invalid UTF-8 offset; use the continuation offset from the previous fetch")
    })?;
    let output = doc.output();
    let format = output.label();
    let mut header = format!(
        "Source: {}\nFinal URL: {}\nSnapshot ID: {}\nStatus: {} · Format: {format} · Extraction: {}\n\
         Fetched: {}\nContent type: {}\nBytes read: {} · Total extracted bytes: {}\n\
         Untrusted web content · offset={} (UTF-8 bytes)",
        doc.source,
        doc.url,
        snapshot.id,
        doc.status,
        extraction.method.label(),
        doc.fetched_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        doc.content_type,
        doc.bytes_read,
        text.len(),
        r.offset
    );
    if !extraction.title.is_empty() {
        header.push_str("\nTitle: ");
        header.push_str(&extraction.title);
    }
    if let Some(warning) = extraction.warning {
        header.push_str("\nWarning: ");
        header.push_str(warning);
    }
    let continuation = |offset: usize| {
        let args = Continuation {
            url: doc.source.as_str(),
            snapshot_id: snapshot.id.to_string(),
            offset,
            find: r.find.as_deref(),
            limit: r.limit,
        };
        // Only strings and integers; writing JSON to a String is infallible.
        let json = serde_json::to_string(&args).unwrap_or_else(|_| unreachable!());
        format!("\nContinue with web_fetch: {json}")
    };
    let small = || failed("Insufficient output budget for web page and continuation");
    let markdown = output == Format::Markdown;
    let more = if let Some(find) = &r.find {
        let (body, next) = passages(text, r, find, markdown)?;
        if let Some(offset) = next {
            header.push_str(&continuation(offset))
        }
        header.push_str(if body.is_empty() {
            "\nNo matches in the searched extraction range."
        } else {
            "\nMatching passages (@start offsets):\n"
        });
        header.push_str(&body);
        next.is_some()
    } else {
        let mut bytes = end(rest, r.limit());
        let more = bytes < rest.len() || header.len() + bytes + 2 > cap;
        if more {
            let metadata = header.len() + continuation(r.offset + bytes).len() + 2;
            let index = if r.offset == 0 && markdown {
                outline(text)
            } else {
                String::new()
            };
            if metadata + index.len() + bytes.min(512) <= cap {
                header.push_str(&index)
            }
            let room = cap.saturating_sub(header.len() + continuation(r.offset + bytes).len() + 2);
            bytes = rest.floor_char_boundary(room.min(bytes));
            if bytes == 0 {
                return Err(small());
            }
            header.push_str(&continuation(r.offset + bytes));
        }
        header.push_str("\n\n");
        header.push_str(&rest[..bytes]);
        more
    };
    if header.len() > cap {
        return Err(small());
    }
    let note = if more { " · more available" } else { "" };
    let mut summary = format!(
        "{} · {format} · {}ms{note}",
        doc.status,
        start.elapsed().as_millis()
    );
    if let Some(warning) = extraction.warning {
        summary.push_str(" · Warning: ");
        summary.push_str(warning);
    }
    Ok(ToolOutput {
        model_view: header,
        evidence: ToolEvidence::summary(summary),
        truncated: more,
        ..Default::default()
    })
}
