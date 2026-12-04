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
    File(Nonblock),
}

struct Nonblock {
    file: File,
    restore_blocking: bool,
}

impl Stdio {
    fn new(file: File, interest: Interest) -> io::Result<Self> {
        let ty = file.metadata()?.file_type();
        let tty = isatty(&file).unwrap_or(false);
        let flags = OFlag::from_bits_retain(fcntl(&file, FcntlArg::F_GETFL)?);
        let restore_blocking = !flags.contains(OFlag::O_NONBLOCK);
        if restore_blocking {
            fcntl(&file, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        }
        let fd = Nonblock {
            file,
            restore_blocking,
        };
        if ty.is_fifo() || ty.is_socket() || tty {
            Ok(Self::Pollable(register(fd, interest)?))
        } else {
            Ok(Self::File(fd))
        }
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
        let coop = ready!(poll_proceed(cx));
        let buf = dst.initialize_unfilled();
        let n = match self.get_mut() {
            Self::File(fd) => fd.file.read(buf)?,
            Self::Pollable(fd) => loop {
                let mut ready = ready!(fd.poll_read_ready(cx))?;
                if let Ok(out) = ready.try_io(|fd| (&fd.get_ref().file).read(buf)) {
                    break out?;
                }
            },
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
        let coop = ready!(poll_proceed(cx));
        let n = match self.get_mut() {
            Self::File(fd) => fd.file.write(buf)?,
            Self::Pollable(fd) => loop {
                let mut ready = ready!(fd.poll_write_ready(cx))?;
                if let Ok(out) = ready.try_io(|fd| (&fd.get_ref().file).write(buf)) {
                    break out?;
                }
            },
        };
        coop.made_progress();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}
