use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use ion_agent::{HostPermissions, ToolContext, ToolError, spawn_blocking};

use super::{Target, check_cancel};

type Lock = tokio::sync::Mutex<()>;
static QUEUE: LazyLock<Mutex<HashMap<PathBuf, Arc<Lock>>>> = LazyLock::new(Mutex::default);

struct Entry(PathBuf);

impl Entry {
    fn register(path: PathBuf) -> (Self, Arc<Lock>) {
        let mut queue = QUEUE.lock().unwrap_or_else(|err| err.into_inner());
        let lock = queue.entry(path.clone()).or_default().clone();
        (Self(path), lock)
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        // The waiter or guard drops its Arc first. Keeping another Arc in
        // Entry would let concurrent destructors each see the other as live.
        let mut queue = QUEUE.lock().unwrap_or_else(|err| err.into_inner());
        if queue
            .get(&self.0)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            queue.remove(&self.0);
        }
    }
}

pub(crate) async fn mutate<T: Send + 'static>(
    path: PathBuf,
    create_dirs: bool,
    ctx: ToolContext,
    run: impl FnOnce(Target, ToolContext) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    mutate_many(
        vec![(path, String::new())],
        create_dirs,
        ctx,
        move |mut files, _, ctx| run(files.remove(0), ctx),
    )
    .await
}

pub(crate) async fn mutate_many<T: Send + 'static>(
    files: Vec<(PathBuf, String)>,
    create_dirs: bool,
    ctx: ToolContext,
    run: impl FnOnce(Vec<Target>, &[String], ToolContext) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    // Keep caller spellings for diagnostics, never the resolved alias.
    let multiple = files.len() > 1;
    let (paths, labels): (Vec<_>, Vec<_>) = spawn_blocking(move || {
        files
            .into_iter()
            .map(|(path, label)| {
                let path = canonical_target(&path)
                    .map_err(|err| preflight_error(err.into(), &label, multiple))?;
                Ok((path, label))
            })
            .collect::<Result<_, ToolError>>()
    })
    .await?;
    // Check the entire group before opening or creating any directories.
    let scoped = ctx.policy.permissions != HostPermissions::Unsandboxed;
    if scoped
        && (!ctx.cwd.is_absolute()
            || ctx.cwd.parent().is_none()
            || paths
                .iter()
                .any(|p| !p.starts_with(&ctx.cwd) || p == &ctx.cwd))
    {
        return Err(ToolError::Denied("write target outside workspace".into()));
    }
    // Acquire in a global order, but prepare and publish in caller order.
    let mut order: Vec<_> = paths.iter().zip(&labels).collect();
    order.sort_by_key(|&(path, _)| path);
    if let Some(pair) = order.windows(2).find(|w| w[0].0 == w[1].0) {
        return Err(ToolError::InvalidArgs(format!(
            "{} and {}: combine edits for the same file into one entry; no files changed",
            pair[0].1, pair[1].1
        )));
    }
    let mut held = Vec::with_capacity(order.len());
    for (path, _) in order {
        let (entry, lock) = Entry::register(path.clone());
        let guard = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            guard = lock.lock_owned() => guard,
        };
        // Drop the guard before Entry checks the lock's reference count.
        held.push((guard, entry));
    }
    spawn_blocking(move || {
        let _held = held;
        check_cancel(&ctx.cancel)?;
        let open = |path: &Path| {
            if scoped {
                #[cfg(unix)]
                return Target::scoped(&ctx.cwd, path, create_dirs, &ctx.cancel);
                #[cfg(not(unix))]
                return Err(ToolError::Denied("workspace writes require Unix".into()));
            }
            Target::new(path, create_dirs, &ctx.cancel)
        };
        let targets = paths
            .iter()
            .zip(&labels)
            .map(|(path, label)| open(path).map_err(|err| preflight_error(err, label, multiple)))
            .collect::<Result<_, _>>()?;
        run(targets, &labels, ctx)
    })
    .await
}

pub(crate) fn preflight_error(err: ToolError, label: &str, multiple: bool) -> ToolError {
    if !multiple {
        return err;
    }
    match err {
        ToolError::Failed(msg) => ToolError::Failed(format!("{label}: {msg}; no files changed")),
        ToolError::InvalidArgs(msg) => {
            ToolError::InvalidArgs(format!("{label}: {msg}; no files changed"))
        }
        err => err,
    }
}

fn canonical_target(path: &Path) -> io::Result<PathBuf> {
    // Path::file_name strips trailing separators and "/.". Reject directory
    // syntax before rebuilding missing components as a file target.
    let last = path
        .as_os_str()
        .as_encoded_bytes()
        .rsplit(|&b| std::path::is_separator(char::from(b)))
        .next();
    if matches!(last, Some(b"" | b"." | b"..")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a file path, not a directory",
        ));
    }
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
    use ion_agent::CancellationToken;

    fn context(cancel: CancellationToken) -> ToolContext {
        ToolContext::new(PathBuf::new(), cancel, 1024)
    }
    use std::time::Duration;
    use tokio::{sync::oneshot, time::timeout};

    #[test]
    fn delayed_cleanup_cannot_remove_a_new_file_lock() {
        let path = tempfile::tempdir().unwrap().path().join("reused");
        let (old, a) = Entry::register(path.clone());
        let (last, b) = Entry::register(path.clone());
        assert!(Arc::ptr_eq(&a, &b));
        // Both operations release their locks before either cleans up.
        drop((a, b));
        drop(last);
        assert!(!QUEUE.lock().unwrap().contains_key(&path));
        let (new, held) = Entry::register(path.clone());
        drop(old);
        assert!(Arc::ptr_eq(&held, &QUEUE.lock().unwrap()[&path]));
        drop((held, new));
        assert!(!QUEUE.lock().unwrap().contains_key(&path));
    }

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
            context(CancellationToken::new()),
            move |_, _| {
                started.send(()).unwrap();
                held.recv().unwrap();
                Ok(())
            },
        ));
        running.await.unwrap();

        let cancel = CancellationToken::new();
        let earlier = dir.path().join("earlier");
        let waiter = mutate_many(
            vec![(alias, "alias".into()), (earlier.clone(), "earlier".into())],
            true,
            context(cancel.clone()),
            |_, _, _| Err::<(), _>(ToolError::Failed("cancelled mutation ran".into())),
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
                independent,
                true,
                context(CancellationToken::new()),
                |_, _| Ok(()),
            ),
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
            mutate(earlier, true, context(CancellationToken::new()), |_, _| {
                Ok(())
            }),
        )
        .await
        .unwrap()
        .unwrap();
        release.send(()).unwrap();
        active.await.unwrap().unwrap();
        assert!(
            !QUEUE
                .lock()
                .unwrap()
                .contains_key(&canonical_target(&path).unwrap())
        );
    }
}
