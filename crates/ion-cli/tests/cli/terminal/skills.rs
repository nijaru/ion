use super::{
    sessions::{request, say},
    *,
};

#[tokio::test]
async fn interactive_skill_completion_expands_only_the_exact_unescaped_name() {
    const SKILL: &str = "/skill:private-report";
    const BODY: &str = "Use the private report procedure.";
    const OTHER: &str = "Use the unrelated report procedure.";
    const TASK: &str = "Summarize the sample.";

    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let cwd = cli.path().join("workspace");
    fs::create_dir(&cwd).unwrap();
    let skills = cli.user_home().join(".agents/skills");
    for (name, hidden, body) in [
        ("private-report", true, BODY),
        ("other-report", false, OTHER),
    ] {
        let dir = skills.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Fixture description for {name}\ndisable-model-invocation: {hidden}\n---\n{body}\n"),
        )
        .unwrap();
    }

    let mut tty = Pty::open(cli.cmd(["--no-session", "--read-only"]).current_dir(&cwd));
    tty.ready().await;
    tty.send("/skill:private-re").await;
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
