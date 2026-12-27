use super::*;
use ion_session::{Entry, JournalError, Seq, TurnOutcome};

async fn switch(tty: &mut Pty, draft: &str) {
    tty.send(&format!("{draft}\x0e")).await;
    tty.until_frame("task picker", |s| {
        s.contains("Open tasks") && s.contains("+ New task")
    })
    .await;
    tty.send("\r").await;
}

async fn resume_beta(tty: &mut Pty) {
    tty.send("/resume\r").await;
    tty.until_visible("Tab scope").await;
    tty.send("\t").await;
    tty.until_visible("Sessions · all (1/2)").await;
    tty.send("beta.db").await;
    tty.until_visible("Sessions · all (1/1)").await;
    tty.send("\r").await;
}

async fn write_late(
    sock: &TcpListener,
    conn: &mut tokio::net::TcpStream,
    name: &str,
) -> tokio::net::TcpStream {
    let args = json!({"path":"result.txt", "content":name});
    respond(conn, &[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":name,"function":{"name":"write","arguments":args.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]).await;
    let (next, req) = request(sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["tool_call_id"],
        name
    );
    next
}

#[tokio::test]
async fn two_live_workspaces_keep_drafts_and_custody_through_late_writes_and_quit() {
    timeout(WAIT * 2, two_workspaces()).await.unwrap();
}

async fn two_workspaces() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    for name in ["alpha", "beta"] {
        let cwd = cli.path().join(name);
        fs::create_dir(&cwd).unwrap();
        seeded(
            &cwd,
            &dir,
            name,
            name,
            &format!("ready-{name}"),
            SystemClock::default(),
        )
        .await;
    }
    let a = dir.join("alpha.db");
    let b = dir.join("beta.db");
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen", "--session", a.to_str().unwrap()]));
    tty.ready().await;
    tty.until_visible("ready-alpha").await;
    tty.send("build alpha\r").await;
    let (mut alpha, _) = request(&sock).await;
    resume_beta(&mut tty).await;
    tty.until_visible("ready-beta").await;
    tty.send("build beta\r").await;
    let (mut beta, req) = request(&sock).await;
    assert!(!req["messages"].to_string().contains("alpha"));
    switch(&mut tty, "beta draft").await;
    tty.until_frame("return to running alpha", |s| {
        s.contains("build alpha") && !s.contains("beta draft") && !s.contains("Open tasks")
    })
    .await;
    for db in [&a, &b] {
        assert!(matches!(
            SqliteJournal::open_existing(db),
            Err(JournalError::LeaseHeld)
        ));
        assert!(
            SqliteHistory::open(db)
                .unwrap()
                .unfinished_turn()
                .unwrap()
                .is_some()
        );
    }
    let _beta_follow_up = write_late(&sock, &mut beta, "beta").await;
    assert_eq!(
        fs::read(cli.path().join("beta/result.txt")).unwrap(),
        b"beta"
    );
    assert!(!cli.path().join("alpha/result.txt").exists());
    switch(&mut tty, "alpha draft").await;
    tty.until_frame("beta task and draft", |s| {
        s.contains("beta draft") && s.contains("result.txt") && !s.contains("alpha draft")
    })
    .await;
    let mut next = write_late(&sock, &mut alpha, "alpha").await;
    assert_eq!(
        fs::read(cli.path().join("alpha/result.txt")).unwrap(),
        b"alpha"
    );
    say(&mut next, "alpha finished while away").await;
    settled(&SqliteHistory::open(&a).unwrap()).await;
    switch(&mut tty, "").await;
    tty.until_frame("settled alpha and original draft", |s| {
        s.contains("alpha draft")
            && s.contains("alpha finished while away")
            && !s.contains("beta draft")
    })
    .await;
    tty.send(" edited\r").await;
    let (_alpha_again, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "alpha draft edited"
    );
    // A warm /resume must not reopen the writer or re-resolve its profile.
    fs::write(home.path().join("config.json"), "{").unwrap();
    resume_beta(&mut tty).await;
    tty.until_frame("same live beta", |s| {
        s.contains("beta draft") && s.contains("result.txt")
    })
    .await;
    // Both HTTP requests are still pending. Quit must stop and join both
    // actors, not just release the foreground terminal or drop the sockets.
    tty.send("\x15/quit\r").await;
    tty.done().await;
    assert_eq!(
        journal_inputs(&a),
        ["alpha", "build alpha", "alpha draft edited"]
    );
    assert_eq!(journal_inputs(&b), ["beta", "build beta"]);
    for db in [a, b] {
        let history = SqliteHistory::open(&db).unwrap();
        assert!(history.unfinished_turn().unwrap().is_none());
        let records = history.page(Seq(0), 64).unwrap();
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnded {
                outcome: TurnOutcome::Stopped,
                ..
            }
        ));
        drop(SqliteJournal::open_existing(db).unwrap());
    }
}

#[tokio::test]
async fn fullscreen_task_returns_to_the_same_prompt_line_after_a_late_answer() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--fullscreen"]));
    tty.ready().await;
    // Each line fits at the original width but wraps after the resize.
    let prompt = (0..90)
        .map(|i| format!("line-{i:02} {}\n", "word ".repeat(13)))
        .collect::<String>();
    tty.send(&format!("\x1b[200~{prompt}\x1b[201~\r")).await;
    let (mut first, _) = request(&sock).await;
    tty.until_visible("line-89").await;
    tty.send("\x1b[5~").await;
    tty.until_frame("inside the first prompt", |s| {
        s.contains("line-") && !s.contains("line-89") && !s.contains("line-00")
    })
    .await;
    let screen = tty.parser.screen().contents();
    let line = screen
        .split_whitespace()
        .find(|s| s.starts_with("line-"))
        .unwrap();
    // Same item ID in another journal: this task must still follow its tail.
    let other = prompt.replace("line-", "other-");
    tty.send(&format!("/new\r\x1b[200~{other}\x1b[201~\r"))
        .await;
    let (mut second, _) = request(&sock).await;
    say(&mut second, "second answer").await;
    tty.until_idle("second answer").await;
    assert!(!tty.parser.screen().contents().contains(line));
    let mut size = rustix::termios::tcgetwinsize(&tty.slave).unwrap();
    size.ws_col = 60;
    rustix::termios::tcsetwinsize(&tty.slave, size).unwrap();
    tty.parser.screen_mut().set_size(size.ws_row, size.ws_col);
    say(&mut first, "late answer").await;
    switch(&mut tty, "").await;
    tty.until_frame("restored prompt line", |s| {
        !s.contains("Open tasks")
            && s.split_whitespace().find(|w| w.starts_with("line-")) == Some(line)
    })
    .await;
    tty.send("\x1b[1;5F").await;
    tty.until_idle("late answer").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn parked_shell_finishes_in_the_open_picker_and_restores_its_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--fullscreen"]));
    tty.ready().await;
    tty.send("!sleep 0.1; until test -e go; do sleep 0.1; done; echo shell'_done'\r")
        .await;
    tty.until_visible("sleep 0.1").await;
    tty.send("park this\x0e").await;
    tty.until_visible("Open tasks (1/1)").await;
    tty.send("\r\x0e").await;
    tty.until_frame("parked shell", |s| {
        s.contains("Open tasks (1/2)") && s.contains("draft · running")
    })
    .await;
    fs::write(cli.path().join("go"), "").unwrap();
    tty.until_visible("draft · finished").await;
    tty.send("\r").await;
    tty.until_frame("original shell and draft", |s| {
        s.contains("shell_done") && s.contains("park this") && !s.contains("Open tasks")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn open_tasks_keeps_the_filtered_selection_when_a_parked_run_finishes() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--fullscreen"]));
    tty.ready().await;
    tty.send("review change\r").await;
    let (mut alpha, _) = request(&sock).await;
    tty.send("/new\rreview change\r").await;
    let (_beta, _) = request(&sock).await;
    tty.send("/new\rthird draft\x0e").await;
    tty.until_visible("+ New task").await;
    tty.send("review\x1b[B").await;
    tty.until_frame("second filtered task running", |s| {
        s.contains("Open tasks (2/2)") && s.matches("running").count() == 2
    })
    .await;
    let screen = tty.parser.screen().contents();
    let labels: Vec<_> = screen
        .lines()
        .filter_map(|s| {
            s.split_once(" · review change")
                .map(|(prefix, _)| prefix.trim().to_owned())
        })
        .collect();
    assert_eq!(labels.len(), 2, "{screen}");
    assert_ne!(labels[0], labels[1].trim_start_matches("› "));
    assert!(labels[1].starts_with("› "));
    say(&mut alpha, "alpha complete").await;
    tty.until_frame("same selection after background completion", |s| {
        s.contains("Open tasks (2/2)")
            && s.lines()
                .any(|l| l.contains(&labels[1]) && l.contains(" · finished"))
            && s.lines()
                .any(|l| l.contains(&labels[0]) && l.contains(" · running"))
    })
    .await;
    tty.send("\r").await;
    tty.until_idle("alpha complete").await;
    assert!(!tty.parser.screen().contents().contains("third draft"));
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn new_and_tasks_switch_memory_owners_without_sending_the_draft() {
    timeout(WAIT * 2, memory_tasks()).await.unwrap();
}

async fn memory_tasks() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--fullscreen"]));
    tty.ready().await;
    tty.send("first request\r").await;
    let (mut first, _) = request(&sock).await;
    tty.send("/new\rsecond request\r").await;
    let (mut second, req) = request(&sock).await;
    assert_eq!(conversation(&req), [("user", "second request")]);
    tty.send("/tasks\r").await;
    tty.until_frame("only the parked task and new task are destinations", |s| {
        s.contains("Open tasks (1/2)") && s.contains("running") && s.contains("+ New task")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("first task selected", |s| {
        s.contains("first request") && !s.contains("Open tasks")
    })
    .await;
    say(&mut second, "second complete").await;
    switch(&mut tty, "still editing").await;
    tty.until_idle("second complete").await;
    assert!(!tty.parser.screen().contents().contains("still editing"));
    tty.send("\x04").await;
    tty.until_visible("Other tasks open").await;
    say(&mut first, "first complete").await;
    switch(&mut tty, "").await;
    tty.until_frame("restored first memory draft", |s| {
        s.contains("still editing") && s.contains("first complete")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}
