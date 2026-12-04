#[cfg(any(not(unix), test))]
mod portable;
#[cfg(unix)]
mod unix;

use std::io;

#[cfg(not(unix))]
pub use portable::{stdin, stdout};
#[cfg(unix)]
pub use unix::{stdin, stdout};

pub fn shutdown() -> io::Result<impl Future<Output = ()>> {
    let signal = shutdown_signal()?;
    Ok(async move {
        let _ = signal.await;
    })
}

pub fn shutdown_signal() -> io::Result<impl Future<Output = Option<u8>>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut int = signal(SignalKind::interrupt())?;
        let mut term = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        Ok(async move {
            tokio::select! {
                res = int.recv() => res.map(|()| 130),
                res = term.recv() => res.map(|()| 143),
                res = hup.recv() => res.map(|()| 129),
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async { tokio::signal::ctrl_c().await.ok().map(|()| 130) })
    }
}
