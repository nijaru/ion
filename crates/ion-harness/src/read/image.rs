use std::{
    fs::File,
    io::{Read, Seek},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use ion_agent::{CancellationToken, TOOL_IMAGE_BYTES, ToolError, ToolOutput};
use ion_ai::ImageData;

use crate::{file, text};

pub(super) fn read(
    f: &mut File,
    len: u64,
    path: &str,
    cancel: &CancellationToken,
) -> Result<Option<ToolOutput>, ToolError> {
    let mut head = [0; 12];
    let n = len.min(head.len() as u64) as usize;
    f.read_exact(&mut head[..n])?;
    f.rewind()?;
    let Some(mime) = signature(&head[..n]) else {
        return Ok(None);
    };
    // Base64 rounds up to whole four-byte groups; reject before reading or encoding the body.
    let room = TOOL_IMAGE_BYTES - mime.len();
    let limit = (room / 4 * 3) as u64;
    if len > limit {
        return Err(ToolError::Failed(format!(
            "Image cannot fit the {TOOL_IMAGE_BYTES}-byte encoded attachment limit. Resize or compress it and retry."
        )));
    }

    let mut buf = Vec::with_capacity(len as usize);
    file::chunks(f, limit, cancel, |chunk| buf.extend_from_slice(chunk))?;
    if !valid(&buf, mime) {
        f.rewind()?;
        return Ok(None);
    }
    Ok(Some(ToolOutput {
        images: vec![ImageData {
            media_type: mime.into(),
            data_b64: STANDARD.encode(&buf),
        }],
        ..text(format!(
            "Read image {path:?} [{mime}] ({} bytes)",
            buf.len()
        ))
    }))
}

pub(crate) fn valid(buf: &[u8], mime: &str) -> bool {
    signature(buf) == Some(mime)
        && match mime {
            "image/png" => static_png(buf),
            "image/jpeg" => jpeg(buf),
            _ => true,
        }
}

fn signature(buf: &[u8]) -> Option<&'static str> {
    if buf.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if buf.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if buf.starts_with(b"RIFF") && buf.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn static_png(buf: &[u8]) -> bool {
    let mut chunks = &buf[8..];
    while let Some(n) = chunks.first_chunk::<4>() {
        let n = u32::from_be_bytes(*n) as usize;
        let Some(chunk) = chunks.get(..n.saturating_add(12)) else {
            return false;
        };
        match &chunk[4..8] {
            b"acTL" => return false,
            b"IEND" => return true,
            _ => chunks = &chunks[chunk.len()..],
        }
    }
    false
}

fn jpeg(buf: &[u8]) -> bool {
    let mut rest = &buf[2..];
    while let Some(markers) = rest.strip_prefix(&[0xff]) {
        let Some(i) = markers.iter().position(|&b| b != 0xff) else {
            return false;
        };
        let tag = markers[i];
        rest = &markers[i + 1..];
        match tag {
            0xf7 => return false,
            0xd9 | 0xda => return true,
            0x01 | 0xd0..=0xd7 => {}
            _ => {
                let Some(n) = rest
                    .first_chunk::<2>()
                    .map(|n| u16::from_be_bytes(*n) as usize)
                else {
                    return false;
                };
                let Some(next) = rest.get(n.max(2)..) else {
                    return false;
                };
                rest = next;
            }
        }
    }
    false
}
