use ion_core::{Entry, Seq, SqliteHistory, ToolStatus, TurnOutcome};

use super::{
    sessions::{request, say},
    *,
};

async fn bash_batch(conn: &mut tokio::net::TcpStream, commands: &[&str]) {
    let calls: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(index, command)| {
            let args = json!({"command":command, "timeout_secs":20});
            json!({
                "index":index, "id":format!("bash{index}"),
                "function":{"name":"bash", "arguments":args.to_string()}
            })
        })
        .collect();
    respond(
        conn,
        &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ],
    )
    .await;
}

#[tokio::test]
async fn queue_recall_and_branch_refresh_follow_the_turn() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let git = cli.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    let head = git.join("HEAD");
    std::fs::write(&head, "ref: refs/heads/before\n").unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", "queue.db"]));
    tty.reply_cursor().await;
    tty.until_visible("(before)").await;
    tty.send("/name sprint-42\r").await;
    tty.until("sprint-42").await;
    tty.send("fixture\r").await;
    let (mut conn, _) = request(&sock).await;
    tty.until_visible("Working").await;
    tty.send("next task\x1b[13;3u").await;
    tty.until("Follow-up: next task").await;
    tty.send("\x1b[1;3A").await;
    tty.until("Queued prompt restored").await;
    std::fs::write(head, "ref: refs/heads/topic2\n").unwrap();
    say(&mut conn, "finished").await;
    tty.until("topic2").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn copy_replays_the_committed_answer_after_stopping_a_tool_batch() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "copy.db"]));
    tty.ready().await;
    tty.send("fixture\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "hello\nworld").await;
    tty.until("world").await;
    let history = SqliteHistory::open(cli.path().join("copy.db")).unwrap();
    settled(&history).await;
    tty.send("run checks\r").await;
    let (mut conn, _) = request(&sock).await;
    let checks = [
        "printf x >> effects; printf '%s%s\\n' CHECK_ RUNNING; exec sleep 20",
        "printf y >> effects",
    ];
    bash_batch(&mut conn, &checks).await;
    tty.until_visible("CHECK_RUNNING").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Turn stopped").await;
    settled(&history).await;
    let statuses: Vec<_> = history
        .page(Seq(0), 32)
        .unwrap()
        .into_iter()
        .filter_map(|r| match r.entry {
            Entry::ToolResult { status, .. } => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(statuses, [ToolStatus::Error, ToolStatus::Skipped]);
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--session", "copy.db"]));
    tty.reply_cursor().await;
    tty.until_visible("skipped").await;
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
    tty.send("/copy\r").await;
    tty.until("\x1b]52;c;aGVsbG8Kd29ybGQ=\x07").await;
    tty.until("Clipboard copy requested").await;
    tty.send("retained draft\x18").await;
    tty.until("\x1b]52;c;aGVsbG8Kd29ybGQ=\x07").await;
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "retained draft"
    );
    let messages = req["messages"].to_string();
    assert!(messages.contains("Command cancelled"), "{messages}");
    assert!(messages.contains("skipped"), "{messages}");
    say(&mut conn, "received").await;
    tty.until("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn history_finds_and_copies_the_middle_of_a_saved_log_without_rerunning_it() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    let home = save(&cli, vec![route("build", sock.local_addr().unwrap())]);
    let db = home.sessions().join("paged.db");
    let mut cmd = cli.cmd(["--session", db.to_str().unwrap()]);
    cmd.env("TMPDIR", cli.path());
    let mut tty = Pty::open(&mut cmd);
    tty.ready().await;
    tty.send("run the long log fixture\r").await;
    let (mut conn, _) = request(&sock).await;
    let command = "printf x >> effects; awk 'BEGIN {for(i=0;i<1023;i++) printf \"%063d\\n\", i}'; \
        printf '%062d\\033[31m%s%s\\033[0m\\n' 0 MIDDLE_ DIAGNOSTIC; \
        awk 'BEGIN {for(i=0;i<900;i++) printf \"%063d\\n\", i}'; \
        printf '\\033[31m%s%s %s\\033[0m\\n' middle_ diagnostic SECOND; \
        awk 'BEGIN {for(i=0;i<700;i++) printf \"%063d\\n\", i}'; printf '%s%s\\n' PAGER_ END";
    bash_batch(&mut conn, &[command]).await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "FIXTURE_LOG_SAVED").await;
    tty.until("FIXTURE_LOG_SAVED").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let history = SqliteHistory::open(db).unwrap();
    let rev = history.head().unwrap().rev;
    let artifact = history
        .page(Seq(0), 16)
        .unwrap()
        .into_iter()
        .find_map(|rec| match rec.entry {
            Entry::ToolResult { artifact, .. } => artifact,
            _ => None,
        })
        .unwrap();
    assert!(
        history
            .artifact_slice(&artifact.id, 65534, 32)
            .unwrap()
            .starts_with(b"\x1b[31mMIDDLE_DIAGNOSTIC\x1b[0m")
    );
    let mut tty = Pty::open(&mut cli.cmd(["-c"]));
    tty.ready().await;
    tty.until("FIXTURE_LOG_SAVED").await;
    tty.send("\x0fo").await;
    tty.until("1/11").await;
    tty.send("\x1b[C\x1b[C\x1b[C\x1b[C").await;
    let page = tty.take_until("MIDDLE_DIAGNOSTIC").await;
    assert!(!String::from_utf8_lossy(&page).contains("31mMIDDLE_DIAGNOSTIC"));
    tty.send("\x1b[1;5F").await;
    tty.until("PAGER_END").await;
    tty.send("\x1b[1;5H").await;
    tty.until(&format!("{:063}", 0)).await;
    tty.send("\x1b[102;6u\x1b[200~middle_diagnostic\x1b[201~\x07")
        .await;
    tty.until("middle_diagnostic SECOND").await;
    tty.send("\x1b[<0;1;2M\x1b[<32;17;2M\x1b[<0;17;2m").await;
    let response = tty.take_until("\x07").await;
    let prefix = b"\x1b]52;c;";
    let at = response
        .windows(prefix.len())
        .position(|w| w == prefix)
        .unwrap();
    let encoded = &response[at + prefix.len()..response.len() - 1];
    assert_eq!(encoded, b"bWlkZGxlX2RpYWdub3N0aWM=");
    tty.until("copy requested").await;
    tty.send("\x1b[103;6u").await;
    tty.until("MIDDLE_DIAGNOSTIC").await;
    tty.send("\x1b[27u\x1b[27u").await;
    tty.until("History").await;
    tty.send("\x1b[102;6u").await;
    tty.until("Search:").await;
    tty.send("\x04\x1b[27u").await;
    tty.until("History").await;
    tty.send("\x1b[27u").await;
    tty.until("\x1b[?1049l").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(history.head().unwrap().rev, rev);
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
}

#[tokio::test]
async fn running_command_keeps_its_place_until_the_queued_steer_is_delivered() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("run fixture\r").await;
    let (mut conn, _) = request(&sock).await;
    let command = format!(
        "printf 'stage%s\\n' one; while [ ! -f release ]; do sleep 0.02; done; : {} check_file_suffix_marker",
        "x".repeat(200)
    );
    bash_batch(&mut conn, &[&command]).await;
    tty.until_visible("stageone").await;
    tty.send("check again\r").await;
    tty.until_visible("Steer: check again").await;
    let row = |frame: &str| frame.lines().position(|line| line.contains("Bash printf"));
    let before = row(&tty.parser.screen().contents()).unwrap();
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "check again"
    );
    tty.until_frame("steering after command", |frame| {
        assert_eq!(row(frame), Some(before), "{frame}");
        assert_eq!(frame.matches("Bash printf").count(), 1, "{frame}");
        frame.contains("› check again") && !frame.contains("Steer:")
    })
    .await;
    say(&mut conn, "verified").await;
    tty.until_idle("verified").await;
    // Even when the command's middle is omitted, its suffix remains searchable.
    tty.send("\x0f").await;
    tty.until_visible("check_file_suffix_marker").await;
    tty.send("\x1b[102;6usuffix_marker").await;
    tty.until_visible("1/1").await;
    tty.send("\x1b[27u\x1b[27u").await;
    tty.until("\x1b[?1049l").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn running_bash_output_previews_then_commits_once() {
    let Some(sock) = listen().await else { return };
    for stop in [false, true] {
        let cli = Cli::new();
        let home = save(&cli, vec![route("build", sock.local_addr().unwrap())]);
        let db = home.sessions().join("build.db");
        let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
        tty.ready().await;
        tty.send("run the build fixture\r").await;
        let (mut conn, _) = request(&sock).await;
        let command = "printf x >> effects; printf '\\033[31m%s%s\\033[0m\\n' ION_BUILD_ LIVE; \
            while [ ! -f release ]; do sleep 0.02; done; \
            printf '\\033[31m%s%s\\033[0m\\n' ION_BUILD_ FAILED >&2; exit 7";
        bash_batch(&mut conn, &[command]).await;
        let live = tty.take_until("ION_BUILD_LIVE").await;
        assert!(!String::from_utf8_lossy(&live).contains("31mION_BUILD_LIVE"));
        let history = SqliteHistory::open(&db).unwrap();
        let rev = history.head().unwrap().rev;
        let records = history.page(Seq(0), 16).unwrap();
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::ToolIntent { .. }
        ));
        assert!(!cli.path().join("release").exists());

        tty.send("\x0f").await;
        tty.until("\x1b[?1049h").await;
        tty.until("ION_BUILD_LIVE").await;
        assert_eq!(history.head().unwrap().rev, rev);

        if stop {
            tty.send("\x0f").await;
            tty.until("\x1b[?1049l").await;
            tty.send("\x1b[27u").await;
            tty.until("stopped").await;
        } else {
            fs::write(cli.path().join("release"), "").unwrap();
            let (mut conn, req) = request(&sock).await;
            let result = req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(
                result.contains("Command failed")
                    && result.contains("ION_BUILD_FAILED")
                    && !result.contains("[31m"),
                "{result}"
            );
            say(&mut conn, "FIXTURE_SETTLED").await;
            tty.until("FIXTURE_SETTLED").await;
            tty.send("\x0f").await;
            tty.until("\x1b[?1049l").await;
        }
        tty.send("/quit\r").await;
        tty.done().await;
        let entries = history.page(rev, 16).unwrap();
        let results: Vec<_> = entries
            .iter()
            .filter(|rec| matches!(rec.entry, Entry::ToolResult { .. }))
            .collect();
        let [result] = results.as_slice() else {
            panic!("expected one tool settlement: {entries:?}")
        };
        let Entry::ToolResult {
            status: ToolStatus::Error,
            artifact: Some(artifact),
            ..
        } = &result.entry
        else {
            panic!("expected a committed failed command with an artifact: {result:?}");
        };
        let bytes = history.artifact_slice(&artifact.id, 0, 4096).unwrap();
        assert!(bytes.starts_with(b"\x1b[31mION_BUILD_LIVE\x1b[0m\n"));
        assert_eq!(bytes.ends_with(b"\x1b[31mION_BUILD_FAILED\x1b[0m\n"), !stop);
        assert_eq!(
            entries.iter().any(|rec| matches!(
                rec.entry,
                Entry::TurnEnded {
                    outcome: TurnOutcome::Stopped,
                    ..
                }
            )),
            stop
        );

        let settled = history.head().unwrap().rev;
        let mut reopened = Pty::open(&mut cli.cmd(["-c"]));
        reopened.ready().await;
        reopened.send("\x0f").await;
        reopened.until("\x1b[?1049h").await;
        reopened
            .until(if stop {
                "cancelled"
            } else {
                "ION_BUILD_FAILED"
            })
            .await;
        reopened.send("\x0f").await;
        reopened.until("\x1b[?1049l").await;
        reopened.send("/quit\r").await;
        reopened.done().await;
        assert_eq!(history.head().unwrap().rev, settled);
        assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
    }
}
