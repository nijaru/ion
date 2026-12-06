use std::{
    fs::{Metadata, OpenOptions},
    io,
    path::Path,
};

use super::{AuthError, LIMIT};
use crate::file::nofollow;

pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // Windows only supports flushing a directory via the volume, not its handle.
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    std::fs::File::open(path)?.sync_all()
}

pub(super) fn open_options() -> OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut opts = nofollow();
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        opts
    }
    #[cfg(not(windows))]
    nofollow()
}

pub(super) fn check_file(meta: &Metadata) -> Result<(), AuthError> {
    if !meta.is_file() {
        return Err(AuthError::UnsafeStorage("auth files must be regular files"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(AuthError::UnsafeStorage(
                "auth files must not be reparse points",
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 || meta.mode() & 0o077 != 0 {
            return Err(AuthError::UnsafeStorage(
                "auth files must be private and not hard-linked",
            ));
        }
    }
    if meta.len() > LIMIT {
        return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
    }
    Ok(())
}
