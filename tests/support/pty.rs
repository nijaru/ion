// Concurrent posix_openpt calls on Darwin can fail with errno -6. Only
// serialize allocation, not the sessions or the child processes under test.
pub fn allocate<T>(open: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "macos")]
    let _guard = {
        static ALLOC: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ALLOC.lock().unwrap_or_else(|err| err.into_inner())
    };
    open()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn pair(cols: u16, rows: u16) -> rustix::io::Result<(std::fs::File, std::fs::File)> {
    use rustix::{
        fs::{Mode, OFlags, open},
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        termios::{Winsize, tcsetwinsize},
    };

    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
    #[cfg(target_os = "linux")]
    let flags = flags | OpenptFlags::CLOEXEC;
    let master = allocate(|| openpt(flags))?;
    #[cfg(target_os = "macos")]
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave = open(
        ptsname(&master, Vec::new())?,
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    tcsetwinsize(
        &slave,
        Winsize {
            ws_col: cols,
            ws_row: rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok((master.into(), slave.into()))
}
