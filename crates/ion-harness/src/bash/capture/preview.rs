use std::collections::VecDeque;

use ion_session::transcript::OutputText;

const LINES: usize = 2000;

pub(super) struct Preview {
    stdout: Pending,
    stderr: Pending,
    last: Rows,
    first_err: Option<Row>,
    last_err: Option<Row>,
    cap: usize,
    total: usize,
    clipped: bool,
}

#[derive(Default)]
struct Pending {
    buf: VecDeque<u8>,
    filter: OutputText,
    open: bool,
    clipped: bool,
}

#[derive(Clone)]
struct Row {
    n: usize,
    text: String,
}

#[derive(Default)]
struct Rows {
    bytes: usize,
    rows: VecDeque<Row>,
}

impl Preview {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            stdout: Pending::default(),
            stderr: Pending::default(),
            last: Rows::default(),
            first_err: None,
            last_err: None,
            cap,
            total: 0,
            clipped: false,
        }
    }

    pub(super) fn push(&mut self, buf: &[u8], err: bool) {
        for chunk in buf.split_inclusive(|&b| b == b'\n') {
            let pending = if err {
                &mut self.stderr
            } else {
                &mut self.stdout
            };
            pending.open = true;
            pending
                .buf
                .extend(chunk.iter().copied().filter(|&b| pending.filter.keeps(b)));
            let n = pending.buf.len().saturating_sub(self.cap);
            pending.clipped |= n != 0;
            pending.buf.drain(..n);
            if chunk.ends_with(b"\n") {
                self.line(err);
            }
        }
    }

    fn line(&mut self, err: bool) {
        let pending = if err {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        if !pending.open {
            return;
        }
        self.total += 1;
        let buf = pending.buf.make_contiguous();
        let start = if pending.clipped {
            buf.iter()
                .position(|b| b & 0xc0 != 0x80)
                .unwrap_or(buf.len())
        } else {
            0
        };
        let text = String::from_utf8_lossy(&buf[start..]).into_owned();
        self.clipped |= pending.clipped;
        pending.buf.clear();
        pending.open = false;
        pending.clipped = false;
        let row = Row {
            n: self.total,
            text,
        };
        if err && !row.text.trim().is_empty() {
            if self.first_err.is_none() {
                self.first_err = Some(row.clone());
            }
            self.last_err = Some(row.clone());
        }
        self.last.push(row, self.cap);
    }

    pub(super) fn tail(&self) -> String {
        const ROWS: usize = 4;
        const BYTES: usize = 512;
        let mut lines = Vec::with_capacity(ROWS);
        for pending in [&self.stderr, &self.stdout] {
            if pending.open {
                let n = pending.buf.len().saturating_sub(BYTES);
                let bytes = pending.buf.iter().skip(n).copied();
                let buf: Vec<_> = if n != 0 || pending.clipped {
                    bytes.skip_while(|b| b & 0xc0 == 0x80).collect()
                } else {
                    bytes.collect()
                };
                lines.push(last_update(&String::from_utf8_lossy(&buf)).to_owned());
            }
        }
        for row in self.last.rows.iter().rev().take(ROWS - lines.len()) {
            let s = last_update(&row.text);
            let at = s.ceil_char_boundary(s.len().saturating_sub(BYTES));
            lines.push(s[at..].into());
        }
        lines.reverse();
        lines.join("\n")
    }

    pub(super) fn end(&mut self) {
        self.line(false);
        self.line(true);
    }

    pub(super) fn truncated(&self, room: usize) -> bool {
        self.clipped || self.total > self.last.rows.len() || self.last.bytes > room
    }

    pub(super) fn render(
        &self,
        cap: usize,
        label: &str,
        error: bool,
        spill: Option<&str>,
        complete: bool,
    ) -> (String, bool) {
        let label = &label[..label.floor_char_boundary(cap)];
        let room = cap - label.len();
        let mut out = label.to_owned();
        if spill.is_none() && complete && !self.truncated(room) {
            for row in &self.last.rows {
                out.push_str(&row.text);
            }
            if out.is_empty() && cap >= "(no output)".len() {
                out.push_str("(no output)");
            }
            return (out, false);
        }

        let mut diagnostics = String::new();
        let mut ids = [0; 2];
        if error && let Some(first) = &self.first_err {
            let last = self.last_err.as_ref().filter(|last| last.n != first.n);
            let budget = room / 3;
            let half = if last.is_some() { budget / 2 } else { budget };
            // Leave a long final diagnostic in the tail instead of replacing it
            // with a prefix that drops the actual error at the end of the line.
            if (first.n != self.total || first.text.len() <= half)
                && diagnostic(&mut diagnostics, first, half, false)
            {
                ids[0] = first.n;
            }
            let left = budget - diagnostics.len();
            if let Some(last) = last
                && (last.n != self.total || last.text.len() <= left)
                && diagnostic(&mut diagnostics, last, left, true)
            {
                ids[1] = last.n;
            }
        }
        let room = room - diagnostics.len();
        // A spill path shouldn't consume the last useful bytes of the error.
        let allowance = room.saturating_sub(16);
        let marker = if complete {
            "[Truncated]\n"
        } else {
            "[Partial output]\n"
        };
        let mut note = if marker.len() < room {
            marker.to_owned()
        } else {
            String::new()
        };
        let mut used_path = false;
        let mut detail = None;
        let mut n = room - note.len();
        if let Some(path) = spill {
            let kind = if complete {
                "Full output"
            } else {
                "Partial output"
            };
            let location = format!("{kind}: {path}]\n");
            if location.len() < allowance {
                note = format!("[{location}");
                used_path = true;
                n = room - note.len();
                // Promoted diagnostics need not form a contiguous line range.
                if diagnostics.is_empty() {
                    let limit = if cap == crate::CAP {
                        "50.0KB".to_owned()
                    } else {
                        format!("{cap} byte")
                    };
                    let range = format!("[Showing lines {0}-{0}", self.total);
                    let tail = format!("[Showing tail of line {}", self.total);
                    let bytes = format!(" of {} ({limit} limit). {location}", self.total);
                    let lines = format!(" of {} ({LINES} line limit). {location}", self.total);
                    let reserved = range.len().max(tail.len()) + bytes.len().max(lines.len());
                    if reserved <= allowance {
                        n = room - reserved;
                        detail = Some((bytes, lines));
                    }
                }
            }
        }
        let mut partial = false;
        let mut suffix: Vec<(usize, &str)> = Vec::new();
        let rows = LINES - ids.iter().filter(|&&id| id != 0).count();
        for row in self
            .last
            .rows
            .iter()
            .rev()
            .filter(|row| !ids.contains(&row.n))
            .take(rows)
        {
            if row.text.len() > n {
                if suffix.iter().all(|(_, s)| s.trim().is_empty()) {
                    let i = row.text.ceil_char_boundary(row.text.len() - n);
                    if i < row.text.len() {
                        partial = true;
                        suffix.push((row.n, &row.text[i..]));
                    }
                }
                break;
            }
            suffix.push((row.n, row.text.as_str()));
            n -= row.text.len();
        }
        if let Some((bytes, lines)) = detail
            && let Some(&(first, _)) = suffix.last()
        {
            let rest = if suffix.len() == LINES && first > 1 {
                lines
            } else {
                bytes
            };
            note = if partial {
                format!("[Showing tail of line {first}{rest}")
            } else {
                format!("[Showing lines {first}-{}{rest}", self.total)
            };
        }
        out.push_str(&note);
        out.push_str(&diagnostics);
        for (_, s) in suffix.into_iter().rev() {
            out.push_str(s);
        }
        (out, used_path)
    }
}

fn last_update(s: &str) -> &str {
    s.trim_end_matches(['\n', '\r'])
        .rsplit('\r')
        .next()
        .unwrap_or_default()
}

fn diagnostic(out: &mut String, row: &Row, cap: usize, tail: bool) -> bool {
    let room = cap.saturating_sub(1);
    let s = row.text.trim_end_matches('\n');
    let s = if tail {
        &s[s.ceil_char_boundary(s.len().saturating_sub(room))..]
    } else {
        &s[..s.floor_char_boundary(room.min(s.len()))]
    };
    if s.is_empty() {
        return false;
    }
    out.push_str(s);
    out.push('\n');
    true
}

impl Rows {
    fn push(&mut self, row: Row, cap: usize) {
        self.bytes += row.text.len();
        self.rows.push_back(row);
        // Keep the row straddling the byte boundary: if only blank lines
        // follow it, its suffix may be the last useful diagnostic.
        while let Some(first) = self.rows.front() {
            let remaining = self.bytes - first.text.len();
            if self.rows.len() <= LINES && remaining < cap {
                break;
            }
            self.rows.pop_front();
            self.bytes = remaining;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_escapes_split_across_reads_without_consuming_the_other_stream() {
        let mut p = Preview::new(2048);
        p.push(b"\x1b[3", true);
        p.push(b"other stream\n", false);
        assert_eq!(p.tail().trim(), "other stream");
        p.push(b"1merror\x1b]8;;https://example.com\x1b", true);
        assert_eq!(p.tail(), "other stream\nerror");
        p.push(b"\\detail\x1b]8;;\x07\x1b[0m\n", true);
        p.end();
        assert_eq!(
            p.render(2048, "", false, None, true).0,
            "other stream\nerrordetail\n"
        );
    }

    #[test]
    fn live_tail_bounds_lines_and_keeps_the_latest_carriage_return_update() {
        let mut p = Preview::new(2048);
        p.push(b"too old\nfirst\nsecond\nthird\n0%\r50%", false);
        assert_eq!(p.tail(), "first\nsecond\nthird\n50%");
        p.push(b"\r100%\r\n", false);
        p.push("界".repeat(300).as_bytes(), true);
        let tail = p.tail();
        let (lines, last) = tail.rsplit_once('\n').unwrap();
        assert_eq!(lines, "second\nthird\n100%");
        assert!(last.len() <= 512 && last.ends_with('界'));
        p.end();
        assert!(
            p.render(2048, "", false, None, true)
                .0
                .contains("0%\r50%\r100%")
        );
    }
}
