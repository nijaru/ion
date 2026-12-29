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
            out.truncate(start);
            out.notice("Some PDF pages yielded no text and were skipped; images require OCR");
        } else {
            out.truncate(body);
            // Replace the already-bounded page body in place even if out.stopped().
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
// Decode each page content stream explicitly so indirect /Filter or
// /DecodeParms references are resolved and undecodable streams fail closed.
fn page_content(
    doc: &Document,
    id: ObjectId,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolError> {
    let invalid = || failed("Cannot extract PDF page: malformed or exceeds stream limit");
    let mut content = Vec::new();
    for stream_id in doc.get_page_contents(id) {
        check_cancel(cancel)?;
        let stream = doc
            .get_object(stream_id)
            .and_then(Object::as_stream)
            .map_err(|_| invalid())?;
        let remaining = MAX_STREAM.saturating_sub(content.len());
        let decoded = if stream.dict.has(b"Filter") {
            let mut resolved = stream.clone();
            let filter = stream
                .dict
                .get_deref(b"Filter", doc)
                .map_err(|_| invalid())?;
            let filter = match filter {
                Object::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let (_, obj) = doc.dereference(item).map_err(|_| invalid())?;
                        out.push(obj.clone());
                    }
                    Object::Array(out)
                }
                other => other.clone(),
            };
            resolved.dict.set("Filter", filter);
            if stream.dict.has(b"DecodeParms") {
                let parms = stream
                    .dict
                    .get_deref(b"DecodeParms", doc)
                    .map_err(|_| invalid())?;
                resolved.dict.set("DecodeParms", parms.clone());
            }
            resolved
                .decompressed_content_with_limit(remaining)
                .map_err(|_| invalid())?
        } else {
            if stream.content.len() > remaining {
                return Err(invalid());
            }
            stream.content.clone()
        };
        if content.len().saturating_add(decoded.len()) > MAX_STREAM {
            return Err(invalid());
        }
        content.extend_from_slice(&decoded);
        content.push(b'\n');
    }
    Ok(content)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum FontKey {
    Page(Vec<u8>),
    ExtGState(Vec<u8>),
}

fn load_font<'a>(
    doc: &'a Document,
    key: FontKey,
    font: &'a lopdf::Dictionary,
    encodings: &mut BTreeMap<FontKey, Option<Encoding<'a>>>,
) -> Result<(), ToolError> {
    if !encodings.contains_key(&key) {
        if encodings.len() == 64 {
            return Err(failed("PDF page exceeds the font limit"));
        }
        // Identity-H/V composite fonts without a usable ToUnicode
        // map cannot be decoded reliably; lopdf silently falls back
        // to StandardEncoding, which fabricates Latin characters.
        let encoding = font
            .get_font_encoding_with_limit(doc, 512 << 10)
            .map_err(|_| failed("Cannot extract PDF page: malformed or exceeds stream limit"))?;
        let entry = if is_identity_encoding(font, doc)
            && !matches!(encoding, Encoding::UnicodeMapEncoding(_))
        {
            None
        } else {
            Some(encoding)
        };
        encodings.insert(key, entry);
    }
    Ok(())
}

fn page(
    doc: &Document,
    id: ObjectId,
    out: &mut Output,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    let invalid = |_| failed("Cannot extract PDF page: malformed or exceeds stream limit");
    let bytes = page_content(doc, id, cancel)?;
    let bytes = strip_comments(&bytes);
    check_cancel(cancel)?;
    let fonts = doc.get_page_fonts(id).map_err(invalid)?;
    let ext_gstate = page_ext_gstate(doc, id);
    let mut encodings: BTreeMap<FontKey, Option<Encoding<'_>>> = BTreeMap::new();
    let mut current: Option<FontKey> = None;
    let mut saved: Vec<Option<FontKey>> = Vec::new();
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
                saved.push(current.clone());
            }
            "Q" => current = saved.pop().flatten(),
            "gs" => {
                if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok())
                    && let Some(font) = ext_gstate
                        .get(name)
                        .and_then(|gs| gs.get_deref(b"Font", doc).ok())
                        .and_then(|f| f.as_array().ok())
                        .and_then(|arr| arr.first())
                        .and_then(|f| doc.dereference(f).ok())
                        .and_then(|(_, obj)| obj.as_dict().ok())
                {
                    let key = FontKey::ExtGState(name.to_vec());
                    load_font(doc, key.clone(), font, &mut encodings)?;
                    current = Some(key);
                }
            }
            "Tf" => {
                let font = op
                    .operands
                    .first()
                    .and_then(|o| o.as_name().ok())
                    .and_then(|name| fonts.get_key_value(name));
                current = font.map(|(name, _)| FontKey::Page(name.clone()));
                if let Some((name, font)) = font {
                    load_font(doc, FontKey::Page(name.clone()), font, &mut encodings)?;
                }
            }
            "T*" | "ET" | "Tm" => line_break = true,
            "Td" | "TD" => {
                line_break |= op.operands.get(1).and_then(|o| o.as_float().ok()) != Some(0.0);
            }
            "Tj" | "TJ" | "'" | "\"" => {
                let Some(entry) = current.as_ref().and_then(|name| encodings.get(name)) else {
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

fn page_ext_gstate<'a>(
    doc: &'a Document,
    id: ObjectId,
) -> BTreeMap<Vec<u8>, &'a lopdf::Dictionary> {
    let mut states = BTreeMap::new();
    let Ok((direct, indirect)) = doc.get_page_resources(id) else {
        return states;
    };
    let mut collect = |res: &'a lopdf::Dictionary| {
        if let Ok(dict) = res.get_deref(b"ExtGState", doc).and_then(Object::as_dict) {
            for (name, val) in dict.iter() {
                if let Ok((_, obj)) = doc.dereference(val)
                    && let Ok(gs) = obj.as_dict()
                {
                    states.entry(name.clone()).or_insert(gs);
                }
            }
        }
    };
    if let Some(res) = direct {
        collect(res);
    }
    for res_id in indirect {
        if let Ok(res) = doc.get_dictionary(res_id) {
            collect(res);
        }
    }
    states
}

fn show(
    encoding: &Encoding<'_>,
    bytes: &[u8],
    out: &mut Output,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    if matches!(encoding, Encoding::UnicodeMapEncoding(_)) {
        return show_cmap(encoding, bytes, out, cancel);
    }
    // Bound the temporary decode buffer for very long Tj strings. For UTF-16BE
    // predefined CMaps, keep 2-byte alignment and avoid splitting surrogate pairs.
    let mut pos = 0;
    while pos < bytes.len() {
        check_cancel(cancel)?;
        let mut end = (pos + 4096).min(bytes.len());
        if end + 2 <= bytes.len()
            && matches!(encoding, Encoding::SimpleEncoding(_))
            && (end - pos).is_multiple_of(2)
        {
            let unit = u16::from_be_bytes([bytes[end - 2], bytes[end - 1]]);
            if (0xD800..=0xDBFF).contains(&unit) {
                end += 2;
            }
        }
        let text = match encoding.bytes_to_string(&bytes[pos..end]) {
            Ok(text) => text,
            Err(_) => {
                out.notice("Some PDF text used an unsupported font encoding and was skipped");
                return Ok(());
            }
        };
        out.push(&text);
        pos = end;
        if out.stopped() {
            break;
        }
    }
    Ok(())
}

// Decode ToUnicode CMaps code-by-code so variable-width (1..=4 byte) source
// codes are never split across fixed chunk boundaries and memory stays O(1).
fn show_cmap(
    encoding: &Encoding<'_>,
    bytes: &[u8],
    out: &mut Output,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    let Encoding::UnicodeMapEncoding(cmap) = encoding else {
        return Ok(());
    };
    let mut pos = 0;
    let mut buf = String::new();
    let mut next_cancel = 4096;
    while pos < bytes.len() {
        if pos >= next_cancel {
            check_cancel(cancel)?;
            next_cancel = pos + 4096;
        }
        let mut code = 0u32;
        let mut matched = None;
        let max_len = (bytes.len() - pos).min(4);
        for len in 1..=max_len {
            code = (code << 8) | u32::from(bytes[pos + len - 1]);
            if let Some(units) = cmap.get(code, len as u8) {
                matched = Some((len, units));
                break;
            }
        }
        if let Some((len, units)) = matched {
            buf.clear();
            for ch in char::decode_utf16(units) {
                buf.push(ch.unwrap_or('\u{FFFD}'));
            }
            out.push(&buf);
            pos += len;
        } else {
            // Unmapped sequence: probe lopdf's codespace width so we advance by
            // the exact codespace length (1..=4) without desyncing subsequent codes.
            let step = unmapped_code_len(encoding, &bytes[pos..pos + max_len]);
            out.push("\u{FFFD}");
            pos += step;
        }
        if out.stopped() {
            break;
        }
    }
    Ok(())
}

fn unmapped_code_len(encoding: &Encoding<'_>, slice: &[u8]) -> usize {
    // All prefixes 1..=slice.len() already missed cmap.get(). If slice[..len]
    // is a complete codespace entry, appending slice[len] starts a second code
    // so lopdf decodes at least 2 chars; otherwise slice[..len + 1] stays a
    // single unmapped code and decodes to 1 replacement char.
    for len in 1..slice.len() {
        if encoding
            .bytes_to_string(&slice[..=len])
            .is_ok_and(|s| s.chars().count() >= 2)
        {
            return len;
        }
    }
    slice.len()
}
