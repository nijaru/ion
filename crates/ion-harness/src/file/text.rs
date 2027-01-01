#[derive(Default)]
pub(crate) struct TextCheck {
    invalid: bool,
    tail: [u8; 4],
    len: usize,
}

impl TextCheck {
    pub(crate) fn push(&mut self, buf: &[u8]) -> bool {
        self.invalid = self.invalid || super::has_nul(buf) || !self.utf8(buf);
        !self.invalid
    }

    fn utf8(&mut self, mut buf: &[u8]) -> bool {
        if self.len != 0 {
            let n = (4 - self.len).min(buf.len());
            self.tail[self.len..self.len + n].copy_from_slice(&buf[..n]);
            match std::str::from_utf8(&self.tail[..self.len + n]) {
                Ok(_) => buf = &buf[n..],
                Err(err) if err.error_len().is_none() => {
                    if err.valid_up_to() == 0 {
                        self.len += n;
                        return true;
                    }
                    buf = &buf[err.valid_up_to() - self.len..];
                }
                Err(_) => return false,
            }
            self.len = 0;
        }
        match std::str::from_utf8(buf) {
            Ok(_) => true,
            Err(err) if err.error_len().is_none() => {
                let tail = &buf[err.valid_up_to()..];
                self.tail[..tail.len()].copy_from_slice(tail);
                self.len = tail.len();
                true
            }
            Err(_) => false,
        }
    }

    pub(crate) fn complete(&self) -> bool {
        !self.invalid && self.len == 0
    }
}
