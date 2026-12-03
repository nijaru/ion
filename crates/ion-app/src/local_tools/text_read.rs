//! Bounded text pages: one-based LF records or explicit zero-based UTF-8 bytes.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
};

use ion_core::ToolOutput;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::files::{MAX_FILE_BYTES, hex_digest};

pub(super) const MAX_LINES: usize = 2000;
pub(super) const MAX_BYTES: usize = 64 * 1024;
const MAX_MODEL_PAGE: usize = 50 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Range {
    Lines { offset: u64, limit: usize },
    Bytes { offset: u64, limit: usize },
}

pub(super) fn read(
    mut file: File,
    size: u64,
    path: &str,
    range: Range,
    stop: &CancellationToken,
) -> Result<Value, String> {
    // Image sniffing already consumed the header on this same verified descriptor.
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let (page, digest, file_bytes) = if size <= MAX_FILE_BYTES as u64 {
        let mut all = Vec::new();
        file.take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut all)
            .map_err(|e| e.to_string())?;
        if all.len() > MAX_FILE_BYTES {
            return Err("text file grew beyond the 8 MiB digest bound during read".into());
        }
        let page = select_range(&mut std::io::Cursor::new(&all), range, stop)?;
        (page, Some(hex_digest(&all)), all.len() as u64)
    } else {
        (
            select_range(&mut BufReader::new(file), range, stop)?,
            None,
            size,
        )
    };
    let mut value = json!({
        "path": path, "content": page.content, "has_more": page.has_more,
        "file_bytes": file_bytes, "base_digest": digest,
    });
    match range {
        Range::Lines { offset, .. } => {
            value["start_line"] = json!(offset);
            value["next_line"] = json!(page.next_offset);
            value["line_start_byte"] = json!(page.start_byte);
        }
        Range::Bytes { offset, .. } => {
            value["start_byte"] = json!(offset);
            value["next_byte"] = json!(page.next_offset);
        }
    }
    Ok(value)
}

/// Project from the observed bytes, never by reopening the path. Keep the
/// digest and scoped snapshot intact even when only a prefix can be delivered.
pub(super) fn model_page(output: &ToolOutput, budget: usize) -> Option<Map<String, Value>> {
    if output.is_error || !output.images.is_empty() || !output.artifacts.is_empty() {
        return None;
    }
    let value = output.value.as_object()?;
    let content = value.get("content")?.as_str()?;
    let mut page: Map<_, _> = value
        .iter()
        .map(|(key, field)| {
            (
                key.clone(),
                if key == "content" {
                    json!("")
                } else {
                    field.clone()
                },
            )
        })
        .collect();
    let mut end = fitting_prefix(content, &page, budget)?;
    if end == 0 || end == content.len() {
        return None;
    }
    page.insert("has_more".into(), json!(true));
    if let Some(start_line) = value.get("start_line").and_then(Value::as_u64)
        && let Some(newline) = content[..end].rfind('\n')
    {
        end = newline + 1;
        let lines = content[..end].bytes().filter(|&byte| byte == b'\n').count() as u64;
        page.insert("next_line".into(), json!(start_line.checked_add(lines)?));
    } else {
        // Byte ranges stay byte ranges. A first line too wide for this view
        // switches to bytes so the next call cannot get stuck on that line.
        let start = if let Some(start) = value.get("start_byte") {
            start.as_u64()?
        } else {
            let start = page.remove("line_start_byte")?.as_u64()?;
            page.remove("start_line");
            page.remove("next_line");
            page.insert("start_byte".into(), json!(start));
            // Reserve enough digits for any resulting next_byte.
            page.insert(
                "next_byte".into(),
                json!(start.checked_add(content.len() as u64)?),
            );
            end = fitting_prefix(&content[..end], &page, budget)?;
            start
        };
        page.insert("next_byte".into(), json!(start.checked_add(end as u64)?));
    }
    if end == 0 {
        return None;
    }
    page.insert("content".into(), json!(&content[..end]));
    Some(page)
}

fn fitting_prefix(content: &str, page: &Map<String, Value>, budget: usize) -> Option<usize> {
    // `page` contains an empty JSON string; count just the added bytes.
    let mut left = budget
        .checked_sub(serde_json::to_vec(page).ok()?.len())?
        .min(MAX_MODEL_PAGE);
    for (offset, ch) in content.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        let Some(remaining) = left.checked_sub(bytes) else {
            return Some(offset);
        };
        left = remaining;
    }
    Some(content.len())
}

struct Page {
    content: String,
    start_byte: u64,
    next_offset: u64,
    has_more: bool,
}

fn select_range(
    reader: &mut (impl BufRead + Seek),
    range: Range,
    stop: &CancellationToken,
) -> Result<Page, String> {
    match range {
        Range::Lines { offset, limit } => select_lines(reader, offset, limit, stop),
        Range::Bytes { offset, limit } => select_bytes(reader, offset, limit, stop),
    }
}

fn select_bytes(
    reader: &mut (impl BufRead + Seek),
    offset: u64,
    limit: usize,
    stop: &CancellationToken,
) -> Result<Page, String> {
    check_stop(stop)?;
    let end = reader.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if offset > end {
        return Err(format!(
            "byte_offset {offset} is beyond end of file ({end} bytes)"
        ));
    }
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    Read::take(reader, limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    check_stop(stop)?;
    let mut count = bytes.len().min(limit);
    if let Err(error) = std::str::from_utf8(&bytes[..count]) {
        if error.error_len().is_none() && bytes.len() > limit && error.valid_up_to() > 0 {
            count = error.valid_up_to();
        } else {
            return Err("byte range is not UTF-8; byte_offset must start at a character boundary (use the previous next_byte)".into());
        }
    }
    let has_more = bytes.len() > count;
    bytes.truncate(count);
    Ok(Page {
        content: String::from_utf8(bytes).map_err(|e| e.to_string())?,
        start_byte: offset,
        next_offset: offset
            .checked_add(count as u64)
            .ok_or("byte offset overflow")?,
        has_more,
    })
}

fn select_lines(
    reader: &mut impl BufRead,
    offset: u64,
    limit: usize,
    stop: &CancellationToken,
) -> Result<Page, String> {
    let mut current = 1;
    let mut start_byte = 0u64;
    while current < offset {
        let skipped = skip_line(reader, stop)?;
        if skipped == 0 {
            return Err(format!(
                "offset {offset} is beyond end of file (EOF at line {current})"
            ));
        }
        start_byte = start_byte
            .checked_add(skipped)
            .ok_or("byte offset overflow")?;
        current += 1;
    }
    let mut bytes = Vec::new();
    let mut byte_limited = false;
    for _ in 0..limit {
        check_stop(stop)?;
        let remaining = MAX_BYTES - bytes.len();
        let mut line = Vec::new();
        // Read at most one byte beyond the remaining allowance to detect an
        // oversized record without allocating it or dropping its continuation.
        Read::take(&mut *reader, remaining as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if line.is_empty() {
            break;
        }
        if line.len() > remaining {
            if bytes.is_empty() {
                return Err(format!(
                    "line {current} exceeds the {MAX_BYTES}-byte read bound; use byte_offset={start_byte} and byte_limit to paginate without requiring complete lines"
                ));
            }
            byte_limited = true;
            break;
        }
        bytes.extend_from_slice(&line);
        current = current.checked_add(1).ok_or("line number overflow")?;
    }
    check_stop(stop)?;
    let has_more = byte_limited || !reader.fill_buf().map_err(|e| e.to_string())?.is_empty();
    let content = String::from_utf8(bytes)
        .map_err(|_| "read range is not UTF-8; use bash for binary data")?;
    Ok(Page {
        content,
        start_byte,
        next_offset: current,
        has_more,
    })
}

fn skip_line(reader: &mut impl BufRead, stop: &CancellationToken) -> Result<u64, String> {
    let mut skipped = 0u64;
    loop {
        check_stop(stop)?;
        let available = reader.fill_buf().map_err(|e| e.to_string())?;
        if available.is_empty() {
            return Ok(skipped);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(available.len(), |position| position + 1);
        skipped = skipped
            .checked_add(consumed as u64)
            .ok_or("byte offset overflow")?;
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(skipped);
        }
    }
}

fn check_stop(stop: &CancellationToken) -> Result<(), String> {
    if stop.is_cancelled() {
        Err("cancelled during text read".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn a_long_model_read_resumes_at_an_absolute_utf8_byte_offset() {
        let before = "é\r\n";
        let content = "🦀\"\\\t\u{001f}".repeat(100) + "\n";
        let text = format!("{before}{content}");
        let stop = CancellationToken::new();
        let observed = select_lines(&mut text.as_bytes(), 2, MAX_LINES, &stop).unwrap();
        let scope = json!({"text": "keep exact scope", "digest": "abc"});
        let output = ToolOutput::success(json!({
            "path": "test.txt", "content": observed.content, "has_more": observed.has_more,
            "file_bytes": text.len(), "base_digest": "observed", "start_line": 2,
            "line_start_byte": observed.start_byte, "next_line": observed.next_offset,
            "project_instructions": scope,
        }));
        assert!(model_page(&output, 8192).is_none());
        assert!(
            model_page(&output, 128).is_none(),
            "do not discard scoped metadata"
        );
        let page = model_page(&output, 413).unwrap();
        let head = page["content"].as_str().unwrap();
        assert!(!head.is_empty() && content.starts_with(head));
        assert_eq!(page["project_instructions"], scope);
        assert_eq!(page["base_digest"], "observed");
        assert_eq!(page["start_byte"], before.len());
        assert!(!page.contains_key("next_line"));
        assert_eq!(page["has_more"], true);
        assert!(serde_json::to_vec(&page).unwrap().len() <= 413);
        let offset = page["next_byte"].as_u64().unwrap();
        assert_eq!(offset as usize, before.len() + head.len());
        let rest = select_bytes(&mut Cursor::new(&text), offset, MAX_BYTES, &stop).unwrap();
        assert_eq!(format!("{head}{}", rest.content), content);
        assert!(!rest.has_more);
        assert_eq!(output.value["content"], content);
    }

    #[test]
    fn ranges_match_lf_records_without_phantom_trailing_lines() {
        for text in ["", "\n\n\n", "last", "last\n", "\u{feff}α\r\n\n🦀last"] {
            let lines: Vec<_> = text.split_inclusive('\n').collect();
            for offset in 1..=lines.len() + 2 {
                for limit in 1..=4 {
                    let mut reader = BufReader::with_capacity(1, Cursor::new(text.as_bytes()));
                    let result =
                        select_lines(&mut reader, offset as u64, limit, &CancellationToken::new());
                    if offset > lines.len() + 1 {
                        assert!(result.is_err());
                    } else {
                        let page = result.unwrap();
                        let end = (offset - 1 + limit).min(lines.len());
                        assert_eq!(page.content, lines[offset - 1..end].concat());
                        assert_eq!(page.start_byte as usize, lines[..offset - 1].concat().len());
                        assert_eq!(page.next_offset, end as u64 + 1);
                        assert_eq!(page.has_more, end < lines.len());
                    }
                }
            }
        }
    }

    #[test]
    fn byte_pages_preserve_utf8_and_report_actual_continuations() {
        let text = "\u{feff}α\r\n🙂last";
        let stop = CancellationToken::new();
        for limit in 4..=9 {
            let mut reader = Cursor::new(text.as_bytes());
            let mut offset = 0;
            let mut full = String::new();
            loop {
                let page = select_bytes(&mut reader, offset, limit, &stop).unwrap();
                assert!(page.content.len() <= limit);
                full.push_str(&page.content);
                if !page.has_more {
                    break;
                }
                assert!(page.next_offset > offset);
                offset = page.next_offset;
            }
            assert_eq!(full, text);
        }
        for offset in [1, 2, 4, 8, 9, 10] {
            assert!(select_bytes(&mut Cursor::new(text.as_bytes()), offset, 4, &stop).is_err());
        }
        let at_eof = select_bytes(
            &mut Cursor::new(text.as_bytes()),
            text.len() as u64,
            4,
            &stop,
        )
        .unwrap();
        assert!(at_eof.content.is_empty() && !at_eof.has_more);
        assert!(
            select_bytes(
                &mut Cursor::new(text.as_bytes()),
                text.len() as u64 + 1,
                4,
                &stop
            )
            .is_err()
        );
        for invalid in [&b"\xff"[..], &b"x\xf0\x9f"[..]] {
            assert!(select_bytes(&mut Cursor::new(invalid), 0, 4, &stop).is_err());
        }
    }

    #[test]
    fn prefix_scan_observes_cancellation_between_io_reads() {
        struct CancelRead(CancellationToken);
        impl Read for CancelRead {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_cancelled() {
                    return Err(std::io::Error::other("continued I/O after cancellation"));
                }
                bytes.fill(b'x');
                self.0.cancel();
                Ok(bytes.len())
            }
        }
        let stop = CancellationToken::new();
        let mut reader = BufReader::with_capacity(8, CancelRead(stop.clone()));
        let result = select_lines(&mut reader, 2, 1, &stop);
        assert!(matches!(result, Err(reason) if reason == "cancelled during text read"));
    }

    #[test]
    fn byte_bound_preserves_complete_lines_and_oversized_continuation() {
        let text = format!("small\n{}\ntail", "x".repeat(MAX_BYTES));
        let page = select_lines(
            &mut text.as_bytes(),
            1,
            MAX_LINES,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(page.content, "small\n");
        assert_eq!(page.next_offset, 2);
        assert!(page.has_more);
        let message = select_lines(&mut text.as_bytes(), 2, 1, &CancellationToken::new())
            .err()
            .expect("oversized line must be refused");
        assert!(message.contains("byte_offset=6"), "{message}");
        let page = select_lines(&mut text.as_bytes(), 3, 1, &CancellationToken::new()).unwrap();
        assert_eq!(page.content, "tail");
        let exact = "x".repeat(MAX_BYTES);
        assert_eq!(
            select_lines(&mut exact.as_bytes(), 1, 1, &CancellationToken::new())
                .unwrap()
                .content,
            exact
        );
        assert!(select_lines(&mut &b"\xff\n"[..], 1, 1, &CancellationToken::new()).is_err());
    }
}
