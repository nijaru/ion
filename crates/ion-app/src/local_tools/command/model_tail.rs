//! Pi-style model output: one bounded tail, not the retained stream records.
use std::collections::VecDeque;

use ion_core::{ToolModelText, ToolOutput};

const MAX_BYTES: usize = 50 * 1024;
const MAX_LINES: usize = 2000;

pub(super) struct Tail {
    bytes: VecDeque<u8>,
    previous: Option<u8>,
    budget: usize,
}

impl Tail {
    pub(super) fn new(text_budget: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            previous: None,
            budget: text_budget,
        }
    }

    pub(super) fn append(&mut self, chunk: &[u8]) {
        let discard = (self.bytes.len() + chunk.len()).saturating_sub(self.budget.min(MAX_BYTES));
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

    pub(super) fn finish(mut self, output: &ToolOutput) -> Option<ToolModelText> {
        let status = command_status(output)?;
        let bytes = self.bytes.make_contiguous();
        // A byte bound can leave continuation bytes of a dropped scalar.
        let text = if self.previous.is_some() {
            let start = bytes.iter().take_while(|&&b| b & 0xc0 == 0x80).count();
            &bytes[start..]
        } else {
            &bytes[..]
        };
        let text = String::from_utf8_lossy(text);
        let combined = render_tail(&text, self.previous, &status, self.budget)?;
        if output.is_error
            && combined.truncated
            && let Some(stderr) = output
                .value
                .get("stderr")
                .and_then(serde_json::Value::as_str)
            && !stderr.trim().is_empty()
            && let Some(stderr) = render_tail(stderr, None, "", (self.budget / 4).min(2048))
            && !combined.text.contains(&stderr.text)
        {
            // Pipe-read order is not write order. A small failure can be read
            // before a backlog on stdout; preserve the separate diagnostic.
            let status = format!(
                "End of stderr (separate stream):\n{}\n\n{status}",
                stderr.text
            );
            if let Some(result) = render_tail(&text, self.previous, &status, self.budget) {
                return Some(result);
            }
        }
        Some(combined)
    }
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
        tail.append(b"discard\n");
        tail.append("line\n".repeat(MAX_LINES - 1).as_bytes());
        tail.append(b"last\n");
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
                tail.append(diagnostic.as_bytes());
            }
            tail.append(flood.as_bytes());
            if !diagnostic_first {
                tail.append(diagnostic.as_bytes());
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
    fn keeps_tail_of_one_long_line_with_valid_utf8_and_escaping() {
        let mut tail = Tail::new(192);
        tail.append("🦀\u{0007}".repeat(200).as_bytes());
        tail.append(b"last");
        let result = tail.finish(&exited(3)).unwrap();
        assert!(result.truncated && result.text.contains("🦀\u{0007}last"));
        assert!(result.text.ends_with("Command exited with code 3"));
        assert!(serde_json::to_vec(&result.text).unwrap().len() <= 192);
    }
}
