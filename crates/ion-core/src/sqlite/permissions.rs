use std::{
    fs::{self, DirBuilder, OpenOptions},
    io,
    path::Path,
};

pub(super) fn private_file() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut dir = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    match create_private_dir(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                create_private_dir_all(parent)?;
                match create_private_dir(path) {
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
                        Ok(())
                    }
                    res => res,
                }
            } else {
                Err(err)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        res => res,
    }
}

pub(super) fn lock_file() -> OpenOptions {
    let mut opts = private_file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    opts
}

#[cfg(unix)]
pub(super) fn verify_path(path: &Path, opened: &fs::Metadata) -> Result<(), crate::JournalError> {
    use crate::journal::storage;
    use std::os::unix::fs::MetadataExt;

    let now = fs::symlink_metadata(path).map_err(storage)?;
    if !now.is_file() || now.nlink() != 1 || (now.dev(), now.ino()) != (opened.dev(), opened.ino())
    {
        return Err(storage(
            "journal path changed or is not a private regular file",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn verify_path(_: &Path, _: &fs::Metadata) -> Result<(), crate::JournalError> {
    Ok(())
}

pub(super) fn verify_db(db: &rusqlite::Connection) -> Result<(), crate::JournalError> {
    #[cfg(unix)]
    {
        let mut moved = 0;
        db.file_control(Some("main"), rusqlite::FileControl::HasMoved(&mut moved))
            .map_err(super::sqlite)?;
        if moved != 0 {
            return Err(crate::journal::storage("opened journal inode moved"));
        }
    }
    #[cfg(not(unix))]
    let _ = db;
    Ok(())
}
