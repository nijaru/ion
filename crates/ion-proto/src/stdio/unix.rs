use std::{
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsFd, unix::fs::FileTypeExt},
    pin::Pin,
    task::{Context, Poll, ready},
};

use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    unistd::isatty,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf, unix::AsyncFd},
    task::coop::poll_proceed,
};

pub fn stdin() -> io::Result<impl AsyncRead + Unpin> {
    let file = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    Stdio::new(file, Interest::READABLE)
}

pub fn stdout() -> io::Result<impl AsyncWrite + Unpin> {
    let file = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    Stdio::new(file, Interest::WRITABLE)
}

enum Stdio {
    Pollable(AsyncFd<Nonblock>),
    File(tokio::fs::File),
}

struct Nonblock {
    file: File,
    restore_blocking: bool,
}

impl Stdio {
    fn new(file: File, interest: Interest) -> io::Result<Self> {
        let ty = file.metadata()?.file_type();
        let tty = isatty(&file).unwrap_or(false);
        if !ty.is_fifo() && !ty.is_socket() && !tty {
            return Ok(Self::File(tokio::fs::File::from_std(file)));
        }
        let flags = OFlag::from_bits_retain(fcntl(&file, FcntlArg::F_GETFL)?);
        let restore_blocking = !flags.contains(OFlag::O_NONBLOCK);
        if restore_blocking {
            fcntl(&file, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        }
        let fd = Nonblock {
            file,
            restore_blocking,
        };
        Ok(Self::Pollable(register(fd, interest)?))
    }
}

#[expect(unsafe_code, reason = "AsyncFd requires a stable descriptor")]
fn register(fd: Nonblock, interest: Interest) -> io::Result<AsyncFd<Nonblock>> {
    // SAFETY: Nonblock owns the File and never replaces its descriptor.
    unsafe { AsyncFd::register_with_interest(fd, interest) }.map_err(Into::into)
}

impl std::os::fd::AsRawFd for Nonblock {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }
}

impl Drop for Nonblock {
    fn drop(&mut self) {
        // Duplicated descriptors share the nonblocking flag with the original stdio handle.
        if self.restore_blocking
            && let Ok(bits) = fcntl(&self.file, FcntlArg::F_GETFL)
        {
            let flags = OFlag::from_bits_retain(bits) - OFlag::O_NONBLOCK;
            let _ = fcntl(&self.file, FcntlArg::F_SETFL(flags));
        }
    }
}

impl AsyncRead for Stdio {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if dst.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let fd = match self.get_mut() {
            Self::File(file) => return Pin::new(file).poll_read(cx, dst),
            Self::Pollable(fd) => fd,
        };
        let coop = ready!(poll_proceed(cx));
        let buf = dst.initialize_unfilled();
        let n = loop {
            let mut ready = ready!(fd.poll_read_ready(cx))?;
            if let Ok(out) = ready.try_io(|fd| (&fd.get_ref().file).read(buf)) {
                break out?;
            }
        };
        dst.advance(n);
        coop.made_progress();
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stdio {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let fd = match self.get_mut() {
            Self::File(file) => return Pin::new(file).poll_write(cx, buf),
            Self::Pollable(fd) => fd,
        };
        let coop = ready!(poll_proceed(cx));
        let n = loop {
            let mut ready = ready!(fd.poll_write_ready(cx))?;
            if let Ok(out) = ready.try_io(|fd| (&fd.get_ref().file).write(buf)) {
                break out?;
            }
        };
        coop.made_progress();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::File(file) => Pin::new(file).poll_flush(cx),
            Self::Pollable(_) => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, sync::mpsc};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn regular_file_stdio_uses_the_blocking_pool_and_flushes() {
        let path = std::env::temp_dir().join(format!("ion-stdio-test-{}", std::process::id()));
        let file = File::create_new(&path).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut out = Stdio::new(file, Interest::WRITABLE).unwrap();
            let (release, wait) = mpsc::channel();
            let busy = tokio::task::spawn_blocking(move || wait.recv().unwrap());
            out.write_all(b"redirected").await.unwrap();
            poll_fn(|cx| {
                assert!(Pin::new(&mut out).poll_flush(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            release.send(()).unwrap();
            busy.await.unwrap();
            out.shutdown().await.unwrap();

            let mut input = Stdio::new(File::open(&path).unwrap(), Interest::READABLE).unwrap();
            let mut buf = Vec::new();
            input.read_to_end(&mut buf).await.unwrap();
            assert_eq!(buf, b"redirected");
        });
        std::fs::remove_file(path).unwrap();
    }
}
