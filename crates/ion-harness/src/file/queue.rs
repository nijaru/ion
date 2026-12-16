use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use ion_agent::{CancellationToken, ToolError, spawn_blocking};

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
    path: PathBuf,
    create_dirs: bool,
    cancel: CancellationToken,
    run: impl FnOnce(Target) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    mutate_many(vec![path], create_dirs, cancel, move |mut files| {
        run(files.remove(0))
    })
    .await
}

pub(crate) async fn mutate_many<T: Send + 'static>(
    paths: Vec<PathBuf>,
    create_dirs: bool,
    cancel: CancellationToken,
    run: impl FnOnce(Vec<Target>) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let paths = spawn_blocking(move || {
        paths
            .iter()
            .map(|path| Ok(canonical_target(path)?))
            .collect::<Result<Vec<_>, ToolError>>()
    })
    .await?;
    // Acquire in a global order, but prepare and publish in caller order.
    let mut order: Vec<_> = paths.iter().collect();
    order.sort_unstable();
    if order.windows(2).any(|w| w[0] == w[1]) {
        return Err(ToolError::InvalidArgs(
            "combine edits for the same file into one entry".into(),
        ));
    }
    let mut held = Vec::with_capacity(order.len());
    for path in order {
        let entry = Entry::new(path.clone());
        let guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Cancelled),
            guard = entry.lock.clone().lock_owned() => guard,
        };
        // Drop the guard before Entry checks the lock's reference count.
        held.push((guard, entry));
    }
    spawn_blocking(move || {
        let _held = held;
        check_cancel(&cancel)?;
        let targets = paths
            .iter()
            .map(|path| Target::new(path, create_dirs, &cancel))
            .collect::<Result<_, _>>()?;
        run(targets)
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
        let active = tokio::spawn(mutate(
            path.clone(),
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
        let earlier = dir.path().join("earlier");
        let waiter = mutate_many(vec![alias, earlier.clone()], true, cancel.clone(), |_| {
            Err::<(), _>(ToolError::Failed("cancelled mutation ran".into()))
        });
        tokio::pin!(waiter);
        assert!(
            timeout(Duration::from_millis(25), &mut waiter)
                .await
                .is_err()
        );
        let independent = dir.path().join("independent");
        timeout(
            Duration::from_secs(1),
            mutate(independent, true, CancellationToken::new(), |_| Ok(())),
        )
        .await
        .unwrap()
        .unwrap();
        cancel.cancel();
        assert!(matches!(waiter.await, Err(ToolError::Cancelled)));
        // Cancellation releases any earlier locks without waiting for the
        // unrelated owner of the last file to finish.
        timeout(
            Duration::from_secs(1),
            mutate(earlier, true, CancellationToken::new(), |_| Ok(())),
        )
        .await
        .unwrap()
        .unwrap();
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
