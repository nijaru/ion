use base64::{Engine, engine::general_purpose::STANDARD};
use ion_ai::ImageData;
use std::{
    io::{self, Read},
    path::Path,
};

// Leave room for stdin and JSON framing in ACP's 4 MiB line after base64 expansion.
const IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// One byte budget for all explicitly named images in a prompt.
#[derive(Default)]
pub struct PromptImages {
    used: usize,
}

impl PromptImages {
    pub fn read(&mut self, path: &Path) -> io::Result<ImageData> {
        let room = IMAGE_BYTES - self.used;
        if !path.is_file() {
            return Err(io::Error::other(format!(
                "image {}: expected a regular file",
                path.display()
            )));
        }
        let mut buf = Vec::new();
        std::fs::File::open(path)?
            .take(room as u64 + 1)
            .read_to_end(&mut buf)?;
        if buf.len() > room {
            return Err(io::Error::other("image exceeds 2 MiB total"));
        }
        let mime = match buf.as_slice() {
            bytes if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
            [0xff, 0xd8, 0xff, ..] => "image/jpeg",
            bytes if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => "image/gif",
            bytes if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
                "image/webp"
            }
            _ => {
                return Err(io::Error::other(format!(
                    "image {}: unsupported image format",
                    path.display()
                )));
            }
        };
        self.used += buf.len();
        Ok(ImageData {
            media_type: mime.into(),
            data_b64: STANDARD.encode(&buf),
        })
    }
}
