use super::{Format, Method, Output, check_cancel, failed, sanitize};
use crate::web::snapshot::Extraction;
use ion_agent::{CancellationToken, ToolError};
use lopdf::{
    Document, Encoding, LoadOptions, Object, ObjectId, content::Content, decode_text_string,
};
use std::collections::BTreeMap;

const MAX_PAGES: usize = 50;
const MAX_STREAM: usize = 4 << 20;
const ENCRYPTED: &str = "Encrypted PDF document cannot be extracted";

pub(super) fn extract(
    bytes: &[u8],
    format: Format,
    cancel: &CancellationToken,
) -> Result<Extraction, ToolError> {
    // Bound object and cross-reference streams during load. Do not reconstruct
    // a broken xref table or try to recover text from an encrypted document.
    let doc = Document::load_mem_with_options(
        bytes,
        LoadOptions {
            strict: true,
            ..LoadOptions::with_max_decompressed_size(MAX_STREAM)
        },
    )
    .map_err(|e| match e {
        lopdf::Error::InvalidPassword | lopdf::Error::Decryption(_) => failed(ENCRYPTED),
        _ => failed("Malformed PDF document or PDF stream limit exceeded"),
    })?;
    check_cancel(cancel)?;
    if doc.was_encrypted() || doc.trailer.has(b"Encrypt") {
        return Err(failed(ENCRYPTED));
    }
    let title = doc
        .trailer
        .get_deref(b"Info", &doc)
        .and_then(Object::as_dict)
        .and_then(|info| info.get_deref(b"Title", &doc))
        .and_then(decode_text_string)
        .unwrap_or_default();
    let mut out = Output::new(format);
    for (i, id) in doc.page_iter().enumerate() {
        check_cancel(cancel)?;
        if i == MAX_PAGES {
            out.stop("PDF truncated at the 50 page limit");
            break;
        }
        let start = out.text.len();
        if !out.heading(&format!("Page {}", i + 1)) {
            break;
        }
        let body = out.text.len();
        page(&doc, id, &mut out, cancel)?;
        // Don't let generated page labels make a scanned document look readable.
        let text = sanitize(&out.text[body..]);
        if text.trim().is_empty() {
            out.text.truncate(start);
            out.notice("Some PDF pages yielded no text and were skipped; images require OCR");
        } else {
            out.text.truncate(body);
            out.text.push_str(text.trim());
        }
        if out.stopped() {
            break;
        }
    }
    if out.text.is_empty() {
        return Err(failed(
            "No extractable text in the PDF pages inspected (scanned images require OCR)",
        ));
    }
    Ok(out.finish(Method::Pdf, &title))
}

// lopdf's extract_text_with_limit indexes the entire page tree on each call
// and bounds inflated streams, not the text produced by font mappings. Use its
// page, operator and font decoders directly so we can stop at the output limit.
fn page(
    doc: &Document,
    id: ObjectId,
    out: &mut Output,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    let invalid = |_| failed("Cannot extract PDF page: malformed or exceeds stream limit");
    let bytes = doc
        .get_page_content_with_limit(id, MAX_STREAM)
        .map_err(invalid)?;
    let bytes = strip_comments(&bytes);
    check_cancel(cancel)?;
    let fonts = doc.get_page_fonts(id).map_err(invalid)?;
    let mut encodings: BTreeMap<&[u8], Option<Encoding<'_>>> = BTreeMap::new();
    let mut current = None;
    let mut saved = Vec::new();
    let mut line_break = false;
    // Decode one operation at a time: a long vector drawing need not stay in
    // memory, and cancellation or an output cut can stop the decoder early.
    for op in Content::decode_iter(&bytes) {
        check_cancel(cancel)?;
        let op = op.map_err(invalid)?;
        match op.operator.as_str() {
            // The selected font belongs to the graphics state, even across BT/ET.
            "q" => {
                if saved.len() == 256 {
                    return Err(failed("PDF page exceeds the graphics state nesting limit"));
                }
                saved.push(current);
            }
            "Q" => current = saved.pop().flatten(),
            "Tf" => {
                let font = op
                    .operands
                    .first()
                    .and_then(|o| o.as_name().ok())
                    .and_then(|name| fonts.get_key_value(name));
                current = font.map(|(name, _)| name.as_slice());
                if let Some((name, font)) = font
                    && !encodings.contains_key(name.as_slice())
                {
                    if encodings.len() == 64 {
                        return Err(failed("PDF page exceeds the font limit"));
                    }
                    // Identity-H/V composite fonts without a usable ToUnicode
                    // map cannot be decoded reliably; lopdf silently falls back
                    // to StandardEncoding, which fabricates Latin characters.
                    let encoding = font
                        .get_font_encoding_with_limit(doc, 512 << 10)
                        .map_err(invalid)?;
                    let entry = if is_identity_encoding(font, doc)
                        && matches!(encoding, Encoding::SimpleEncoding(b"StandardEncoding"))
                    {
                        None
                    } else {
                        Some(encoding)
                    };
                    encodings.insert(name.as_slice(), entry);
                }
            }
            "T*" | "ET" | "Tm" => line_break = true,
            "Td" | "TD" => {
                line_break |= op.operands.get(1).and_then(|o| o.as_float().ok()) != Some(0.0);
            }
            "Tj" | "TJ" | "'" | "\"" => {
                let Some(entry) = current.and_then(|name| encodings.get(name)) else {
                    out.notice("Some PDF text was skipped because its font could not be resolved");
                    continue;
                };
                let Some(encoding) = entry else {
                    out.notice("Some PDF text uses an unmapped composite font and was skipped");
                    continue;
                };
                if (line_break || matches!(op.operator.as_str(), "'" | "\""))
                    && !out.text.ends_with('\n')
                {
                    out.push("\n");
                }
                line_break = false;
                let Some(value) = op.operands.last() else {
                    continue;
                };
                let operands = match value {
                    Object::Array(items) => items.as_slice(),
                    _ => std::slice::from_ref(value),
                };
                for item in operands {
                    check_cancel(cancel)?;
                    if out.stopped() {
                        return Ok(());
                    }
                    if let Object::String(bytes, _) = item {
                        show(encoding, bytes, out, cancel)?;
                    } else if match item {
                        Object::Integer(spacing) => *spacing < -100,
                        Object::Real(spacing) => *spacing < -100.0,
                        _ => false,
                    } {
                        out.push(" ");
                    }
                }
            }
            _ => {}
        }
        if out.stopped() {
            break;
        }
    }
    Ok(())
}

fn is_identity_encoding(font: &lopdf::Dictionary, doc: &Document) -> bool {
    font.get_deref(b"Encoding", doc)
        .ok()
        .and_then(|o| o.as_name().ok())
        .is_some_and(|name| matches!(name, b"Identity-H" | b"Identity-V"))
}

// lopdf's streaming content parser stops at comments between an operand and its
// operator, treating the error as EOF. Strip comments outside string literals
// and inline image data (BI ... ID ... EI).
fn strip_comments(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !bytes.contains(&b'%') {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut parens = 0usize;
    let mut in_hex = false;
    let mut in_inline_image_dict = false;
    while i < bytes.len() {
        let b = bytes[i];
        if parens > 0 {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if b == b'(' {
                parens += 1;
            } else if b == b')' {
                parens -= 1;
            }
            i += 1;
        } else if in_hex {
            out.push(b);
            if b == b'>' {
                in_hex = false;
            }
            i += 1;
        } else if b == b'%' {
            // Skip until CR or LF, emitting a space so adjacent tokens stay separated.
            out.push(b' ');
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if b == b'<' && bytes.get(i + 1) == Some(&b'<') {
            out.push(b'<');
            out.push(b'<');
            i += 2;
        } else if b == b'>' && bytes.get(i + 1) == Some(&b'>') {
            out.push(b'>');
            out.push(b'>');
            i += 2;
        } else if !in_inline_image_dict
            && b == b'B'
            && bytes.get(i + 1) == Some(&b'I')
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && bytes.get(i + 2).is_some_and(u8::is_ascii_whitespace)
        {
            in_inline_image_dict = true;
            out.push(b'B');
            out.push(b'I');
            i += 2;
        } else if in_inline_image_dict
            && b == b'I'
            && bytes.get(i + 1) == Some(&b'D')
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && bytes.get(i + 2).is_some_and(u8::is_ascii_whitespace)
        {
            // Copy raw inline-image bytes verbatim until whitespace + EI + whitespace/EOF.
            in_inline_image_dict = false;
            out.extend_from_slice(&bytes[i..i + 3]);
            i += 3;
            while i < bytes.len() {
                if bytes[i] == b'E'
                    && bytes.get(i + 1) == Some(&b'I')
                    && bytes[i - 1].is_ascii_whitespace()
                    && bytes.get(i + 2).is_none_or(u8::is_ascii_whitespace)
                {
                    out.push(b'E');
                    out.push(b'I');
                    i += 2;
                    break;
                }
                out.push(bytes[i]);
                i += 1;
            }
        } else {
            if b == b'(' {
                parens = 1;
            } else if b == b'<' {
                in_hex = true;
            }
            out.push(b);
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

fn show(
    encoding: &Encoding<'_>,
    bytes: &[u8],
    out: &mut Output,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    // A single code can map to hundreds of UTF-16 bytes. Bound the temporary
    // decode buffer even for a very long string in a single Tj operation.
    for chunk in bytes.chunks(4096) {
        check_cancel(cancel)?;
        let Ok(text) = encoding.bytes_to_string(chunk) else {
            out.notice("Some PDF text used an unsupported font encoding and was skipped");
            return Ok(());
        };
        out.push(&text);
        if out.stopped() {
            break;
        }
    }
    Ok(())
}
