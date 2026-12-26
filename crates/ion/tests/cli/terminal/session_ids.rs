use super::*;

#[tokio::test]
async fn generated_session_filename_matches_its_recorded_session_id() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let mut tty = Pty::open(&mut cli.cmd([] as [&str; 0]));
    tty.ready().await;
    tty.send("/name auto\r").await;
    tty.until("Session name saved").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let dir = cli.home().join("sessions");
    let path = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .unwrap();
    let stem = path.file_stem().unwrap().to_str().unwrap();
    let doc = decode(&success(cli.run(&["inspect", stem, "--json"]).await));
    assert_eq!(doc["session"], stem);
    assert_eq!(doc["name"], "auto");
}

#[tokio::test]
async fn incomplete_id_scan_prints_the_exact_path_without_breaking_explicit_lookup() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let dir = cli.home().join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("named.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    tty.send("/name saved\r").await;
    tty.until("Session name saved").await;
    let id = ion_session::SqliteHistory::open(&db)
        .unwrap()
        .header()
        .unwrap()
        .session
        .0;
    fs::write(dir.join("unreadable.db"), b"not a journal").unwrap();
    tty.send("/quit\r").await;
    tty.until(&format!(
        "ion --session '{}'",
        db.canonicalize().unwrap().display()
    ))
    .await;
    tty.done().await;
    let doc = decode(&success(cli.run(&["inspect", &id, "--json"]).await));
    assert_eq!(doc["name"], "saved");
}

#[tokio::test]
async fn named_empty_clone_reopens_by_id_after_a_file_rename() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let mut tty = Pty::open(&mut cli.cmd(["--session", "source.db"]));
    tty.ready().await;
    tty.send("/name original\r").await;
    tty.until("Session name saved").await;
    tty.send("/clone\r").await;
    tty.until("Cloned session").await;

    let dir = cli.home().join("sessions");
    let path = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "db"))
        .unwrap();
    let db = ion_session::SqliteHistory::open(&path).unwrap();
    assert_eq!(db.name().unwrap(), None);
    let id = db.header().unwrap().session.0;
    drop(db);
    assert!(id.starts_with("fork-"));
    tty.send("/name branch\r/quit\r").await;
    tty.done().await;
    // A closed journal can still have committed pages in its WAL.
    let renamed = dir.join("renamed.db");
    fs::rename(&path, &renamed).unwrap();
    let wal = path.with_extension("db-wal");
    if wal.try_exists().unwrap() {
        fs::rename(wal, renamed.with_extension("db-wal")).unwrap();
    }
    for selector in [&id[..], &id[..13], &id[id.len() - 8..]] {
        let doc = decode(&success(cli.run(&["inspect", selector, "--json"]).await));
        assert_eq!(doc["session"], id);
        assert_eq!(doc["name"], "branch");
        assert_eq!(doc["turns"], 0);
    }
    let mut tty = Pty::open(&mut cli.cmd(["--session", &id]));
    tty.ready().await;
    tty.send("/name --clear\r").await;
    tty.until("Session name cleared").await;
    assert_eq!(
        ion_session::SqliteHistory::open(&renamed)
            .unwrap()
            .name()
            .unwrap(),
        None
    );
    tty.send("/name renamed branch\r/quit\r").await;
    tty.done().await;
    assert!(!cli.path().join(&id).exists());
    let doc = decode(&success(cli.run(&["inspect", "source.db", "--json"]).await));
    assert_eq!(doc["name"], "original");
    assert_ne!(doc["session"], id);
    let doc = decode(&success(cli.run(&["inspect", &id, "--json"]).await));
    assert_eq!(doc["name"], "renamed branch");

    let mut tty = Pty::open(&mut cli.cmd(["--continue"]));
    tty.ready().await;
    tty.send("/name\r").await;
    tty.until("renamed branch").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let copy = dir.join("copy.db");
    fs::copy(&renamed, &copy).unwrap();
    let wal = renamed.with_extension("db-wal");
    if wal.try_exists().unwrap() {
        fs::copy(wal, copy.with_extension("db-wal")).unwrap();
    }
    for args in [vec!["inspect", &id], vec!["--session", &id, "-p", "no"]] {
        let out = cli.run(&args).await;
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("Ambiguous session ID") && err.contains("journal path"),
            "{err}"
        );
    }
}
