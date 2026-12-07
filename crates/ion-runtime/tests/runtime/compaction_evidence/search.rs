use ion_runtime::{ContentPart, Message, Role};

const MESSAGES: usize = 32;
const BYTES: usize = 1024;
const PREFIX: usize = 512;
const QUOTE: usize = 128;

#[derive(Debug, PartialEq)]
pub(super) enum Outcome<'a> {
    Hit {
        message: usize,
        quote: &'a str,
        fragment: bool,
        newer_incomplete: bool,
        is_error: bool,
    },
    Absent,
    Incomplete,
}

pub(super) struct Scan<'a> {
    pub outcome: Outcome<'a>,
    pub bytes: usize,
}

// This probe starts *after* projection. Its budget covers inspected tool text,
// not the cost of reconstructing a historical projection from SQLite.
pub(super) fn find<'a>(messages: &'a [Message], query: &str) -> Scan<'a> {
    assert!(!query.is_empty() && query.len() <= QUOTE && !query.contains('\n'));
    let mut bytes = 0;
    let mut partial = false;
    for (i, msg) in messages.iter().enumerate().rev().take(MESSAGES) {
        let [ContentPart::ToolResult { text, is_error, .. }] = &msg.parts[..] else {
            continue;
        };
        if msg.role != Role::Tool {
            continue;
        }
        let n = text.len().min(PREFIX).min(BYTES - bytes);
        bytes += n;
        // A byte cap can split the last scalar. Never decode by looking past it.
        let prefix = &text.as_bytes()[..n];
        let prefix = std::str::from_utf8(prefix).unwrap_or_else(|e| &text[..e.valid_up_to()]);
        if let Some(at) = prefix.find(query) {
            // An error bit alone cannot distinguish a failed effect from an
            // uncertain one. Don't quote away the original outcome notice.
            if *is_error {
                let outcome = if prefix.len() == text.len() && text.len() <= QUOTE {
                    Outcome::Hit {
                        message: i,
                        quote: text,
                        fragment: false,
                        newer_incomplete: partial,
                        is_error: true,
                    }
                } else {
                    Outcome::Incomplete
                };
                return Scan { bytes, outcome };
            }
            // Keep qualifiers before the match. Mark a partial line rather than
            // presenting the excerpt as a complete diagnostic.
            let start = prefix[..at].rfind('\n').map_or(0, |i| i + 1);
            let end = prefix[at..].find('\n').map_or(prefix.len(), |i| at + i);
            let lo = if end - start > QUOTE {
                prefix
                    .ceil_char_boundary(start.max(at.saturating_sub((QUOTE - query.len()).min(32))))
            } else {
                start
            };
            let hi = prefix.floor_char_boundary(end.min(lo + QUOTE));
            return Scan {
                bytes,
                outcome: Outcome::Hit {
                    message: i,
                    quote: &prefix[lo..hi],
                    fragment: lo != start || hi != end || end == prefix.len() && end < text.len(),
                    newer_incomplete: partial,
                    is_error: false,
                },
            };
        }
        partial |= n < text.len();
    }
    Scan {
        bytes,
        outcome: if partial || messages.len() > MESSAGES {
            Outcome::Incomplete
        } else {
            Outcome::Absent
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(text: String) -> Message {
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: "check".into(),
                name: "check".into(),
                text,
                images: vec![],
                is_error: false,
            }],
        }
    }

    #[test]
    fn skipped_newer_evidence_does_not_turn_an_old_match_into_the_latest_finding() {
        let old = output("diagnostic: missing delimiter".into());
        let noise = output(format!(
            "{}\ndiagnostic: delimiter fixed",
            ".".repeat(PREFIX)
        ));
        let one = [old.clone(), noise.clone()];
        let found = find(&one, "diagnostic");
        assert_eq!(
            found.outcome,
            Outcome::Hit {
                message: 0,
                quote: "diagnostic: missing delimiter",
                fragment: false,
                newer_incomplete: true,
                is_error: false
            }
        );
        assert_eq!(found.bytes, PREFIX + "diagnostic: missing delimiter".len());
        let crowded = [old, noise.clone(), noise];
        let miss = find(&crowded, "diagnostic");
        assert_eq!((miss.bytes, miss.outcome), (BYTES, Outcome::Incomplete));
    }

    #[test]
    fn quote_preserves_qualifiers_and_marks_a_partial_line() {
        let msg = output("ignored\ntest did not pass\nnext check".into());
        assert_eq!(
            find(&[msg], "pass").outcome,
            Outcome::Hit {
                message: 0,
                quote: "test did not pass",
                fragment: false,
                newer_incomplete: false,
                is_error: false
            }
        );
        let mut msg = output(format!(
            "{}not verified{}",
            "ö".repeat(240),
            "🦀".repeat(30)
        ));
        assert!(
            matches!(find(std::slice::from_ref(&msg), "verified").outcome, Outcome::Hit {quote, fragment:true, ..} if quote.contains("not verified") && quote.len() <= QUOTE)
        );
        if let ContentPart::ToolResult { is_error, .. } = &mut msg.parts[0] {
            *is_error = true;
        }
        assert_eq!(find(&[msg], "verified").outcome, Outcome::Incomplete);
    }

    #[test]
    fn partial_prefix_or_message_limit_is_not_an_exhaustive_miss() {
        let split = output(format!("{}🦀diagnostic", ".".repeat(PREFIX - 1)));
        assert_eq!(find(&[split], "🦀").outcome, Outcome::Incomplete);
        let tiny = output("ok".into());
        assert_eq!(
            find(&vec![tiny.clone(); MESSAGES], "missing").outcome,
            Outcome::Absent
        );
        assert_eq!(
            find(&vec![tiny; MESSAGES + 1], "missing").outcome,
            Outcome::Incomplete
        );
    }
}
