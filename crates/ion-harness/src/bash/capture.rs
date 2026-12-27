mod preview;

use tokio::{fs::File, io::AsyncWriteExt};

use ion_agent::{ToolCapture, ToolError, capture_limit, spawn_blocking};
use tempfile::TempPath;

use preview::Preview;

pub(super) struct Capture {
    file: File,
    path: TempPath,
    limit: usize,
    seen: usize,
    cap: usize,
    preview: Preview,
}

impl Capture {
    pub(super) async fn new(cap: usize) -> Result<Self, ToolError> {
        let (file, path) = spawn_blocking(|| {
            Ok(tempfile::Builder::new()
                .prefix("ion-bash-")
                .suffix(".log")
                .tempfile()?
                .into_parts())
        })
        .await?;
        Ok(Self {
            file: File::from_std(file),
            path,
            limit: capture_limit(),
            seen: 0,
            cap,
            preview: Preview::new(cap.max(2048)),
        })
    }

    pub(super) async fn push(&mut self, buf: &[u8], stderr: bool) -> Result<(), ToolError> {
        let n = buf.len().min(self.limit.saturating_sub(self.seen));
        self.seen = self.seen.saturating_add(buf.len());
        self.preview.push(buf, stderr);
        if n != 0 {
            self.file.write_all(&buf[..n]).await?;
        }
        Ok(())
    }

    pub(super) fn live(&self) -> String {
        self.preview.tail()
    }

    pub(super) async fn finish(
        mut self,
        complete: bool,
        is_error: bool,
        label: &str,
        allow_spill: bool,
    ) -> Result<(String, ToolCapture, bool, String), ToolError> {
        self.file.flush().await?;
        self.preview.end();
        let complete = complete && self.seen <= self.limit;
        let cap = self.preview.budget(self.cap, is_error);
        // Decide the preview size before testing for overflow. Otherwise a
        // successful command just below the capture threshold can cost more
        // context than a much larger one. Only do this with a full log to read.
        let cap = if allow_spill && complete && !is_error {
            cap.min(16 * 1024)
        } else {
            cap
        };
        let room = cap.saturating_sub(label.len());
        let spill =
            self.seen > self.limit || self.seen > room || self.preview.truncated(room, is_error);
        let path = self.path.to_string_lossy();
        let (view, kept) = self.preview.render(
            cap,
            label,
            is_error,
            (spill && allow_spill).then_some(path.as_ref()),
            complete,
        );
        if kept {
            self.path.keep().map_err(|err| err.error)?;
        }
        Ok((
            view,
            ToolCapture {
                file: self.file.into_std().await,
                bytes: self.seen.min(self.limit),
                complete,
            },
            spill || !complete,
            if is_error {
                self.preview.diagnostic()
            } else {
                String::new()
            },
        ))
    }
}
