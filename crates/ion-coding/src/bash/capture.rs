use std::collections::VecDeque;

use tokio::{fs::File, io::AsyncWriteExt};

use ion_runtime::{ToolCapture, ToolError, capture_limit, spawn_blocking};

pub(super) struct Capture {
    file: File,
    limit: usize,
    kept: usize,
    seen: usize,
    cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    stderr: VecDeque<u8>,
}

impl Capture {
    pub(super) async fn new(cap: usize) -> Result<Self, ToolError> {
        let file = spawn_blocking(|| Ok(tempfile::tempfile()?)).await?;
        Ok(Self {
            file: File::from_std(file),
            limit: capture_limit(),
            kept: 0,
            seen: 0,
            cap,
            head: Vec::with_capacity(cap),
            tail: VecDeque::with_capacity(cap),
            stderr: VecDeque::with_capacity(cap),
        })
    }

    pub(super) async fn push(&mut self, buf: &[u8], stderr: bool) -> Result<(), ToolError> {
        self.seen = self.seen.saturating_add(buf.len());
        self.head
            .extend_from_slice(&buf[..buf.len().min(self.cap - self.head.len())]);
        append_tail(&mut self.tail, buf, self.cap);
        if stderr {
            append_tail(&mut self.stderr, buf, self.cap);
        }
        let n = buf.len().min(self.limit - self.kept);
        if n != 0 {
            self.file.write_all(&buf[..n]).await?;
            self.kept += n;
        }
        Ok(())
    }

    pub(super) fn preview(&mut self, is_error: bool, label: &str) -> String {
        const OMITTED: &str = "\n[output omitted]\n";
        let mut out = String::new();
        let label = &label[..label.floor_char_boundary(self.cap)];
        out.push_str(label);
        let n = self.cap - label.len();
        if self.seen <= n || n <= OMITTED.len() {
            append(&mut out, &self.head, n);
        } else {
            let n = n - OMITTED.len();
            let head = n / 2;
            let tail = n - head;
            let err: &[u8] = if is_error {
                self.stderr.make_contiguous()
            } else {
                &[]
            };
            let err = &err[err.len().saturating_sub(tail)..];
            let buf = self.tail.make_contiguous();
            let remaining = tail - err.len();
            append(&mut out, &self.head[..head], head);
            out.push_str(OMITTED);
            append(&mut out, &buf[buf.len() - remaining..], remaining);
            append(&mut out, err, err.len());
        }
        out
    }

    pub(super) async fn finish(mut self, complete: bool) -> Result<ToolCapture, ToolError> {
        self.file.flush().await?;
        Ok(ToolCapture {
            file: self.file.into_std().await,
            bytes: self.kept,
            complete: complete && self.seen == self.kept,
        })
    }
}

fn append_tail(out: &mut VecDeque<u8>, buf: &[u8], cap: usize) {
    let buf = &buf[buf.len().saturating_sub(cap)..];
    out.drain(..(out.len() + buf.len()).saturating_sub(cap));
    out.extend(buf);
}

fn append(out: &mut String, buf: &[u8], cap: usize) {
    let s = String::from_utf8_lossy(buf);
    out.push_str(&s[..s.floor_char_boundary(cap.min(s.len()))]);
}
