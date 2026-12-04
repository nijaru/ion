#[cfg(not(unix))]
mod portable;
#[cfg(unix)]
mod unix;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::Path,
};

use ion_runtime::CancellationToken;

use ion_runtime::ToolError;

#[cfg(not(unix))]
pub(super) use portable::Target;
#[cfg(unix)]
pub(super) use unix::Target;

pub(super) fn open_regular(path: &Path) -> Result<File, ToolError> {
    regular(nofollow().read(true).open(path)?)
}

pub(super) fn nofollow() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        opts.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    opts
}

pub(super) fn read_regular(path: &Path, cap: u64) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let file = nofollow().read(true).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    if meta.len() <= cap {
        file.take(cap + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 <= cap {
            return Ok(Some(buf));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("file exceeds {cap} bytes"),
    ))
}

fn regular(file: File) -> Result<File, ToolError> {
    if !file.metadata()?.is_file() {
        return Err(ToolError::Failed("target must be a regular file".into()));
    }
    Ok(file)
}

pub(super) fn chunks(
    mut file: File,
    cancel: &CancellationToken,
    mut apply: impl FnMut(&[u8]),
) -> Result<(), ToolError> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        apply(&buf[..n]);
    }
}

pub(super) fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::Cancelled)
    } else {
        Ok(())
    }
}
