mod preview;

use tokio::{fs::File, io::AsyncWriteExt};

use ion_agent::{ToolCapture, ToolError, capture_limit, spawn_blocking};
use tempfile::TempPath;

use preview::{Coverage, Preview};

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
        managed: bool,
    ) -> Result<(String, ToolCapture, bool, String), ToolError> {
        self.file.flush().await?;
        self.preview.end();
        let coverage = if self.seen > self.limit {
            Coverage::Capped
        } else if complete {
            Coverage::Complete
        } else {
            Coverage::Partial
        };
        let complete = coverage == Coverage::Complete;
        let cap = self.preview.budget(self.cap, is_error);
        // Decide the preview size before testing for overflow. Otherwise a
        // successful command just below the capture threshold can cost more
        // context than a much larger one. Only do this with a full log to read.
        let cap = if complete && !is_error {
            cap.min(16 * 1024)
        } else {
            cap
        };
        let room = cap.saturating_sub(label.len());
        let spill = coverage == Coverage::Capped
            || self.seen > room
            || self.preview.truncated(room, is_error);
        let path = self.path.to_string_lossy();
        let (view, kept) = self.preview.render(
            cap,
            label,
            is_error,
            spill.then_some(path.as_ref()),
            coverage,
        );
        let file = self.file.into_std().await;
        let mut capture = ToolCapture::new(file, self.seen.min(self.limit), complete);
        if kept {
            // On Unix keep just disarms TempPath's unlink-on-drop guard.
            let retain = move || {
                self.path.keep().map_err(|err| err.error)?;
                Ok(())
            };
            if managed {
                capture.on_collect(retain);
            } else {
                retain()?;
            }
        }
        Ok((
            view,
            capture,
            spill || !complete,
            if is_error {
                self.preview.diagnostic()
            } else {
                String::new()
            },
        ))
    }
}

#[tokio::test]
async fn read_hint_requires_text_across_the_whole_spill() -> Result<(), ToolError> {
    for (suffix, readable) in [
        (&b"\0after"[..], false),
        (&b"\xffafter"[..], false),
        (&b"\xe7"[..], false),
        ("界".as_bytes(), true),
    ] {
        let mut capture = Capture::new(4096).await?;
        capture.push(b"error[E0308]: mismatch\n", true).await?;
        capture.push(&b"cleanup\n".repeat(100), false).await?;
        for byte in suffix.chunks(1) {
            capture.push(byte, false).await?;
        }
        let (view, log, ..) = capture.finish(true, true, "", true).await?;
        assert!(log.complete && view.contains("Full output:") && view.contains("mismatch"));
        assert_eq!(
            view.contains("[Log lines: offset=1 limit=12]"),
            readable,
            "{view}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn storage_cut_before_diagnostic_never_offers_a_read_offset() -> Result<(), ToolError> {
    for drained in [false, true] {
        let mut capture = Capture::new(4096).await?;
        capture.limit = b"building\n".len();
        capture
            .push(b"building\nerror[E0308]: mismatch\n", true)
            .await?;
        let (view, log, ..) = capture.finish(drained, true, "", true).await?;
        assert!(!log.complete && log.bytes == b"building\n".len());
        assert!(view.contains("Partial output:") && view.contains("mismatch"));
        assert!(!view.contains("offset="), "{view}");
    }
    Ok(())
}

#[tokio::test]
async fn uncollected_spill_is_unlinked() -> Result<(), ToolError> {
    let mut capture = Capture::new(4096).await?;
    let path = capture.path.to_path_buf();
    capture.push(&b"line\n".repeat(2000), false).await?;
    let (view, capture, ..) = capture.finish(true, false, "", true).await?;
    assert!(view.contains(&*path.to_string_lossy()) && path.exists());
    drop(capture);
    assert!(!path.exists());
    Ok(())
}
