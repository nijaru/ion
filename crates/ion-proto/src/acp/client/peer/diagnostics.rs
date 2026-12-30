use std::{collections::VecDeque, io, process::ExitStatus, sync::Arc};

use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::ProtoError;

const STDERR_LIMIT: usize = 16 * 1024;

pub(in crate::acp::client) struct Report {
    pub(super) status: Option<ExitStatus>,
    pub(super) err: Option<io::Error>,
    pub(super) stderr: Tail,
}

impl Report {
    pub(in crate::acp::client) fn describe(&self, reason: &str, secrets: &Secrets) -> String {
        let mut msg = if let Some(status) = self.status {
            format!("{reason} ({status})")
        } else {
            format!("{reason} (exit status unavailable)")
        };
        if let Some(err) = &self.err {
            msg.push_str(&format!("; cleanup: {err}"));
        }
        let bytes: Vec<_> = self.stderr.bytes.iter().copied().collect();
        let mut bytes = bytes.as_slice();
        if bytes.len() > STDERR_LIMIT {
            // Drop any partial UTF-8 sequence or line fragment after ring eviction.
            bytes = bytes
                .iter()
                .position(|b| *b == b'\n')
                .map_or(&[], |i| &bytes[i + 1..]);
        }
        let stderr = secrets.diagnostic(&String::from_utf8_lossy(bytes), STDERR_LIMIT);
        let stderr = stderr.trim();
        if !stderr.is_empty() {
            msg.push_str("; stderr: ");
            msg.push_str(stderr);
        }
        msg
    }

    pub(in crate::acp::client) fn cleanup_result(self) -> Result<(), ProtoError> {
        self.err.map_or(Ok(()), |err| Err(err.into()))
    }
}

#[derive(Default)]
pub(super) struct Tail {
    bytes: VecDeque<u8>,
}

impl Tail {
    fn push(&mut self, data: &[u8]) {
        // Keep the byte preceding the window. A newline there means the
        // first retained line is complete and must not be discarded.
        const WINDOW: usize = STDERR_LIMIT + 1;
        let data = &data[data.len().saturating_sub(WINDOW)..];
        let discard = (self.bytes.len() + data.len()).saturating_sub(WINDOW);
        self.bytes.drain(..discard);
        self.bytes.extend(data);
    }
}

#[test]
fn stderr_tail_preserves_a_complete_line_exactly_at_the_limit() {
    for prefix in [b"".as_slice(), b"discarded\n", b"fragment"] {
        let mut stderr = Tail::default();
        stderr.push(prefix);
        stderr.push(b"diagnostic: ");
        stderr.push(&vec![b'x'; STDERR_LIMIT - b"diagnostic: ".len()]);
        let report = Report {
            status: None,
            err: None,
            stderr,
        };
        let msg = report.describe("failed", &Secrets::default());
        assert_eq!(msg.contains("diagnostic:"), prefix != b"fragment");
    }
}

#[test]
fn interrupted_drain_keeps_safe_text_but_withholds_an_ambiguous_suffix() {
    let secrets = Secrets::with_servers(vec!["fixture".into(), "fixture-value".into()], &[]);
    let mut tail = Tail::default();
    let mut pending = b"failed: fixture".to_vec();
    redact_into(&mut pending, &secrets, false, &mut tail);
    assert_eq!(tail.bytes, b"failed: ".as_slice());
    assert_eq!(pending, b"fixture");

    pending.extend_from_slice(b"-value; done\nfi");
    redact_into(&mut pending, &secrets, false, &mut tail);
    assert_eq!(tail.bytes, b"failed: [redacted]; done\n".as_slice());
    assert_eq!(pending, b"fi");
    // With actual EOF the suffix is known not to be part of a longer value.
    redact_into(&mut pending, &secrets, true, &mut tail);
    assert_eq!(tail.bytes, b"failed: [redacted]; done\nfi".as_slice());
}

pub(super) async fn drain(
    mut stderr: tokio::process::ChildStderr,
    secrets: Secrets,
    stop: CancellationToken,
) -> Tail {
    let mut tail = Tail::default();
    let mut pending = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            result = stderr.read(&mut buf) => match result {
                Ok(n) => n,
                Err(_) => break,
            },
        };
        pending.extend_from_slice(&buf[..n]);
        redact_into(&mut pending, &secrets, n == 0, &mut tail);
        if n == 0 {
            break;
        }
    }
    // A timeout or read error is not EOF. Discard only the unresolved prefix
    // of a possible redaction, not diagnostics already safe to report.
    tail
}

fn redact_into(pending: &mut Vec<u8>, secrets: &Secrets, eof: bool, tail: &mut Tail) {
    let max_len = secrets.max_len();
    if max_len == 0 {
        tail.push(pending);
        pending.clear();
        return;
    }
    let mut pos = 0;
    while pos < pending.len() {
        let rest = &pending[pos..];
        // Wait for the longest match when one value prefixes another.
        if !eof
            && rest.len() < max_len
            && secrets.starts_byte(rest[0])
            && secrets
                .values
                .iter()
                .any(|s| s.len() > rest.len() && s.as_bytes().starts_with(rest))
        {
            break;
        }
        if let Some(secret) = secrets.match_bytes(rest) {
            tail.push(b"[redacted]");
            pos += secret;
            continue;
        }
        let next = rest[1..]
            .iter()
            .position(|&b| secrets.starts_byte(b))
            .map_or(pending.len(), |off| pos + 1 + off);
        tail.push(&pending[pos..next]);
        pos = next;
    }
    pending.drain(..pos);
}

#[derive(Clone)]
pub(in crate::acp::client) struct Secrets {
    values: Arc<Vec<String>>,
    first: Arc<[bool; 256]>,
}

impl Default for Secrets {
    fn default() -> Self {
        Self {
            values: Arc::new(Vec::new()),
            first: Arc::new([false; 256]),
        }
    }
}

impl Secrets {
    pub(super) fn new(env: &[(String, String)], servers: &[serde_json::Value]) -> Self {
        let mut values: Vec<String> = env.iter().map(|(_, val)| val.clone()).collect();
        values.extend(std::env::vars_os().filter_map(|(key, val)| {
            let key = key.to_str()?.to_ascii_uppercase();
            [
                "TOKEN",
                "SECRET",
                "PASSWORD",
                "PASSWD",
                "API_KEY",
                "CREDENTIAL",
            ]
            .iter()
            .any(|s| key.contains(s))
            .then(|| val.into_string().ok())
            .flatten()
        }));
        Self::with_servers(values, servers)
    }

    pub(in crate::acp::client) fn with_servers(
        mut values: Vec<String>,
        servers: &[serde_json::Value],
    ) -> Self {
        // ACP stdio env and HTTP/SSE headers are both arrays of {name, value}.
        for server in servers {
            for field in ["env", "headers"] {
                if let Some(entries) = server[field].as_array() {
                    for value in entries.iter().filter_map(|e| e["value"].as_str()) {
                        values.push(value.to_owned());
                        // Some peers log the credential without its auth scheme.
                        if let Some(token) = value.strip_prefix("Bearer ") {
                            values.push(token.to_owned());
                        }
                    }
                }
            }
        }
        values.retain(|v| !v.is_empty());
        values.sort_unstable_by_key(|v| std::cmp::Reverse(v.len()));
        values.dedup();
        let mut first = [false; 256];
        for v in &values {
            first[v.as_bytes()[0] as usize] = true;
        }
        Self {
            values: Arc::new(values),
            first: Arc::new(first),
        }
    }

    fn max_len(&self) -> usize {
        self.values.first().map_or(0, String::len)
    }

    fn starts_byte(&self, b: u8) -> bool {
        self.first[b as usize]
    }

    fn match_bytes(&self, bytes: &[u8]) -> Option<usize> {
        if !self.first[*bytes.first()? as usize] {
            return None;
        }
        self.values
            .iter()
            .find(|s| bytes.starts_with(s.as_bytes()))
            .map(String::len)
    }

    pub(in crate::acp::client) fn diagnostic(&self, mut text: &str, cap: usize) -> String {
        let mut out = String::new();
        while let Some(ch) = text.chars().next() {
            if let Some(len) = self.match_bytes(text.as_bytes()) {
                const MARK: &str = "[redacted]";
                if out.len() + MARK.len() > cap {
                    break;
                }
                out.push_str(MARK);
                text = &text[len..];
                continue;
            }
            if out.len() + ch.len_utf8() > cap {
                break;
            }
            text = &text[ch.len_utf8()..];
            if !ch.is_control() || matches!(ch, '\n' | '\t') {
                out.push(ch);
            }
        }
        out
    }
}
