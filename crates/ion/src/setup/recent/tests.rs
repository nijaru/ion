#![allow(clippy::unwrap_used)]

use super::*;
use crate::setup::reopen::{Target, resolve_arg, resolve_inspect_arg};
use ion_harness::config::IonHome;
#[cfg(unix)]
use ion_session::SqliteHistory;
use ion_session::{SessionId, SqliteJournal};
use rusqlite::Connection;

fn home() -> (tempfile::TempDir, IonHome) {
    let temp = tempfile::tempdir().unwrap();
    let home = IonHome::new(temp.path().canonicalize().unwrap());
    fs::create_dir(home.sessions()).unwrap();
    (temp, home)
}

fn named(path: &Path, id: &str, cwd: &Path) {
    let mut db = SqliteJournal::open_new_in(path, SessionId(id.into()), cwd.to_str()).unwrap();
    db.set_name(Some("private session title")).unwrap();
}

#[test]
fn id_index_tracks_missing_moved_duplicate_and_replaced_journals() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let [a, b, c] = ["a.db", "b.db", "c.db"].map(|name| dir.join(name));
    let query = Path::new("id:first");
    let find = || resolve_arg(&home, query).unwrap().unwrap().0;
    named(&a, "first", home.path());
    assert_eq!(find(), a);
    fs::rename(&a, &b).unwrap();
    assert_eq!(find(), b);
    fs::copy(&b, &a).unwrap();
    for result in [resolve_arg(&home, query), resolve_inspect_arg(&home, query)] {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("multiple journals")
        );
    }
    let stamp = fs::metadata(&a).unwrap().modified().unwrap();
    named(&c, "other", home.path());
    fs::File::open(&c).unwrap().set_modified(stamp).unwrap();
    fs::rename(c, &a).unwrap();
    assert_eq!(find(), b);
    fs::remove_file(&b).unwrap();
    assert!(resolve_arg(&home, query).is_err());
    assert_eq!(
        resolve_arg(&home, Path::new("id:other"))
            .unwrap()
            .unwrap()
            .0,
        a
    );
}

#[test]
fn a_busy_original_cannot_make_a_backup_unique() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let original = dir.join("original.db");
    let backup = dir.join("backup.db");
    let id = "01912345-0000-7000-8000-000000000000";
    named(&original, id, home.path());
    fs::copy(&original, &backup).unwrap();
    let lock = Connection::open(&original).unwrap();
    lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE")
        .unwrap();

    let query = format!("id:{id}");
    for result in [
        resolve_arg(&home, Path::new(&query)),
        resolve_inspect_arg(&home, Path::new(&id[..8])),
    ] {
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("journal path") && err.contains("original.db"),
            "{err}"
        );
    }
    assert!(Target::named(&home, backup, false).is_ok());
    drop(lock);
    let err = resolve_arg(&home, Path::new(&query))
        .unwrap_err()
        .to_string();
    assert!(err.contains("multiple journals"), "{err}");
}

#[test]
fn program_resume_verifies_the_whole_archive_before_advertising_a_journal() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let id = SessionId(uuid::Uuid::now_v7().to_string());
    let live = SqliteJournal::open_new_in(
        dir.join(format!("{}.db", id.0)),
        id.clone(),
        home.path().to_str(),
    )
    .unwrap();
    let binding = live.history_binding().unwrap();
    let cancel = CancellationToken::new();
    let selector = || crate::setup::reopen::resume_selector(&home, &binding, &id, &cancel);
    let source = dir.join("other.db");
    named(&source, "other", home.path());
    // Backups of unrelated journals cannot change this exact selector.
    for i in 0..256 {
        fs::copy(&source, dir.join(format!("copy-{i}.db"))).unwrap();
    }
    assert_eq!(selector(), Some(format!("id:{}", id.0)));
    let extra = dir.join("duplicate.db");
    fs::write(&extra, b"not a journal").unwrap();
    assert_eq!(selector(), None);
    fs::remove_file(&extra).unwrap();
    named(&extra, &id.0, home.path());
    assert_eq!(selector(), None);
    fs::remove_file(extra).unwrap();
    cancel.cancel();
    assert_eq!(selector(), None);
}

#[test]
fn exact_resume_never_substitutes_a_fork_or_creates_a_missing_journal() {
    let (_temp, home) = home();
    let id = uuid::Uuid::now_v7().to_string();
    let selector = PathBuf::from(format!("id:{id}"));
    named(
        &home.sessions().join("different.db"),
        &format!("fork-{id}"),
        home.path(),
    );
    assert!(Target::named(&home, selector, false).is_err());
    assert!(
        resolve_arg(&home, Path::new(&format!("id:{}", &id[id.len() - 8..])))
            .unwrap()
            .is_some()
    );
}

#[test]
fn an_open_writer_can_change_visibility_in_the_wal_without_changing_revision() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let path = dir.join("live.db");
    let latest = || latest(&dir, home.path()).unwrap();
    named(&path, "live", home.path());
    let original = latest().unwrap();
    let older = dir.join("older.db");
    named(&older, "older", home.path());
    for (file, seconds) in [(&path, 1), (&older, 2)] {
        fs::File::open(file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }
    assert_eq!(latest().unwrap().path, older);
    let mut db = SqliteJournal::open_existing(&path).unwrap();
    let modified = || fs::metadata(&path).unwrap().modified().unwrap();
    let before = modified();
    db.set_name(None).unwrap();
    assert_eq!(modified(), before);
    assert_eq!(
        list(&dir, None, &CancellationToken::new()).unwrap().len(),
        1
    );
    assert!(resolve_arg(&home, Path::new("id:live")).is_ok());
    db.set_name(Some("new name")).unwrap();
    assert_eq!(latest(), Some(original));
    assert_eq!(modified(), before);
}

#[tokio::test]
async fn wal_only_turn_changes_workspace_and_invalidates_the_listed_cut() {
    use ion_agent::{Runtime, ScriptedProvider};
    use ion_ai::{ContentPart, ModelId, ModelRef, ProviderId, Response, StopReason};
    let (_temp, home) = home();
    let dir = home.sessions();
    let path = dir.join("live.db");
    named(&path, "live", home.path());
    let old = latest(&dir, home.path()).unwrap().unwrap();
    let rt = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: vec![ContentPart::Text("done".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .cwd(&dir)
    .build()
    .unwrap();
    let session = rt.open_existing(&path).await.unwrap();
    session.prompt("private first prompt").await.unwrap();
    assert!(latest(&dir, home.path()).unwrap().is_none());
    let new = latest(&dir, &dir).unwrap().unwrap();
    assert!(new.rev > old.rev);
    assert!(Target::listed(&dir, old).is_err());
    session.close().await.unwrap();
    assert_eq!(latest(&dir, &dir).unwrap(), Some(new));
    #[cfg(unix)]
    {
        let cache = dir.join(format!(".ion-catalog-{}", SqliteHistory::FORMAT));
        let bytes = fs::read(cache).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private first prompt"));
    }
}

#[test]
fn continue_does_not_skip_an_incompatible_newest_root() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let [a, b] = ["a.db", "b.db"].map(|name| dir.join(name));
    named(&a, "first", home.path());
    named(&b, "second", home.path());
    fs::write(dir.join("unrelated.db"), b"not sqlite").unwrap();
    Connection::open(dir.join("other.db"))
        .unwrap()
        .execute("CREATE TABLE meta (key TEXT, value TEXT)", [])
        .unwrap();
    let latest = || Target::recent(&home, home.path().to_owned(), false);
    let db = Connection::open(&b).unwrap();
    db.execute("UPDATE meta SET last_activity_ms=1", [])
        .unwrap();
    assert!(latest().is_ok());
    db.execute("UPDATE meta SET format_version=-1", []).unwrap();
    assert!(latest().is_ok(), "older incompatible journal");
    db.execute("UPDATE meta SET last_activity_ms=4000000000000", [])
        .unwrap();
    let err = latest().err().unwrap().to_string();
    assert!(
        err.contains("unsupported journal format -1") && err.contains("b.db"),
        "{err}"
    );
    let rows = list(&dir, None, &CancellationToken::new()).unwrap();
    assert_eq!(rows.map(|r| r.target.path).collect::<Vec<_>>(), [a]);
    db.execute("UPDATE meta SET root_workspace=?1", [dir.to_str().unwrap()])
        .unwrap();
    assert!(latest().is_ok(), "incompatible journal from another folder");
}

#[test]
fn continue_never_breaks_a_latest_activity_tie_by_filename() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let original = dir.join("original.db");
    named(&original, "first", home.path());
    for name in ["a.db", "z.db"] {
        let copy = dir.join(name);
        fs::copy(&original, &copy).unwrap();
        for path in [&original, &copy] {
            fs::File::open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH)
                .unwrap();
        }
        let err = latest(&dir, home.path()).unwrap_err().to_string();
        assert!(
            err.contains("same activity") && err.contains("--session"),
            "{err}"
        );
        assert_eq!(
            list(&dir, None, &CancellationToken::new()).unwrap().len(),
            2
        );
        fs::remove_file(copy).unwrap();
        assert_eq!(latest(&dir, home.path()).unwrap().unwrap().path, original);
    }
}

#[test]
fn busy_header_with_an_old_mtime_cannot_redirect_continue() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let older = dir.join("older.db");
    let newer = dir.join("newer.db");
    for (path, id, activity) in [(&older, "older", 2000), (&newer, "newer", 3000)] {
        named(path, id, home.path());
        Connection::open(path)
            .unwrap()
            .execute("UPDATE meta SET last_activity_ms=?1", [activity])
            .unwrap();
    }
    fs::File::open(&newer)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    let lock = Connection::open(&newer).unwrap();
    lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE")
        .unwrap();
    let err = latest(&dir, home.path()).unwrap_err().to_string();
    assert!(err.contains("newer.db"), "{err}");
    drop(lock);
    assert_eq!(latest(&dir, home.path()).unwrap().unwrap().path, newer);
}

#[test]
fn incompatible_root_tied_for_latest_blocks_continue_in_either_filename_order() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let good = dir.join("middle.db");
    named(&good, "good", home.path());
    Connection::open(&good)
        .unwrap()
        .execute("UPDATE meta SET last_activity_ms=1234", [])
        .unwrap();
    for name in ["a.db", "z.db"] {
        let bad = dir.join(name);
        named(&bad, "bad", home.path());
        Connection::open(&bad)
            .unwrap()
            .execute(
                "UPDATE meta SET last_activity_ms=1234, format_version=-1",
                [],
            )
            .unwrap();
        let err = latest(&dir, home.path()).unwrap_err().to_string();
        assert!(
            err.contains(name) && err.contains("unsupported journal format -1"),
            "{err}"
        );
        fs::remove_file(bad).unwrap();
    }
}

#[test]
fn uncached_discovery_failure_blocks_continue_but_not_explicit_selection() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let older = dir.join("older.db");
    named(&older, "older", home.path());
    fs::File::open(&older)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    for (path, damage) in [
        (dir.join("newer.db"), Some("DELETE FROM meta")),
        (dir.join("custom.db"), Some("DROP TABLE meta")),
        (dir.join(format!("{}.db", uuid::Uuid::now_v7())), None),
    ] {
        named(&path, "newer", home.path());
        if let Some(sql) = damage {
            Connection::open(&path).unwrap().execute(sql, []).unwrap();
        } else {
            fs::write(&path, b"corrupted header").unwrap();
        }
        for _ in 0..2 {
            let error = latest(&dir, home.path()).unwrap_err().to_string();
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert_eq!(
                list(&dir, None, &CancellationToken::new()).unwrap().len(),
                1
            );
            // A damaged candidate cannot establish ID uniqueness. An
            // explicit journal path still selects the unaffected session.
            assert!(resolve_arg(&home, Path::new("id:older")).is_err());
            assert!(Target::named(&home, older.clone(), false).is_ok());
        }
        fs::File::open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        assert!(
            latest(&dir, home.path()).is_err(),
            "mtime cannot prove activity"
        );
        fs::remove_file(path).unwrap();
        assert_eq!(latest(&dir, home.path()).unwrap().unwrap().path, older);
    }
}

#[cfg(unix)]
#[test]
fn known_unreadable_latest_does_not_fall_through_on_repeat_scans() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let path = dir.join("z.db");
    let older = dir.join("a.db");
    named(&older, "older", home.path());
    fs::File::open(older)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    named(&path, "newer", home.path());
    assert_eq!(latest(&dir, home.path()).unwrap().unwrap().path, path);
    fs::write(&path, b"unreadable").unwrap();
    for _ in 0..2 {
        assert!(
            latest(&dir, home.path())
                .unwrap_err()
                .to_string()
                .contains("z.db")
        );
    }
    fs::remove_file(path).unwrap();
    assert_eq!(latest(&dir, home.path()).unwrap().unwrap().id.0, "older");
}

#[cfg(unix)]
#[test]
fn delayed_cache_publication_cannot_hide_a_missed_write() {
    let (_temp, home) = home();
    let dir = home.sessions();
    let path = dir.join("same.db");
    named(&path, "first", home.path());
    let mut delayed = Catalog::load(&dir);
    assert!(delayed.read(&path).unwrap().unwrap().visible);
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    SqliteJournal::open_existing(&path)
        .unwrap()
        .set_name(None)
        .unwrap();
    fs::File::open(&path).unwrap().set_modified(mtime).unwrap();
    assert!(latest(&dir, home.path()).unwrap().is_none());
    delayed.finish();
    assert!(latest(&dir, home.path()).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn warm_scan_opens_only_changed_headers_and_recovers_from_damage() {
    use std::os::unix::fs::MetadataExt;
    let (_temp, home) = home();
    let dir = home.sessions();
    let paths: Vec<_> = (0..64).map(|i| dir.join(format!("{i}.db"))).collect();
    for path in &paths {
        named(path, "first", home.path());
    }
    let scan = || {
        let mut catalog = Catalog::load(&dir);
        for path in &paths {
            assert!(catalog.read(path).unwrap().unwrap().visible);
        }
        let reads = catalog.reads;
        catalog.finish();
        reads
    };
    assert_eq!(scan(), paths.len());
    assert_eq!(scan(), 0);
    let cache = dir.join(format!(".ion-catalog-{}", SqliteHistory::FORMAT));
    assert_eq!(fs::metadata(&cache).unwrap().mode() & 0o077, 0);
    let mut bytes = fs::read(&cache).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("private session title"));
    let start = bytes.windows(5).position(|s| s == b"first").unwrap();
    bytes[start] = b'x';
    fs::write(&cache, bytes).unwrap();
    assert_eq!(scan(), paths.len());
    let replacement = dir.join("replacement.db");
    named(&replacement, "second", home.path());
    fs::rename(replacement, &paths[0]).unwrap();
    assert_eq!(scan(), 1);
    assert_eq!(scan(), 0);
    fs::remove_file(&cache).unwrap();
    fs::create_dir(&cache).unwrap(); // cannot publish; discovery still works
    assert_eq!(scan(), paths.len());
}
