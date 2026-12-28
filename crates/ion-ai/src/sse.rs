#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

// A bare NUL cannot be JSON model data. Keep the existing infallible framing API.
pub(crate) const INVALID_DATA: &str = "\0";

#[derive(Debug, Default)]
pub struct SseDecoder {
    line: Vec<u8>,
    data: String,
    event: Option<String>,
    invalid: bool,
    cr: bool,
    started: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.feed_bounded(chunk, usize::MAX)
    }

    // Stop at the first oversized frame. The transport drains earlier events
    // before reporting the limit, even when they arrived in the same chunk.
    pub(crate) fn feed_bounded(&mut self, mut chunk: &[u8], limit: usize) -> Vec<SseEvent> {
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
            if self.over_limit(limit) {
                break;
            }
            self.cr = chunk[i] == b'\r';
            out.extend(self.line());
            if self.over_limit(limit) {
                break;
            }
            chunk = &chunk[i + 1..];
        }
        out
    }

    pub(crate) fn over_limit(&self, limit: usize) -> bool {
        // Count exactly the dispatched payload, not the final synthetic LF.
        // Bound unfinished lines separately, allowing a BOM and `event: `.
        self.data.len().saturating_sub(1) + self.event.as_ref().map_or(0, String::len) > limit
            || self.line.len() > limit.saturating_add(10)
    }

    #[cfg(feature = "http")]
    pub(crate) fn incomplete(&self) -> bool {
        !self.line.is_empty() || !self.data.is_empty() || self.invalid || self.event.is_some()
    }

    #[cfg(feature = "http")]
    pub(crate) fn finish(&mut self) -> Option<SseEvent> {
        if !self.line.is_empty() || self.invalid || self.data.len() <= 1 {
            return None;
        }
        self.dispatch()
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
        let (key, val) = raw
            .iter()
            .position(|&b| b == b':')
            .map_or((raw, b"".as_slice()), |i| (&raw[..i], &raw[i + 1..]));
        let val = val.strip_prefix(b" ").unwrap_or(val);
        match key {
            b"event" => {
                self.event = str::from_utf8(val)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            }
            b"data" if !self.invalid => match str::from_utf8(val) {
                Ok(s) => {
                    self.data.push_str(s);
                    self.data.push('\n');
                }
                Err(_) => self.invalid = true,
            },
            _ => {}
        }
        self.line.clear();
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        if std::mem::take(&mut self.invalid) {
            self.data.clear();
            return Some(SseEvent {
                event,
                data: INVALID_DATA.into(),
            });
        }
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
                ]
            );
        }
    }

    #[cfg(feature = "http")]
    #[test]
    fn eof_dispatches_only_complete_nonempty_data_lines_once() {
        for (raw, expected) in [
            ("data: done\n", Some("done")),
            ("data: a\r\ndata: b\r\n", Some("a\nb")),
            ("data: done", None),
            ("data: a\ndata: unfinished", None),
            ("data:\n", None),
        ] {
            for i in 0..=raw.len() {
                let mut dec = SseDecoder::new();
                assert!(dec.feed(&raw.as_bytes()[..i]).is_empty());
                assert!(dec.feed(&raw.as_bytes()[i..]).is_empty());
                assert_eq!(dec.finish().map(|ev| ev.data).as_deref(), expected);
                assert_eq!(dec.finish(), None);
            }
        }
    }

    #[test]
    fn frame_limit_counts_only_dispatched_bytes_at_every_split() {
        for raw in [
            "data: 12345678\n\n",
            "event: id\r\ndata: abc\r\ndata: de\r\n\r\n",
        ] {
            for limit in [7, 8] {
                for i in 0..=raw.len() {
                    let mut dec = SseDecoder::new();
                    let mut events = dec.feed_bounded(&raw.as_bytes()[..i], limit);
                    if !dec.over_limit(limit) {
                        events.extend(dec.feed_bounded(&raw.as_bytes()[i..], limit));
                    }
                    assert_eq!(dec.over_limit(limit), limit < 8, "{i}: {raw:?}");
                    assert_eq!(events.len(), usize::from(limit == 8));
                }
            }
        }
    }

    #[test]
    fn malformed_utf8_inside_arguments_is_rejected_at_every_split() {
        let raw = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"f\",\"arguments\":\"{\\\"x\\\":\\\"\xc3(\\\"}\"}}]}}]}\n\n";
        for i in 0..=raw.len() {
            let mut sse = SseDecoder::new();
            let mut out = sse.feed(&raw[..i]);
            out.extend(sse.feed(&raw[i..]));
            assert_eq!(out.len(), 1);
            let mut dec = crate::codec::chat::ChatDecoder::new();
            assert!(matches!(dec.feed(&out[0]), Err(crate::WireError::Codec(_))));
        }
    }
}
