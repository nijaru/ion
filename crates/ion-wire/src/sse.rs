#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseDecoder {
    line: Vec<u8>,
    data: String,
    event: Option<String>,
    cr: bool,
    started: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, mut chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        while !chunk.is_empty() {
            if std::mem::take(&mut self.cr) && chunk[0] == b'\n' {
                chunk = &chunk[1..];
            }
            let Some(i) = memchr::memchr2(b'\n', b'\r', chunk) else {
                self.line.extend_from_slice(chunk);
                break;
            };
            self.line.extend_from_slice(&chunk[..i]);
            self.cr = chunk[i] == b'\r';
            out.extend(self.line());
            chunk = &chunk[i + 1..];
        }
        out
    }

    pub fn finish(&mut self) -> Option<SseEvent> {
        self.cr = false;
        if !self.line.is_empty() {
            self.line();
        }
        self.dispatch()
    }

    #[cfg(feature = "http")]
    pub(crate) fn buffered(&self) -> usize {
        self.line.len() + self.data.len() + self.event.as_ref().map_or(0, String::len)
    }

    fn line(&mut self) -> Option<SseEvent> {
        let mut raw = self.line.as_slice();
        if !std::mem::replace(&mut self.started, true) {
            raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
        }
        if raw.is_empty() {
            self.line.clear();
            return self.dispatch();
        }
        let s = String::from_utf8_lossy(raw);
        let (key, val) = s.split_once(':').unwrap_or((&s, ""));
        let val = val.strip_prefix(' ').unwrap_or(val);
        match key {
            "event" => self.event = (!val.is_empty()).then(|| val.to_owned()),
            "data" => {
                self.data.push_str(val);
                self.data.push('\n');
            }
            _ => {}
        }
        self.line.clear();
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        self.data.pop()?;
        Some(SseEvent {
            event,
            data: std::mem::take(&mut self.data),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_at_every_byte() {
        let raw = "\u{feff}: ignored\r\nevent: update\r\ndata: naïve 🐈\ndata:  again\r\n\r\ndata:\n\nid: ignored\rdata: tail";
        for i in 0..=raw.len() {
            let mut dec = SseDecoder::new();
            let mut out = dec.feed(&raw.as_bytes()[..i]);
            out.extend(dec.feed(&raw.as_bytes()[i..]));
            out.extend(dec.finish());
            assert_eq!(
                out,
                [
                    SseEvent {
                        event: Some("update".into()),
                        data: "naïve 🐈\n again".into()
                    },
                    SseEvent {
                        event: None,
                        data: String::new()
                    },
                    SseEvent {
                        event: None,
                        data: "tail".into()
                    },
                ]
            );
            assert!(dec.finish().is_none());
        }
    }
}
