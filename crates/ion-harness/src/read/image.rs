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
    if image_mime(&buf) != Some(mime) {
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

/// Check container framing before attaching bytes, without decoding pixels.
/// This rejects empty and truncated containers, not corrupt compressed data.
pub fn image_mime(buf: &[u8]) -> Option<&'static str> {
    let mime = signature(buf)?;
    let valid = match mime {
        ImageData::PNG => static_png(buf),
        ImageData::JPEG => jpeg(buf),
        ImageData::GIF => gif(buf),
        ImageData::WEBP => webp(buf),
        _ => false,
    };
    valid.then_some(mime)
}

fn gif(buf: &[u8]) -> bool {
    let Some(header) = buf.first_chunk::<13>() else {
        return false;
    };
    let palette = |flags: u8| {
        if flags & 0x80 == 0 {
            0
        } else {
            6 << (flags & 7)
        }
    };
    let mut rest = buf.get(13 + palette(header[10])..).unwrap_or_default();
    let mut frame = false;
    loop {
        let image = match rest {
            [0x3b, ..] => return frame,
            [0x21, _, tail @ ..] => {
                rest = tail;
                false
            }
            [0x2c, _, _, _, _, _, _, _, _, flags, tail @ ..] => {
                // Skip the local color table and LZW minimum code size.
                let Some(data) = tail.get(palette(*flags) + 1..) else {
                    return false;
                };
                rest = data;
                true
            }
            _ => return false,
        };
        while let Some((&size, tail)) = rest.split_first() {
            let Some(next) = tail.get(usize::from(size)..) else {
                return false;
            };
            rest = next;
            if size == 0 {
                break;
            }
            frame |= image;
        }
    }
}

fn webp(buf: &[u8]) -> bool {
    let Some((size, body)) = buf[4..].split_first_chunk::<4>() else {
        return false;
    };
    let Some(mut chunks) = body.get(4..u32::from_le_bytes(*size) as usize) else {
        return false;
    };
    let mut frame = false;
    while let Some((kind, rest)) = chunks.split_first_chunk::<4>() {
        let Some((size, data)) = rest.split_first_chunk::<4>() else {
            return false;
        };
        let n = u32::from_le_bytes(*size) as usize;
        let Some(next) = data.get(n.saturating_add(n % 2)..) else {
            return false;
        };
        frame |= match kind {
            b"VP8 " => n > 10,
            b"VP8L" => n > 5,
            b"ANMF" => n > 24,
            _ => false,
        };
        chunks = next;
    }
    frame && chunks.is_empty()
}

fn signature(buf: &[u8]) -> Option<&'static str> {
    if buf.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageData::PNG)
    } else if buf.starts_with(b"\xff\xd8\xff") {
        Some(ImageData::JPEG)
    } else if buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a") {
        Some(ImageData::GIF)
    } else if buf.starts_with(b"RIFF") && buf.get(8..12) == Some(b"WEBP") {
        Some(ImageData::WEBP)
    } else {
        None
    }
}

fn static_png(buf: &[u8]) -> bool {
    if buf.get(8..16) != Some(b"\0\0\0\rIHDR") {
        return false;
    }
    let mut data = false;
    let mut chunks = &buf[8..];
    while let Some(n) = chunks.first_chunk::<4>() {
        let n = u32::from_be_bytes(*n) as usize;
        let Some(chunk) = chunks.get(..n.saturating_add(12)) else {
            return false;
        };
        match &chunk[4..8] {
            b"acTL" => return false,
            b"IEND" => return data && n == 0,
            b"IDAT" => data |= n > 0,
            _ => {}
        }
        chunks = &chunks[chunk.len()..];
    }
    false
}

fn jpeg(buf: &[u8]) -> bool {
    let mut frame = false;
    let mut rest = &buf[2..];
    while let Some(markers) = rest.strip_prefix(&[0xff]) {
        let Some(i) = markers.iter().position(|&b| b != 0xff) else {
            return false;
        };
        let tag = markers[i];
        rest = &markers[i + 1..];
        match tag {
            0xf7 => return false,
            0xd9 => return false,
            0x01 | 0xd0..=0xd7 => {}
            _ => {
                let Some(n) = rest
                    .first_chunk::<2>()
                    .map(|n| u16::from_be_bytes(*n) as usize)
                else {
                    return false;
                };
                if n < 2 {
                    return false;
                }
                let Some(next) = rest.get(n..) else {
                    return false;
                };
                if tag == 0xda {
                    return frame && n >= 8 && next.windows(2).skip(1).any(|w| w == [0xff, 0xd9]);
                }
                frame |=
                    matches!(tag, 0xc0..=0xcf if !matches!(tag, 0xc4 | 0xc8 | 0xcc)) && n >= 11;
                rest = next;
            }
        }
    }
    false
}
