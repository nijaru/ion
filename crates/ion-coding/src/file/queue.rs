use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use ion_runtime::{CancellationToken, ToolError, spawn_blocking};

use super::{Target, check_cancel};

type Lock = tokio::sync::Mutex<()>;
static QUEUE: OnceLock<Mutex<HashMap<PathBuf, Arc<Lock>>>> = OnceLock::new();

struct Entry {
    path: PathBuf,
    lock: Arc<Lock>,
}

impl Entry {
    fn new(path: PathBuf) -> Self {
        let mut queue = QUEUE
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let lock = queue.entry(path.clone()).or_default().clone();
        Self { path, lock }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(queue) = QUEUE.get() {
            let mut queue = queue.lock().unwrap_or_else(|err| err.into_inner());
            if Arc::strong_count(&self.lock) == 2 {
                queue.remove(&self.path);
            }
        }
    }
}

pub(crate) async fn mutate<T: Send + 'static>(
    path: impl FnOnce() -> PathBuf + Send + 'static,
    create_dirs: bool,
    cancel: CancellationToken,
    run: impl FnOnce(Target) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let path = spawn_blocking(move || Ok(canonical_target(&path())?)).await?;
    let entry = Entry::new(path);
    let guard = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ToolError::Cancelled),
        guard = entry.lock.clone().lock_owned() => guard,
    };
    spawn_blocking(move || {
        let _entry = entry;
        let _guard = guard;
        check_cancel(&cancel)?;
        run(Target::new(&_entry.path, create_dirs, &cancel)?)
    })
    .await
}

fn canonical_target(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        let err = match at.canonicalize() {
            Ok(mut base) => {
                base.extend(missing.into_iter().rev());
                return Ok(base);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => err,
            Err(err) => return Err(err),
        };
        let (Some(name), Some(parent)) = (at.file_name(), at.parent()) else {
            return Err(err);
        };
        missing.push(name);
        at = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::time::Duration;
    use tokio::{sync::oneshot, time::timeout};

    #[tokio::test]
    async fn queue_is_per_file_and_cancelled_waiters_do_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held");
        let alias = dir.path().join(".").join("held");
        let (started, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let target = path.clone();
        let active = tokio::spawn(mutate(
            move || target,
            true,
            CancellationToken::new(),
            move |_| {
                started.send(()).unwrap();
                held.recv().unwrap();
                Ok(())
            },
        ));
        running.await.unwrap();

        let cancel = CancellationToken::new();
        let waiter = mutate(
            move || alias,
            true,
            cancel.clone(),
            |_| Err::<(), _>(ToolError::Failed("cancelled mutation ran".into())),
        );
        tokio::pin!(waiter);
        assert!(
            timeout(Duration::from_millis(25), &mut waiter)
                .await
                .is_err()
        );
        let independent = dir.path().join("independent");
        timeout(
            Duration::from_secs(1),
            mutate(
                move || independent,
                true,
                CancellationToken::new(),
                |_| Ok(()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        cancel.cancel();
        assert!(matches!(waiter.await, Err(ToolError::Cancelled)));
        release.send(()).unwrap();
        active.await.unwrap().unwrap();
        assert!(
            !QUEUE
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .contains_key(&canonical_target(&path).unwrap())
        );
    }
}
