#[cfg(not(unix))]
mod portable;
#[cfg(unix)]
mod unix;

use std::{fs::File, io::Read, path::Path};

use ion_runtime::CancellationToken;

use ion_runtime::ToolError;

#[cfg(not(unix))]
pub(super) use portable::Target;
#[cfg(unix)]
pub(super) use unix::Target;

pub(super) fn open_regular(path: &Path) -> Result<File, ToolError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        opts.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    regular(opts.open(path)?)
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
