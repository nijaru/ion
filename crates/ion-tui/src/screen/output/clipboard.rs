use std::io::{self, Write};

use base64::{Engine, engine::general_purpose::STANDARD};

use super::{ShadowDiff, WriteStatus};

impl<W: Write> ShadowDiff<W> {
    pub(crate) fn request_clipboard(&mut self, text: &str) -> io::Result<WriteStatus> {
        self.require_idle()?;
        if text.len() > super::CLIPBOARD_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Clipboard text exceeds 64 KiB",
            ));
        }
        let mut osc = String::with_capacity(8 + text.len().div_ceil(3) * 4);
        osc.push_str("\x1b]52;c;");
        STANDARD.encode_string(text, &mut osc);
        osc.push('\x07');
        self.queue(osc.into_bytes(), None, None, None, Vec::new(), None);
        if let Some(p) = &mut self.pending {
            p.clipboard = true;
        }
        self.drain()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::Frame;

    #[test]
    fn blocked_clipboard_request_survives_resize_without_committing_a_frame() {
        struct Sink<'a>(&'a Cell<usize>, Vec<u8>);
        impl Write for Sink<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let n = self.0.get().min(buf.len());
                if n == 0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.0.set(self.0.get() - n);
                self.1.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let room = Cell::new(usize::MAX);
        let mut out = ShadowDiff::new(Sink(&room, Vec::new()));
        let frame = Frame::new(80, 24);
        out.paint(frame.clone()).unwrap();
        let start = out.out.1.len();
        out.request_clipboard("first").unwrap();
        assert_eq!(out.shadow(), Some(&frame));

        room.set(0);
        assert_eq!(
            out.request_clipboard("abc\n").unwrap(),
            WriteStatus::Accepted
        );
        out.set_geometry((42, 14));
        room.set(7);
        assert_eq!(out.drain().unwrap(), WriteStatus::Accepted);
        room.set(usize::MAX);
        assert_eq!(out.drain().unwrap(), WriteStatus::Drained);
        assert!(out.shadow().is_none());
        assert_eq!(
            &out.out.1[start..],
            b"\x1b]52;c;Zmlyc3Q=\x07\x1b]52;c;YWJjCg==\x07"
        );
    }
}
