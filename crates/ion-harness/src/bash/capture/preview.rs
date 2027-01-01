use std::collections::VecDeque;

use crate::bash::diagnostic_rank;

use ion_session::transcript::OutputText;

const LINES: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Coverage {
    Complete,
    Partial,
    Capped,
}

pub(super) struct Preview {
    stdout: Pending,
    stderr: Pending,
    last: Rows,
    raw_lines: usize,
    raw_text: crate::file::TextCheck,
    focus: Focus,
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
    raw_lines: Option<(usize, usize)>,
    clipped: bool,
}

#[derive(Clone)]
struct Row {
    stderr: bool,
    n: usize,
    raw_lines: (usize, usize),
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
            raw_lines: 0,
            raw_text: crate::file::TextCheck::default(),
            focus: Focus::default(),
            first_err: None,
            last_err: None,
            cap,
            total: 0,
            clipped: false,
        }
    }

    pub(super) fn push(&mut self, buf: &[u8], err: bool) {
        // Read validates the entire raw file, not the sanitized page or each pipe.
        self.raw_text.push(buf);
        for chunk in buf.split_inclusive(|&b| b == b'\n') {
            let pending = if err {
                &mut self.stderr
            } else {
                &mut self.stdout
            };
            // The spill interleaves pipe reads, not completed preview rows.
            let line = self.raw_lines + 1;
            pending.raw_lines.get_or_insert((line, line)).1 = line;
            self.raw_lines += usize::from(chunk.ends_with(b"\n"));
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
        let Some(raw_lines) = pending.raw_lines.take() else {
            return;
        };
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
        pending.clipped = false;
        let row = Row {
            stderr: err,
            n: self.total,
            raw_lines,
            text,
        };
        if err && !row.text.trim().is_empty() {
            if self.first_err.is_none() {
                self.first_err = Some(row.clone());
            }
            self.last_err = Some(row.clone());
        }
        self.focus.observe(&row, &self.last);
        self.last.push(row, self.cap);
    }

    pub(super) fn diagnostic(&self) -> String {
        let Some(row) = self
            .focus
            .rows
            .first()
            .or(self.first_err.as_ref())
            .or_else(|| {
                self.last
                    .rows
                    .iter()
                    .rev()
                    .find(|r| !r.text.trim().is_empty())
            })
        else {
            return String::new();
        };
        let mut text = String::new();
        // Keep the selected cause first for a compact terminal line, then
        // its source location and final output for a checkpoint.
        for line in [Some(row), self.focus.frame.as_ref(), self.last.rows.back()]
            .into_iter()
            .flatten()
        {
            if line.n == row.n && !text.is_empty() {
                continue;
            }
            let remaining = ion_session::ToolEvidence::MAX_DIAGNOSTIC - text.len();
            let s = line.text.trim();
            if remaining < 2 || s.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&s[..s.floor_char_boundary(remaining - 1)]);
        }
        text
    }

    pub(super) fn tail(&self) -> String {
        const ROWS: usize = 4;
        const BYTES: usize = 512;
        let mut lines = Vec::with_capacity(ROWS);
        for pending in [&self.stderr, &self.stdout] {
            if pending.raw_lines.is_some() {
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

    pub(super) fn budget(&self, cap: usize, error: bool) -> usize {
        if error && !self.focus.rows.is_empty() {
            cap.min(4096)
        } else {
            cap
        }
    }

    pub(super) fn truncated(&self, room: usize, error: bool) -> bool {
        self.clipped
            || self.total > self.last.rows.len()
            || self.last.bytes > room
            || (error && !self.focus.rows.is_empty() && self.total > 64)
    }

    pub(super) fn render(
        &self,
        cap: usize,
        label: &str,
        error: bool,
        spill: Option<&str>,
        coverage: Coverage,
    ) -> (String, bool) {
        let complete = coverage == Coverage::Complete;
        let label = &label[..label.floor_char_boundary(cap)];
        let room = cap - label.len();
        let mut out = label.to_owned();
        if spill.is_none() && complete && !self.truncated(room, error) {
            for row in &self.last.rows {
                out.push_str(&row.text);
            }
            if out.is_empty() && cap >= "(no output)".len() {
                out.push_str("(no output)");
            }
            return (out, false);
        }

        let mut diagnostics = String::new();
        let mut ids = Vec::new();
        let focused = error && !self.focus.rows.is_empty();
        if focused {
            let budget = room / 2;
            for row in &self.focus.rows {
                let left = budget - diagnostics.len();
                if (row.n == self.total && row.text.len() > left)
                    || !diagnostic(&mut diagnostics, row, left, false)
                {
                    break;
                }
                // The exception gets first claim on space, even if its
                // source path is longer than the entire preview budget.
                if ids.is_empty()
                    && let Some(frame) = &self.focus.frame
                    && frame.text.len() <= budget - diagnostics.len()
                {
                    diagnostics.insert_str(0, &frame.text);
                }
                ids.push(row.n);
            }
        } else if error && let Some(first) = &self.first_err {
            let last = self.last_err.as_ref().filter(|last| last.n != first.n);
            let budget = room / 3;
            let half = if last.is_some() { budget / 2 } else { budget };
            // Leave a long final diagnostic in the tail instead of replacing it
            // with a prefix that drops the actual error at the end of the line.
            if (first.n != self.total || first.text.len() <= half)
                && diagnostic(&mut diagnostics, first, half, false)
            {
                ids.push(first.n);
            }
            let left = budget - diagnostics.len();
            if let Some(last) = last
                && (last.n != self.total || last.text.len() <= left)
                && diagnostic(&mut diagnostics, last, left, true)
            {
                ids.push(last.n);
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
                // Missing EOF does not invalidate offsets into flushed bytes.
                // A storage cap can leave the diagnostic outside the file.
                if coverage != Coverage::Capped
                    && self.raw_text.complete()
                    && focused
                    && !ids.is_empty()
                    && let Some(first) = self.focus.rows.first()
                {
                    // A result can outlive the current tool selection. Describe
                    // the raw log without assuming that Read is available.
                    let (start, end) = first.raw_lines;
                    let hint = if end - start >= 12 {
                        format!("[Log fragments: lines {start} and {end}]\n")
                    } else {
                        let offset = self
                            .focus
                            .frame
                            .as_ref()
                            .map(|frame| frame.raw_lines.0)
                            .filter(|&line| end - line < 12)
                            .unwrap_or(start);
                        format!("[Log lines: offset={offset} limit=12]\n")
                    };
                    if hint.len() <= n.saturating_sub(16) {
                        note.push_str(&hint);
                        n -= hint.len();
                    }
                }
                // Promoted diagnostics need not form a contiguous line range.
                if diagnostics.is_empty() {
                    let limit = format!("{cap} byte");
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
        // Don't move earlier noise after a final failure. The last visible
        // lines also feed the head/tail excerpt retained across compaction.
        let after = if focused {
            ids.first().copied().unwrap_or_default()
        } else {
            0
        };
        const GAP: &str = "[… tail …]\n";
        let separate = after != 0 && n >= GAP.len() + 16;
        if separate {
            n -= GAP.len();
        }
        let rows = if focused { 24 } else { LINES - ids.len() };
        for row in self
            .last
            .rows
            .iter()
            .rev()
            .take_while(|row| row.n > after)
            .filter(|row| !ids.contains(&row.n))
            .take(rows)
        {
            if row.text.len() > n {
                if suffix.iter().all(|(_, s)| s.trim().is_empty()) {
                    let i = row.text.ceil_char_boundary(row.text.len() - n);
                    if i < row.text.len() {
                        partial = true;
                        let tail = &row.text[i..];
                        // Only discard redraws from an already partial line.
                        // Keep arbitrary CR-delimited data and diagnostics intact.
                        let tail = if used_path && complete && !error && !row.stderr {
                            progress_tail(tail)
                        } else {
                            tail
                        };
                        suffix.push((row.n, tail));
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
        if separate
            && let Some((first, _)) = suffix.last()
            && (partial || *first > after + ids.len())
        {
            out.push_str(GAP);
        }
        for (_, s) in suffix.into_iter().rev() {
            out.push_str(s);
        }
        (out, used_path)
    }
}

// Keep the first concrete cause over test-runner banners and summaries.
// Capture a few following rows on the same pipe for locations and diffs.
#[derive(Default)]
struct Focus {
    rank: usize,
    frame: Option<Row>,
    rows: Vec<Row>,
}

impl Focus {
    fn observe(&mut self, row: &Row, recent: &Rows) {
        let rank = diagnostic_rank(&row.text, self.rank);
        if rank <= self.rank {
            if self.rows.len() < 5 && self.rows.first().is_some_and(|r| r.stderr == row.stderr) {
                self.rows.push(row.clone());
            }
            return;
        }
        self.rank = rank;
        // A Python traceback puts the innermost frame before the exception,
        // optionally separated by source and caret lines on the same pipe.
        self.frame = recent
            .rows
            .iter()
            .rev()
            .filter(|r| r.stderr == row.stderr)
            .take(3)
            .take_while(|r| r.text.starts_with(char::is_whitespace))
            .find(|r| r.text.trim_start().starts_with("File \"") && r.text.contains("\", line "))
            .cloned();
        self.rows.clear();
        self.rows.push(row.clone());
    }
}

fn progress_tail(s: &str) -> &str {
    let body = s.trim_end_matches(['\n', '\r']);
    if let Some((updates, last)) = body.rsplit_once('\r')
        && last.ends_with('%')
        && updates.contains('\r')
        && updates
            .trim_start_matches('\r')
            .split('\r')
            .all(|u| u.ends_with('%'))
    {
        &s[body.len() - last.len()..]
    } else {
        s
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
    fn structured_failure_keeps_the_best_cause_before_the_tail() {
        for (output, cause) in [
            ("checking inputs\nfile missing", "file missing"),
            (
                "FAIL tests\nerror[E0308]: mismatch\nerror: build failed",
                "error[E0308]: mismatch",
            ),
            (
                "Traceback (most recent call last):\nValueError: invalid\ncleaning up",
                "ValueError: invalid",
            ),
            (
                "FAIL first\nFAIL second\npricing: checked subtotal 1800 USD",
                "FAIL first",
            ),
        ] {
            let mut preview = Preview::new(2048);
            preview.push(output.as_bytes(), false);
            preview.end();
            assert_eq!(preview.diagnostic().lines().next(), Some(cause));
        }
    }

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
            p.render(2048, "", false, None, Coverage::Complete).0,
            "other stream\nerrordetail\n"
        );
    }

    #[test]
    fn focused_context_tracks_spill_lines_not_pipe_completion_order() {
        let mut p = Preview::new(4096);
        p.push(b"prefix\n\x1b[31mer", true);
        p.push(b"other\nstream\n", false);
        p.push(b"ror[E0308]: mismatch\x1b[0m\n", true);
        p.push(b"not context\n", false);
        p.push(" --> src/界.rs:4:2\n".as_bytes(), true);
        p.push(&b".\n".repeat(100), false);
        p.end();
        assert!(p.truncated(4096, true));
        assert!(!p.truncated(4096, false));
        let (view, kept) = p.render(4096, "", true, Some("log"), Coverage::Complete);
        assert!(kept && view.contains("offset=2 limit=12"));
        assert!(view.contains("error[E0308]: mismatch\n --> src/界.rs:4:2"));
        assert!(!view.contains("not context"));
        for cap in 0..256 {
            let (view, _) = p.render(cap, "failed\n", true, Some("log"), Coverage::Capped);
            assert!(view.len() <= cap && !view.contains('�'));
            assert!(!view.contains("Full output") && !view.contains("offset="));
        }
    }

    #[test]
    fn split_diagnostic_outside_one_page_identifies_both_fragments() {
        let mut p = Preview::new(4096);
        p.push(b"prefix\ner", true);
        p.push(&b"noise\n".repeat(20), false);
        p.push(b"ror[E0308]: mismatch\n", true);
        p.push(&b"cleanup\n".repeat(100), false);
        p.end();
        let view = p.render(4096, "", true, Some("log"), Coverage::Complete).0;
        assert!(view.contains("error[E0308]: mismatch"));
        assert!(view.contains("[Log fragments: lines 2 and 22]"), "{view}");
    }

    #[test]
    fn traceback_does_not_displace_the_exception_or_mix_streams() {
        let mut p = Preview::new(4096);
        p.push(b"  File \"actual.py\", line 42\n", true);
        p.push(&b"noise\n".repeat(20), false);
        p.push(b"  File \"other.py\", line 1\n", false);
        p.push(b"ValueError: invalid input\n", true);
        p.push(&b"cleanup\n".repeat(100), true);
        p.end();
        let view = p.render(4096, "", true, Some("log"), Coverage::Complete).0;
        assert!(view.contains("actual.py") && !view.contains("other.py"));
        assert!(view.contains("offset=23 limit=12"));
        let tiny = p.render(64, "", true, None, Coverage::Complete).0;
        assert!(
            tiny.contains("ValueError: invalid input") && tiny.len() <= 64,
            "{tiny}"
        );
    }

    #[test]
    fn focused_final_failure_stays_at_the_end() {
        let mut p = Preview::new(4096);
        p.push(&b"noise\n".repeat(1000), false);
        p.push(b"error: cannot find crate\n", true);
        p.end();
        let (view, _) = p.render(4096, "", true, Some("log"), Coverage::Complete);
        assert!(view.ends_with("error: cannot find crate\n"));
        assert!(!view.contains("noise"));
    }

    #[test]
    fn only_shorten_spilled_successful_stdout_progress() {
        let data = "early diagnostic\r50%\r100%\r\n";
        assert_eq!(progress_tail(data), data);
        for stderr in [false, true] {
            let mut p = Preview::new(4096);
            p.push(&b"checking 50%\r".repeat(500), stderr);
            p.push(b"\x1b[32mchecked 100%\x1b[0m\r", stderr);
            p.push(b"\n", stderr);
            p.end();
            let view = p.render(2048, "", false, Some("log"), Coverage::Complete).0;
            assert!(view.ends_with("checked 100%\r\n"));
            assert_eq!(view.contains("50%"), stderr);
            assert!(
                p.render(2048, "", true, Some("log"), Coverage::Complete)
                    .0
                    .contains("50%")
            );
            assert!(
                p.render(2048, "", false, None, Coverage::Complete)
                    .0
                    .contains("50%")
            );
            assert!(
                p.render(2048, "", false, Some("log"), Coverage::Capped)
                    .0
                    .contains("50%")
            );
        }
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
            p.render(2048, "", false, None, Coverage::Complete)
                .0
                .contains("0%\r50%\r100%")
        );
    }
}
