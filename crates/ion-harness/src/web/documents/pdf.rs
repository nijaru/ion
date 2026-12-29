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
            out.warning = Some("PDF truncated at the 50 page limit");
            break;
        }
        let start = out.text.len();
        out.heading(&format!("Page {}", i + 1));
        let body = out.text.len();
        page(&doc, id, &mut out, cancel)?;
        // Don't let generated page labels make a scanned document look readable.
        let text = sanitize(&out.text[body..]);
        if text.trim().is_empty() {
            out.text.truncate(start);
        } else {
            out.text.truncate(body);
            out.text.push_str(text.trim());
        }
        if out.warning.is_some() {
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
    let content = Content::decode(&bytes).map_err(invalid)?;
    let fonts = doc.get_page_fonts(id).map_err(invalid)?;
    let mut encodings = BTreeMap::new();
    let mut current = None;
    for op in &content.operations {
        check_cancel(cancel)?;
        if out.warning.is_some() {
            break;
        }
        match op.operator.as_str() {
            "Tf" => {
                let name = op.operands.first().and_then(|o| o.as_name().ok());
                current = None;
                if let Some(name) = name
                    && let Some(font) = fonts.get(name)
                {
                    if !encodings.contains_key(name) {
                        if encodings.len() == 64 {
                            return Err(failed("PDF page exceeds the font limit"));
                        }
                        let encoding = font
                            .get_font_encoding_with_limit(doc, 512 << 10)
                            .map_err(invalid)?;
                        encodings.insert(name, encoding);
                    }
                    current = encodings.get(name);
                }
            }
            "T*" | "ET" | "Td" | "TD" | "Tm" => {
                if !out.text.ends_with('\n') {
                    out.push("\n");
                }
            }
            "Tj" | "TJ" | "'" | "\"" => {
                let Some(encoding) = current else { continue };
                if matches!(op.operator.as_str(), "'" | "\"") && !out.text.ends_with('\n') {
                    out.push("\n");
                }
                let Some(value) = op.operands.last() else {
                    continue;
                };
                let operands = match value {
                    Object::Array(items) => items.as_slice(),
                    _ => std::slice::from_ref(value),
                };
                for item in operands {
                    if out.warning.is_some() {
                        break;
                    }
                    if let Object::String(bytes, _) = item {
                        show(encoding, bytes, out)?;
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
    }
    Ok(())
}

fn show(encoding: &Encoding<'_>, bytes: &[u8], out: &mut Output) -> Result<(), ToolError> {
    // A single code can map to hundreds of UTF-16 bytes. Bound the temporary
    // decode buffer even for a very long string in a single Tj operation.
    for chunk in bytes.chunks(4096) {
        let text = encoding
            .bytes_to_string(chunk)
            .map_err(|_| failed("Unsupported PDF font encoding"))?;
        out.push(&text);
        if out.warning.is_some() {
            break;
        }
    }
    Ok(())
}
