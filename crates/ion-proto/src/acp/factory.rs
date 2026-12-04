use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use ion_runtime::{Runtime, RuntimeProfile, Session};

use crate::ProtoError;

pub struct SessionFactory {
    runtime: Runtime,
    dir: PathBuf,
}

impl SessionFactory {
    pub fn new(runtime: Runtime, dir: impl Into<PathBuf>) -> Self {
        Self {
            runtime,
            dir: dir.into(),
        }
    }

    pub(super) async fn create(&self, cwd: PathBuf) -> Result<(String, Session), ProtoError> {
        let dir = self.dir.clone();
        let (id, dir) = tokio::task::spawn_blocking(move || allocate(&dir))
            .await
            .map_err(io::Error::other)??;
        let session = self
            .runtime(cwd)
            .open_or_create(dir.join("journal.db"))
            .await?;
        Ok((id, session))
    }

    pub(super) async fn load(&self, id: &str, cwd: PathBuf) -> Result<Session, ProtoError> {
        if id.is_empty() || id.len() > 96 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session ID").into());
        }
        let path = self.dir.join(id).join("journal.db");
        Ok(self.runtime(cwd).open_existing(path).await?)
    }

    fn runtime(&self, cwd: PathBuf) -> Runtime {
        let p = self.runtime.profile();
        Runtime::new(RuntimeProfile {
            provider: p.provider.clone(),
            model: p.model.clone(),
            system: p.system.clone(),
            effort: p.effort,
            max_output: p.max_output,
            context: p.context.clone(),
            tools: p.tools.clone(),
            hooks: p.hooks.clone(),
            cwd,
            clock: p.clock.clone(),
        })
    }
}

fn allocate(dir: &Path) -> io::Result<(String, PathBuf)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let id = format!("{:x}-{:x}-{n:x}", now.as_nanos(), std::process::id());
        let path = dir.join(&id);
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok((id, path)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
}
