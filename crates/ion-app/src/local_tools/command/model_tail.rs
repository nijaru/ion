//! Pi-style model output: one bounded tail, not the retained stream records.
use std::{borrow::Cow, collections::VecDeque};

use ion_core::{OutputStream, ToolModelText, ToolOutput};

use super::plain_shell_text::PlainShellText;

const MAX_BYTES: usize = 50 * 1024;
const MAX_LINES: usize = 2000;

#[derive(Default)]
struct TailBytes {
    bytes: VecDeque<u8>,
    previous: Option<u8>,
}

impl TailBytes {
    fn append(&mut self, chunk: &[u8], budget: usize) {
        let discard = (self.bytes.len() + chunk.len()).saturating_sub(budget.min(MAX_BYTES));
        let old = discard.min(self.bytes.len());
        let new = discard - old;
        if new > 0 {
            self.previous = Some(chunk[new - 1]);
        } else if old > 0 {
            self.previous = Some(self.bytes[old - 1]);
        }
        self.bytes.drain(..old);
        self.bytes.extend(&chunk[new..]);
    }

    fn text(&mut self) -> Cow<'_, str> {
        let bytes = self.bytes.make_contiguous();
        // A byte bound can leave continuation bytes of a dropped scalar.
        let text = if self.previous.is_some() {
            let start = bytes.iter().take_while(|&&b| b & 0xc0 == 0x80).count();
            &bytes[start..]
        } else {
            &bytes[..]
        };
        String::from_utf8_lossy(text)
    }
}

#[derive(Default)]
struct PlainStreams {
    stdout: PlainShellText,
    stderr: PlainShellText,
    stderr_tail: TailBytes,
    scratch: String,
}

pub(super) struct Tail {
    combined: TailBytes,
    plain: Option<PlainStreams>,
    budget: usize,
}

impl Tail {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            combined: TailBytes::default(),
            plain: None,
            budget,
        }
    }

    pub(super) fn manual(budget: usize) -> Self {
        Self {
            plain: Some(PlainStreams::default()),
            ..Self::new(budget)
        }
    }

    pub(super) fn append(&mut self, stream: OutputStream, chunk: &[u8]) {
        if self.plain.is_some() {
            self.append_plain(stream, |decoder, text| decoder.append(chunk, text));
        } else {
            self.combined.append(chunk, self.budget);
        }
    }

    fn append_plain(
        &mut self,
        stream: OutputStream,
        decode: impl FnOnce(&mut PlainShellText, &mut String),
    ) {
        if let Some(plain) = &mut self.plain {
            plain.scratch.clear();
            match stream {
                OutputStream::Stdout => decode(&mut plain.stdout, &mut plain.scratch),
                OutputStream::Stderr => {
                    decode(&mut plain.stderr, &mut plain.scratch);
                    plain
                        .stderr_tail
                        .append(plain.scratch.as_bytes(), stderr_budget(self.budget));
                }
            }
            self.combined.append(plain.scratch.as_bytes(), self.budget);
        }
    }

    pub(super) fn finish(mut self, output: &ToolOutput) -> Option<ToolModelText> {
        let status = command_status(output)?;
        self.append_plain(OutputStream::Stdout, PlainShellText::finish);
        self.append_plain(OutputStream::Stderr, PlainShellText::finish);
        let previous = self.combined.previous;
        let text = self.combined.text();
        let combined = render_tail(&text, previous, &status, self.budget)?;
        if !output.is_error || !combined.truncated {
            return Some(combined);
        }
        let (stderr, stderr_previous) = match &mut self.plain {
            Some(plain) => {
                let previous = plain.stderr_tail.previous;
                (plain.stderr_tail.text(), previous)
            }
            None => (
                Cow::Borrowed(
                    output
                        .value
                        .get("stderr")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default(),
                ),
                None,
            ),
        };
        if !stderr.trim().is_empty()
            && let Some(stderr) =
                render_tail(&stderr, stderr_previous, "", stderr_budget(self.budget))
            && !combined.text.contains(&stderr.text)
        {
            // Pipe-read order is not write order. A small failure can be read
            // before a backlog on stdout; preserve the separate diagnostic.
            let status = format!(
                "End of stderr (separate stream):\n{}\n\n{status}",
                stderr.text
            );
            if let Some(result) = render_tail(&text, previous, &status, self.budget) {
                return Some(result);
            }
        }
        Some(combined)
    }
}

fn stderr_budget(budget: usize) -> usize {
    (budget / 4).min(2048)
}

fn render_tail(
    text: &str,
    previous: Option<u8>,
    status: &str,
    budget: usize,
) -> Option<ToolModelText> {
    let line_start = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .rmatch_indices('\n')
        .nth(MAX_LINES - 1)
        .map_or(0, |(i, _)| i + 1);
    let mut tail_bytes = (text.len() - line_start).min(MAX_BYTES);
    loop {
        let mut start = text.ceil_char_boundary(text.len() - tail_bytes);
        let truncated = previous.is_some() || start > 0;
        // Prefer whole lines. Keep a partial last line when that line
        // itself exceeds the byte limit (including single-line output).
        let previous = start
            .checked_sub(1)
            .map(|i| text.as_bytes()[i])
            .or(previous);
        if truncated
            && previous != Some(b'\n')
            && let Some(end) = text[start..].find('\n')
            && start + end + 1 < text.len()
        {
            start += end + 1;
        }
        let tail = &text[start..];
        let rendered = match (tail.is_empty(), status.is_empty()) {
            (false, false) => format!("{tail}\n\n{status}"),
            (false, true) => tail.to_owned(),
            (true, false) => status.to_owned(),
            (true, true) => "(no output)".into(),
        };
        let encoded = serde_json::to_vec(&rendered).ok()?.len();
        if encoded <= budget {
            return Some(ToolModelText {
                text: rendered,
                truncated,
            });
        }
        if tail.is_empty() {
            return None;
        }
        // Leave room for escaped text and the exit status under the same
        // encoded ceiling. Each iteration removes at least one byte.
        tail_bytes = (tail.len() / 2).min(tail_bytes.saturating_sub(1));
    }
}

fn command_status(output: &ToolOutput) -> Option<String> {
    // Only this executor's observed shell shape ever comes through here.
    let value = output.value.as_object()?;
    let mut facts = Vec::new();
    if value.get("cancelled")?.as_bool()? {
        facts.push("Command aborted".into());
    }
    if value.get("timed_out")?.as_bool()? {
        facts.push("Command timed out".into());
    }
    if let Some(error) = value.get("wait_error")?.as_str() {
        facts.push(error.to_owned());
    } else if let Some(code) = value.get("exit_code")?.as_i64() {
        if code != 0 {
            facts.push(format!("Command exited with code {code}"));
        }
    } else if let Some(signal) = value.get("signal")?.as_i64() {
        facts.push(format!("Command terminated by signal {signal}"));
    } else {
        facts.push("Command terminated without an exit code".into());
    }
    if !value.get("stdout_complete")?.as_bool()? || !value.get("stderr_complete")?.as_bool()? {
        facts.push("Output capture was incomplete".into());
    }
    Some(facts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exited(code: i32) -> ToolOutput {
        ToolOutput::success(json!({
            "exit_code":code,"signal":null,"wait_error":null,"timed_out":false,
            "cancelled":false,"stdout_complete":true,"stderr_complete":true
        }))
    }

    #[test]
    fn keeps_last_two_thousand_lines_and_exit_status() {
        let mut tail = Tail::new(usize::MAX);
        tail.append(OutputStream::Stdout, b"discard\n");
        tail.append(
            OutputStream::Stdout,
            "line\n".repeat(MAX_LINES - 1).as_bytes(),
        );
        tail.append(OutputStream::Stdout, b"last\n");
        let result = tail.finish(&exited(7)).unwrap();
        assert!(result.truncated && !result.text.contains("discard"));
        let (output, status) = result.text.split_once("\n\n\n").unwrap();
        assert_eq!(output.lines().count(), MAX_LINES);
        assert_eq!(status, "Command exited with code 7");
    }

    #[test]
    fn failed_combined_excerpt_includes_stderr_even_when_read_early() {
        let diagnostic = "expected 5 bundles, observed 4 🦀\n";
        let flood = "successful test setup\n".repeat(200);
        let mut output = exited(7);
        output.is_error = true;
        output.value["stderr"] = json!(diagnostic);
        for diagnostic_first in [true, false] {
            let mut tail = Tail::new(1024);
            if diagnostic_first {
                tail.append(OutputStream::Stderr, diagnostic.as_bytes());
            }
            tail.append(OutputStream::Stdout, flood.as_bytes());
            if !diagnostic_first {
                tail.append(OutputStream::Stderr, diagnostic.as_bytes());
            }
            let result = tail.finish(&output).unwrap();
            assert!(result.truncated && result.text.contains("successful test setup"));
            assert_eq!(result.text.matches(diagnostic).count(), 1);
            assert_eq!(result.text.contains("End of stderr"), diagnostic_first);
            assert!(result.text.ends_with("Command exited with code 7"));
            assert!(serde_json::to_vec(&result.text).unwrap().len() <= 1024);
        }
    }

    #[test]
    fn manual_shell_drops_controls_before_bounding_the_independent_streams() {
        let mut output = exited(7);
        output.is_error = true;
        output.value["stderr"] = json!("\x1b[31mfailed 🦀\x1b[0m\r\n");
        let mut tail = Tail::manual(512);
        tail.append(OutputStream::Stdout, b"start\r\n\x1b]8;;");
        tail.append(
            OutputStream::Stderr,
            output.value["stderr"].as_str().unwrap().as_bytes(),
        );
        tail.append(OutputStream::Stdout, "x".repeat(800).as_bytes());
        tail.append(OutputStream::Stdout, b"\x1b\\end\r\n");
        let result = tail.finish(&output).unwrap();
        assert!(!result.truncated);
        assert_eq!(
            result.text,
            "start\nfailed 🦀\nend\n\n\nCommand exited with code 7"
        );

        let mut tail = Tail::manual(512);
        tail.append(
            OutputStream::Stderr,
            output.value["stderr"].as_str().unwrap().as_bytes(),
        );
        tail.append(
            OutputStream::Stdout,
            "check passed\r\n".repeat(200).as_bytes(),
        );
        let result = tail.finish(&output).unwrap();
        assert!(result.truncated);
        assert!(
            result
                .text
                .contains("End of stderr (separate stream):\nfailed 🦀\n")
        );
        assert!(result.text.ends_with("Command exited with code 7"));
        assert!(!result.text.contains(['\r', '\x1b']));
    }

    #[test]
    fn keeps_tail_of_one_long_line_with_valid_utf8_and_escaping() {
        let mut tail = Tail::new(192);
        tail.append(OutputStream::Stdout, "🦀\u{0007}".repeat(200).as_bytes());
        tail.append(OutputStream::Stdout, b"last");
        let result = tail.finish(&exited(3)).unwrap();
        assert!(result.truncated && result.text.contains("🦀\u{0007}last"));
        assert!(result.text.ends_with("Command exited with code 3"));
        assert!(serde_json::to_vec(&result.text).unwrap().len() <= 192);
    }
}
