use super::{
    sessions::{request, say},
    *,
};
use ion_session::SqliteHistory;

const SKILL: &str = "/skill:private-report";
const BODY: &str = "Use the private report procedure.";

fn skill(cli: &Cli, name: &str, hidden: bool, body: &str) {
    let dir = cli.user_home().join(".agents/skills").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Fixture description for {name}\ndisable-model-invocation: {hidden}\n---\n{body}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn interactive_skill_completion_expands_only_the_exact_unescaped_name() {
    const OTHER: &str = "Use the unrelated report procedure.";
    const TASK: &str = "Summarize the sample.";

    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let cwd = cli.path().join("workspace");
    fs::create_dir(&cwd).unwrap();
    skill(&cli, "other-report", false, OTHER);
    let root = cli.user_home().join(".agents/skills");
    fs::write(
        root.join("private-report.md"),
        format!(
            "---\ndescription: Manual only\n'disable-model-invocation': True # manual\n---\n{BODY}"
        ),
    )
    .unwrap();
    fs::write(
        root.join("unusable.md"),
        "---\nname: two words\ndescription: Not a command\n---\nDo not list",
    )
    .unwrap();

    let mut tty = Pty::open(cli.cmd(["--no-session", "--read-only"]).current_dir(&cwd));
    tty.ready().await;
    tty.send("/sk\t").await;
    tty.until_visible("/skill:other-report").await;
    tty.send("private-re").await;
    tty.until(SKILL).await;
    tty.until("\x1b[?2026l").await;
    tty.send("\r").await;
    tty.until("Unknown skill").await;
    tty.until("\x1b[?2026l").await;
    // Extend the rejected draft in place; a cleared or submitted draft can't produce this request.
    tty.send(&format!("p\t {TASK}\r")).await;
    let (mut conn, req) = timeout(WAIT, request(&sock)).await.unwrap();
    let msgs = req["messages"].as_array().unwrap();
    let system = msgs[0]["content"].as_str().unwrap();
    assert!(system.contains("<name>other-report</name>"), "{system}");
    assert!(!system.contains("two words"), "{system}");
    assert!(
        !system.contains("private-report") && !system.contains(BODY),
        "{system}"
    );
    let msg = msgs.last().unwrap();
    assert_eq!(msg["role"], "user");
    let text = msg["content"].as_str().unwrap();
    assert!(text.contains(BODY), "{text}");
    assert_eq!(text.lines().last(), Some(TASK), "{text}");
    for skipped in [
        "---",
        "Fixture description",
        "disable-model-invocation",
        "/skill:",
        "other-report",
    ] {
        assert!(!text.contains(skipped), "{text}");
    }
    assert!(!req.to_string().contains(OTHER), "{req}");
    say(&mut conn, "expanded request accepted").await;
    tty.until("expanded request accepted").await;

    for disabled in [false, true] {
        if disabled {
            tty = Pty::open(
                cli.cmd(["--no-session", "--read-only", "--no-skills"])
                    .current_dir(&cwd),
            );
            tty.ready().await;
            tty.send(&format!("{SKILL}\r")).await;
            tty.until("Unknown skill").await;
            tty.send("\x01/").await;
        } else {
            tty.send(&format!("/{SKILL}")).await;
        }
        // Queue the literal prompt if the previous reply is still being committed.
        tty.send("\x1b[13;3u").await;
        let (mut conn, req) = timeout(WAIT, request(&sock)).await.unwrap();
        let msg = req["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["content"], SKILL, "--no-skills: {disabled}");
        say(&mut conn, "literal request accepted").await;
        tty.until("literal request accepted").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn instruction_warnings_follow_the_loaded_workspace() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let path = cli.path().join("AGENTS.md");
    std::fs::write(&path, [0xff]).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.reply_cursor().await;
    tty.until_visible("Workspace warning").await;
    std::fs::write(&path, "Use the local test suite.").unwrap();
    tty.send("/reload\r").await;
    tty.until_frame("clean reload", |frame| {
        frame.contains("Reloaded configuration") && !frame.contains("Workspace warning")
    })
    .await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn skill_commands_and_prompt_share_the_accepted_workspace() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    skill(&cli, "later", false, "Original procedure");
    tty.send("/skill:later\r").await;
    tty.until_visible("Unknown skill").await;
    tty.send("\x15/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    skill(&cli, "later", false, "Updated procedure");
    tty.send("/skill:later\r").await;
    let (mut conn, req) = timeout(WAIT, request(&sock)).await.unwrap();
    let msgs = req["messages"].as_array().unwrap();
    assert!(
        msgs[0]["content"]
            .as_str()
            .unwrap()
            .contains("<name>later</name>")
    );
    assert!(
        msgs.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Updated procedure")
    );
    say(&mut conn, "updated skill accepted").await;
    tty.until("updated skill accepted").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

async fn literal(tty: &mut Pty, sock: &TcpListener, keys: &str, reply: &str) {
    tty.send(keys).await;
    let (mut conn, req) = request(sock).await;
    assert_literal(&req);
    say(&mut conn, reply).await;
    tty.until(reply).await;
}

fn assert_literal(req: &Value) {
    let msg = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(msg["role"], "user");
    assert_eq!(msg["content"], SKILL);
    assert!(!req.to_string().contains(BODY), "{req}");
}

#[tokio::test]
async fn queued_skill_previews_and_restores_the_editable_invocation() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    skill(&cli, "private-report", true, BODY);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("first\r").await;
    let (mut conn, _) = request(&sock).await;
    tty.send(&format!("{SKILL} weekly\x1b[13;3u")).await;
    tty.until_frame("queued skill", |frame| {
        frame.contains("Queued") && frame.contains(&format!("{SKILL} weekly"))
    })
    .await;
    // Browsing an unedited history entry doesn't add a second draft.
    tty.send("\x1b[A\x1b[1;3A").await;
    tty.until_frame("restored skill command", |frame| {
        frame.contains("Queued prompt restored") && frame.contains(&format!("{SKILL} weekly"))
    })
    .await;
    say(&mut conn, "done").await;
    tty.until_idle("done").await;
    skill(&cli, "private-report", true, "Updated procedure");
    tty.send(" edited\r").await;
    let (mut conn, req) = request(&sock).await;
    let text = req["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        text.contains("Updated procedure") && text.ends_with("weekly edited"),
        "{text}"
    );
    say(&mut conn, "finished").await;
    tty.until_idle("finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn memory_recall_rereads_the_skill_instead_of_resending_its_expansion() {
    let sock = listen().await;
    for flag in ["--no-session", "--inline"] {
        let cli = Cli::new();
        let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
        if flag == "--inline" {
            home.update_config::<_, ConfigError>(|cfg| {
                cfg.ui.input_history = false;
                Ok(())
            })
            .unwrap();
        }
        skill(&cli, "private-report", true, BODY);
        let mut tty = Pty::open(&mut cli.cmd([flag]));
        tty.ready().await;
        tty.send(&format!("{SKILL} report-task\r")).await;
        let (mut conn, req) = request(&sock).await;
        assert!(req.to_string().contains(BODY));
        say(&mut conn, "first reply").await;
        tty.until_idle("first reply").await;
        skill(&cli, "private-report", true, "Updated procedure");
        tty.send("\x12").await;
        tty.until_visible("Prompt history").await;
        let frame = tty.parser.screen().contents();
        assert!(frame.contains(&format!("› {SKILL} report-task")), "{frame}");
        tty.send("\x1b[27u\x1b[A\r").await;
        let (mut conn, req) = request(&sock).await;
        let latest = req["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(
            latest.contains("Updated procedure") && !latest.contains(BODY),
            "{latest}"
        );
        say(&mut conn, "second reply").await;
        tty.until_idle("second reply").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert!(!cli.home().join("input-history").exists());
    }
}

#[tokio::test]
async fn fresh_recall_keeps_the_invocation_not_the_expansion_or_conversation() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    skill(&cli, "private-report", true, BODY);
    let mut tty = Pty::open(&mut cli.cmd(["--inline"]));
    tty.ready().await;
    tty.send(&format!("{SKILL} report-task\r")).await;
    let (mut conn, req) = timeout(WAIT, request(&sock)).await.unwrap();
    assert!(
        req["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains(BODY)
    );
    say(&mut conn, "old reply").await;
    tty.until_idle("old reply").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--inline"]));
    tty.ready().await;
    tty.send("\x1b[A").await;
    tty.until_visible(&format!("{SKILL} report-task")).await;
    tty.send("\x03new question\r").await;
    let (mut conn, req) = timeout(WAIT, request(&sock)).await.unwrap();
    let messages = req["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "new question");
    assert!(!messages.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|s| s.contains("report-task") || s.contains("old reply"))
    }));
    say(&mut conn, "fresh reply").await;
    tty.until_idle("fresh reply").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn history_distinguishes_a_skill_from_the_same_text_sent_literally() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    skill(&cli, "private-report", true, BODY);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send(&format!("{SKILL}\r")).await;
    let (mut conn, req) = request(&sock).await;
    assert!(req.to_string().contains(BODY));
    say(&mut conn, "expanded").await;
    tty.until_idle("expanded").await;
    tty.send(&format!("/{SKILL}\r")).await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        SKILL
    );
    say(&mut conn, "literal").await;
    tty.until_idle("literal").await;
    tty.send("\x12private-report").await;
    tty.until_frame("literal and command", |frame| {
        // Both entries are already visible before the filter is applied.
        // Confirm only once the complete query and selection have painted.
        frame.lines().any(|line| line.trim() == "private-report")
            && frame.contains(&format!("› Literal · {SKILL}"))
            && frame.lines().any(|line| line.trim() == SKILL)
    })
    .await;
    tty.send("\r").await;
    tty.until_visible("Literal text").await;
    tty.confirm_draft().await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        SKILL
    );
    say(&mut conn, "recalled").await;
    tty.until_idle("recalled").await;

    // Cut a word from the literal recall and yank it into a local command.
    tty.send("\x1b[A\x05 weekly\x17\x03!!echo \x19 > result; echo FIN'ISHED'\r")
        .await;
    tty.until_visible("FINISHED").await;
    assert_eq!(
        fs::read_to_string(cli.path().join("result")).unwrap(),
        "weekly\n"
    );
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn escaped_skills_stay_literal_in_history_and_after_reopen() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    skill(&cli, "private-report", true, BODY);
    let path = cli.path().join("saved.db");
    let start = || Pty::open(cli.cmd(["--read-only", "--session"]).arg(&path));
    let mut tty = start();
    tty.ready().await;
    literal(
        &mut tty,
        &sock,
        &format!("/{SKILL}\r"),
        "first literal accepted",
    )
    .await;
    let history = SqliteHistory::open(&path).unwrap();
    settled(&history).await;
    literal(
        &mut tty,
        &sock,
        "\x1b[A\x1b[B\x1b[A\r",
        "recalled literal accepted",
    )
    .await;
    settled(&history).await;
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = start();
    tty.reply_cursor().await;
    tty.until("recalled literal accepted").await;
    literal(&mut tty, &sock, "\x1b[A\r", "reopened literal accepted").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn rejected_skill_prompt_stays_literal_when_recalled_and_retried() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let store = ion_harness::auth::AuthStore::new(home);
    store
        .save_api_key("local", "old-fixture-key".into())
        .await
        .unwrap();
    skill(&cli, "private-report", true, BODY);
    let path = cli.path().join("saved.db");
    let mut tty = Pty::open(
        cli.cmd(["--read-only", "--session"])
            .arg(&path)
            .env("VISUAL", "sh -c 'echo EDITOR_WAITING; read -r line'"),
    );
    tty.ready().await;
    tty.send("hold this turn\r").await;
    let (mut conn, headers, _) = crate::auth::request(&sock, "/v1/chat/completions").await;
    assert_eq!(headers["authorization"], "Bearer old-fixture-key");
    // Hold the terminal loop in the editor while the actor settles. Logout then
    // reaches the idle actor before the terminal can dispatch the queued prompt.
    tty.send(&format!("/{SKILL}\x1b[13;3u\x07")).await;
    tty.until("EDITOR_WAITING").await;
    say(&mut conn, "held turn settled").await;
    let history = SqliteHistory::open(&path).unwrap();
    settled(&history).await;
    let rev = history.rev().unwrap();
    tty.send("\n").await;
    tty.until("\x1b[2G\x1b[6n\x1b8").await;
    tty.send("\x1b[1;1R\x1b[1;1R\x1b[1;2R/logout local\rnewer draft")
        .await;
    tty.until("No model available").await;
    assert_eq!(history.rev().unwrap(), rev);
    assert!(store.api_key("local").unwrap().is_none());

    tty.send("\x15").await;
    super::auth::login_key(&mut tty, "local").await;
    tty.until("Saved API key for local").await;
    tty.send("\x1b[A\x1b[A\r").await;
    let (mut conn, headers, req) = crate::auth::request(&sock, "/v1/chat/completions").await;
    assert_eq!(
        headers["authorization"],
        format!("Bearer {}", super::auth::KEY)
    );
    assert_literal(&decode(&req));
    say(&mut conn, "retried literal accepted").await;
    tty.until("retried literal accepted").await;
    tty.send("/quit\r").await;
    tty.done().await;
}
