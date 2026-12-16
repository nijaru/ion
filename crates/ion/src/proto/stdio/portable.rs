use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    runtime::{Builder, Handle, Runtime},
};

pub fn stdin() -> io::Result<impl AsyncRead + Unpin> {
    Detached::new(tokio::io::stdin())
}

pub fn stdout() -> io::Result<impl AsyncWrite + Unpin> {
    Detached::new(tokio::io::stdout())
}

struct Detached<T> {
    io: T,
    handle: Handle,
    rt: Option<Runtime>,
}

impl<T: Unpin> Detached<T> {
    fn new(io: T) -> io::Result<Self> {
        let rt = Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()?;
        Ok(Self {
            io,
            handle: rt.handle().clone(),
            rt: Some(rt),
        })
    }

    fn poll<R>(&mut self, f: impl FnOnce(Pin<&mut T>) -> R) -> R {
        // Tokio stdio starts blocking work on the runtime entered when it is polled.
        let _entered = self.handle.enter();
        f(Pin::new(&mut self.io))
    }
}

impl<T> Drop for Detached<T> {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Detached<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll(|io| io.poll_read(cx, buf))
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Detached<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll(|io| io.poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(|io| io.poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(|io| io.poll_shutdown(cx))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn open_input_does_not_hold_runtime_shutdown() {
        const CHILD: &str = "ION_STDIO_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(async {
                    let mut input = stdin().unwrap();
                    let mut out = stdout().unwrap();
                    assert!(
                        tokio::time::timeout(Duration::from_millis(50), input.read_u8())
                            .await
                            .is_err()
                    );
                    out.write_all(b"ok\n").await.unwrap();
                    out.flush().await.unwrap();
                });
            return;
        }

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stdio::portable::tests::open_input_does_not_hold_runtime_shutdown",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if Instant::now() >= end {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("child did not exit with stdin open");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(input);
    }
}
