use ion_session::{Entry, Seq, SqliteHistory, ToolStatus, TurnOutcome};

use super::{
    sessions::{request, say},
    *,
};

#[tokio::test]
async fn program_status_tracks_the_task_not_individual_tool_rounds() {
    async fn expect(tty: &mut Pty, body: &str) {
        tty.until("\x1b]7501;").await;
        assert_eq!(
            tty.take_until("\x1b\\").await,
            format!("state={body}\x1b\\").as_bytes()
        );
    }

    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen", "--tools", "+ask"]));
    tty.reply_cursor().await;
    expect(&mut tty, "idle:app=ion").await;
    tty.send("private prompt\r").await;
    expect(&mut tty, "working:app=ion").await;
    let (mut first, _) = request(&sock).await;
    super::agents::calls(
        &mut first,
        &[("question", "ask", json!({"text":"private question"}))],
    )
    .await;
    expect(&mut tty, "blocked:kind=question:app=ion").await;
    tty.send("\x1br").await;
    tty.until_visible("Send reply").await;
    tty.send("private response\r").await;
    expect(&mut tty, "working:app=ion").await;
    let (mut second, _) = request(&sock).await;
    say(&mut second, "private answer").await;
    expect(&mut tty, "done:app=ion").await;
    tty.send("/new\r").await;
    expect(&mut tty, "idle:app=ion").await;
    tty.send("another prompt\r").await;
    expect(&mut tty, "working:app=ion").await;
    let (_pending, _) = request(&sock).await;
    tty.send("\x1b[27u").await;
    expect(&mut tty, "idle:app=ion").await;
    tty.send("/quit\r").await;
    expect(&mut tty, "clear").await;
    tty.done().await;
}

fn tool_statuses(history: &SqliteHistory) -> Vec<ToolStatus> {
    history
        .page(Seq(0), 64)
        .unwrap()
        .into_iter()
        .filter_map(|r| match r.entry {
            Entry::ToolResult { status, .. } => Some(status),
            _ => None,
        })
        .collect()
}

async fn bash_batch(conn: &mut tokio::net::TcpStream, commands: &[&str]) {
    bash_batch_with_reasoning(conn, commands, "").await;
}

async fn bash_batch_with_reasoning(
    conn: &mut tokio::net::TcpStream,
    commands: &[&str],
    reasoning: &str,
) {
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
            json!({"choices":[{"index":0,"delta":{"reasoning_content":reasoning,"tool_calls":calls}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ],
    )
    .await;
}

#[tokio::test]
async fn folded_paste_edits_and_submits_the_original_text() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    let log = "run #1: 界\n".repeat(80);
    tty.send(&format!("Explain this: \x1b[200~{log}\x1b[201~"))
        .await;
    tty.until_visible("Explain this: [Paste · 80 lines]").await;
    tty.send("\x7fremoved").await;
    tty.until_visible("Explain this: removed").await;
    tty.send("\x1b[45;5u\x1b[45;5u").await;
    tty.until_visible("Explain this: [Paste · 80 lines]").await;
    tty.send("\x17").await;
    tty.until_frame("cut only the folded paste", |frame| {
        frame.contains("Explain this:") && !frame.contains("[Paste")
    })
    .await;
    tty.send("\x19").await;
    tty.until_visible("Explain this: [Paste · 80 lines]").await;
    tty.send("briefly\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        format!("Explain this: {log}briefly")
    );
    say(&mut conn, "verified").await;
    tty.until_idle("verified").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn scoped_completion_and_grep_share_workspace_exclusions() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    fs::create_dir(cli.path().join("src")).unwrap();
    fs::write(cli.path().join(".ignore"), "/src/fixture-local.rs\n").unwrap();
    for name in ["fixture-local.rs", "fixture-public.rs"] {
        fs::write(cli.path().join("src").join(name), "needle").unwrap();
    }
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+grep"]));
    tty.ready().await;
    tty.send("inspect @src/fixture").await;
    tty.until_visible("fixture-public.rs").await;
    let frame = tty.parser.screen().contents();
    assert!(!frame.contains("fixture-local.rs"), "{frame}");
    tty.send("\tplease\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "inspect src/fixture-public.rs please"
    );
    let args = json!({"path":"src","pattern":"needle"});
    respond(&mut conn, &[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"search","function":{"name":"grep","arguments":args.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]).await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "fixture-public.rs:1:needle"
    );
    say(&mut conn, "Search finished").await;
    tty.until_idle("Search finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn incomplete_search_survives_grouping_and_disclosure() {
    for mode in ["--inline", "--fullscreen"] {
        let sock = listen().await;
        let cli = Cli::new();
        save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        fs::create_dir_all(cli.path().join("src/blocked/.ignore")).unwrap();
        fs::write(cli.path().join("src/blocked/hidden.rs"), "needle").unwrap();
        fs::write(cli.path().join("src/public.rs"), "needle").unwrap();
        let mut tty = Pty::sized(
            &mut cli.cmd([mode, "--no-session", "--tools", "+grep,+find"]),
            None,
            72,
            14,
        );
        tty.ready().await;
        tty.send("inspect files\r").await;
        let (mut conn, _) = request(&sock).await;
        tty.send("draft buffer").await;
        let calls = [
            json!({"index":0,"id":"other","function":{"name":"find","arguments":json!({"path":"src/public.rs","pattern":"*.rs"}).to_string()}}),
            json!({"index":1,"id":"search","function":{"name":"grep","arguments":json!({"path":"src","pattern":"needle"}).to_string()}}),
        ];
        respond(
            &mut conn,
            &[
                json!({"choices":[{"index":0,"delta":{"tool_calls":calls}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ],
        )
        .await;
        let (mut conn, req) = request(&sock).await;
        let messages = req["messages"].as_array().unwrap();
        let result = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(
            result.starts_with("public.rs:1:needle\n[Search incomplete"),
            "{result}"
        );
        assert!(!result.contains("hidden") && !result.contains("next_offset"));
        say(&mut conn, "done").await;
        tty.until_idle("done").await;
        let collapsed = |s: &str| {
            s.contains("1 incomplete")
                && s.contains("Grep needle in src · incomplete")
                && s.contains("draft buffer")
        };
        let frame = tty.parser.screen().contents();
        assert!(collapsed(&frame), "{frame}");
        tty.send("\x0f").await;
        tty.until_visible("Search incomplete").await;
        tty.send("\x0f").await;
        tty.until_frame("restored search warning", collapsed).await;
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn grep_shows_the_full_diagnostic_inside_a_generated_line() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let hit = format!("error: {} at src/main.rs:42", "x".repeat(440));
    fs::write(
        cli.path().join("build.log"),
        format!("{}[{hit}] extra", "a".repeat(900)),
    )
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+grep"]));
    tty.ready().await;
    tty.send("find the build error\r").await;
    let (mut conn, _) = request(&sock).await;
    let args = json!({"path":"build.log","pattern":"error: [^\\]]+"});
    respond(&mut conn, &[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"search","function":{"name":"grep","arguments":args.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]).await;
    let (mut conn, req) = request(&sock).await;
    let result = req["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(result.contains(&hit), "{result}");
    say(&mut conn, "Located the error").await;
    tty.until_idle("Located the error").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn completion_survives_a_tool_result_and_find_without_submitting_the_draft() {
    for mode in ["--inline", "--fullscreen"] {
        let sock = listen().await;
        let cli = Cli::new();
        save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        fs::write(cli.path().join("unique_fixture.rs"), "").unwrap();
        let mut tty = Pty::open(&mut cli.cmd([mode, "--no-session"]));
        tty.ready().await;
        tty.send("run fixture\r").await;
        let (mut conn, _) = request(&sock).await;
        bash_batch(
            &mut conn,
            &["while [ ! -f release ]; do sleep 0.02; done; echo settled"],
        )
        .await;
        tty.until_visible("Bash while").await;
        let log = "example 界\n".repeat(12);
        tty.send(&format!("inspect \x1b[200~{log}\x1b[201~ @unique_f"))
            .await;
        tty.until_visible("unique_fixture.rs").await;
        fs::write(cli.path().join("release"), "").unwrap();
        let (mut conn, _) = request(&sock).await;
        say(&mut conn, "tool finished").await;
        tty.until_idle("tool finished").await;
        tty.send("\x1b[102;6utool finished").await;
        tty.until_visible("1/1").await;
        tty.send("\x1b[27u").await;
        tty.until_frame("returned to parked completion", |s| {
            s.contains("[Paste · 12 lines] @unique_f") && s.contains("unique_fixture.rs")
        })
        .await;
        tty.send("\t").await;
        tty.until_visible("[Paste · 12 lines] unique_fixture.rs")
            .await;
        tty.send("please\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            format!("inspect {log} unique_fixture.rs please")
        );
        say(&mut conn, "verified").await;
        tty.until_idle("verified").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn fullscreen_scroll_stays_on_a_live_command_through_disclosure_and_result() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::sized(&mut cli.cmd(["--fullscreen", "--no-session"]), None, 100, 7);
    tty.ready().await;
    tty.send("run\r").await;
    let (mut first, _) = request(&sock).await;
    bash_batch(
        &mut first,
        &["echo one; echo two; echo three; while [ ! -f release ]; do sleep 0.02; done"],
    )
    .await;
    tty.until_frame("live tail", |s| s.contains("│ three"))
        .await;
    tty.send("\x1b[5~").await;
    tty.until_frame("scrolled to live title", |s| {
        s.lines().next().is_some_and(|l| l.contains("Bash echo"))
    })
    .await;
    tty.send("\x0f").await;
    tty.until_frame("expanded without following", |s| {
        s.contains("Tool output expanded")
            && s.lines().next().is_some_and(|l| l.contains("Bash echo"))
    })
    .await;
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut last, _) = request(&sock).await;
    say(&mut last, "finished").await;
    tty.until_frame("anchored result", |s| {
        s.contains("Bash echo") && !Pty::active_rule(s) && !s.contains("Finishing…")
    })
    .await;
    tty.send("\x1b[1;5F").await;
    tty.until_idle("finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn short_screen_keeps_the_live_target_and_failure_count() {
    for mode in ["--inline", "--fullscreen"] {
        let sock = listen().await;
        let cli = Cli::new();
        save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        let mut tty = Pty::sized(&mut cli.cmd([mode, "--no-session"]), None, 48, 9);
        tty.ready().await;
        tty.send("run checks\r").await;
        let (mut first, _) = request(&sock).await;
        bash_batch(
            &mut first,
            &[
                "false first",
                "echo early; echo middle; echo latest; while [ ! -f release ]; do sleep 0.02; done",
            ],
        )
        .await;
        let batch = |s: &str| {
            s.contains("2 commands · 1 failed")
                && s.contains("├ Bash false first · error")
                && s.contains("└ Bash echo early")
        };
        tty.until_frame("running command after failure", batch)
            .await;
        // The tail doesn't fit alongside both branches. Inspect it, then
        // confirm that collapsing with output present keeps the failure.
        tty.send("\x0f").await;
        tty.until_frame("latest command output", |s| {
            s.lines().any(|line| line.trim_end().ends_with("│ latest"))
        })
        .await;
        // Typing clears the transient disclosure status, restoring the
        // same live row budget as before expanding.
        tty.send("\x0fparked").await;
        tty.until_frame("both branches after live output", |s| {
            batch(s) && s.contains("parked")
        })
        .await;
        fs::write(cli.path().join("release"), "").unwrap();
        let (mut last, _) = request(&sock).await;
        say(&mut last, "done").await;
        tty.until_idle("done").await;
        assert!(tty.parser.screen().contents().contains("parked"));
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn command_group_keeps_its_heading_and_positions_through_failure() {
    for mode in ["--inline", "--fullscreen"] {
        let sock = listen().await;
        let cli = Cli::new();
        save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        let mut tty = Pty::open(&mut cli.cmd([mode, "--no-session"]));
        tty.ready().await;
        tty.send("test commands\r").await;
        let (mut first, _) = request(&sock).await;
        bash_batch_with_reasoning(
            &mut first,
            &[
                "echo alpha; while [ ! -f go ]; do sleep 0.02; done",
                "echo beta; while [ ! -f finish ]; do sleep 0.02; done; false",
                "true gamma",
            ],
            "check all three commands",
        )
        .await;
        tty.until_visible("│   alpha").await;
        let position = |screen: &str, needle: &str| {
            assert_eq!(
                screen.matches(needle).count(),
                1,
                "{mode} {needle}: {screen}"
            );
            screen.lines().position(|l| l.contains(needle)).unwrap()
        };
        let screen = tty.parser.screen().contents();
        let head = position(&screen, "• 3 commands");
        assert_eq!(position(&screen, "├ Bash echo alpha"), head + 1);
        assert!(!screen.contains("gamma"));
        fs::write(cli.path().join("go"), "").unwrap();
        tty.until_visible("│   beta").await;
        let screen = tty.parser.screen().contents();
        assert_eq!(position(&screen, "• 3 commands"), head);
        assert_eq!(position(&screen, "├ Bash echo alpha"), head + 1);
        let beta = position(&screen, "├ Bash echo beta");
        assert!(!screen.contains("│   alpha"), "{screen}");
        // Expanding while the second call runs should reveal the first
        // result, not duplicate the live label or leave a stale group.
        tty.send("\x0f").await;
        tty.until_frame("individual commands and their output", |frame| {
            !frame.contains("3 commands")
                && frame.matches("Bash echo alpha").count() == 1
                && frame.matches("Bash echo beta").count() == 1
                && frame.contains("│ alpha")
                && frame.contains("│ beta")
        })
        .await;
        assert_eq!(
            tty.parser.screen().alternate_screen(),
            mode == "--fullscreen"
        );
        for shown in [true, false] {
            tty.send("\x14").await;
            tty.until_frame(
                "toggle reasoning without collapsing tool results",
                |frame| {
                    frame.contains("check all three commands") == shown
                        && frame.contains("Thinking…") != shown
                        && frame.matches("│ alpha").count() == 1
                        && frame.matches("│ beta").count() == 1
                },
            )
            .await;
            assert_eq!(
                tty.parser.screen().alternate_screen(),
                mode == "--fullscreen"
            );
        }
        tty.send("\x0f").await;
        tty.until_frame("group restored with only active output", |frame| {
            frame.matches("• 3 commands").count() == 1
                && frame.matches("├ Bash echo alpha").count() == 1
                && frame.matches("├ Bash echo beta").count() == 1
                && !frame.contains("│   alpha")
                && frame.contains("│   beta")
        })
        .await;
        fs::write(cli.path().join("finish"), "").unwrap();
        let (mut last, _) = request(&sock).await;
        tty.until_visible("└ Bash true gamma").await;
        let screen = tty.parser.screen().contents();
        assert_eq!(position(&screen, "• 3 commands · 1 failed"), head);
        assert_eq!(position(&screen, "├ Bash echo beta"), beta);
        say(&mut last, "verified").await;
        tty.until_idle("verified").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn batch_boundaries_survive_the_next_request_and_fullscreen_reopen() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let db = home.sessions().join("batch.db");
    let db = db.to_str().unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--inline", "--session", db]));
    tty.ready().await;
    tty.send("check the commands\r").await;
    let (mut first, _) = request(&sock).await;
    bash_batch(&mut first, &["true alpha", "false beta"]).await;
    let (mut second, _) = request(&sock).await;
    tty.until_visible("2 commands · 1 failed").await;
    bash_batch(
        &mut second,
        &["true gamma; while [ ! -f release ]; do sleep 0.02; done"],
    )
    .await;
    tty.until_visible("• Bash true gamma").await;
    let position = |screen: &str| {
        screen
            .lines()
            .position(|line| line.contains("Bash true gamma"))
    };
    let running = position(&tty.parser.screen().contents()).unwrap();
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut last, _) = request(&sock).await;
    let check = |screen: String| {
        for text in [
            "2 commands · 1 failed",
            "Bash true alpha",
            "Bash false beta",
            "• Bash true gamma",
        ] {
            assert_eq!(screen.matches(text).count(), 1, "{text}: {screen}");
        }
        assert!(!screen.contains("3 commands"), "{screen}");
        let gamma = position(&screen).unwrap();
        let lines: Vec<_> = screen.lines().collect();
        assert!(lines[gamma - 1].contains("Command failed"), "{screen}");
        assert!(lines[gamma - 2].contains("Bash false beta"), "{screen}");
    };
    check(tty.parser.screen().contents());
    say(&mut last, "checked all steps").await;
    tty.until_idle("checked all steps").await;
    assert_eq!(position(&tty.parser.screen().contents()), Some(running));
    check(tty.parser.screen().contents());
    for grouped in [false, true] {
        tty.send("/settings\rgroup").await;
        tty.until_visible("› Group tool calls").await;
        tty.send("\r\x03").await;
        tty.until_frame("redraw the two completed batches", |frame| {
            !frame.contains("Group tool calls")
                && frame.contains("checked all steps")
                && frame.contains("2 commands · 1 failed") == grouped
                && frame.contains("• Bash true alpha") != grouped
        })
        .await;
        let frame = tty.parser.screen().contents();
        for text in [
            "check the commands",
            "Bash true alpha",
            "Bash false beta",
            "Bash true gamma",
            "checked all steps",
        ] {
            assert_eq!(frame.matches(text).count(), 1, "{frame}");
        }
    }
    tty.send("/quit\r").await;
    tty.done().await;

    let mut reopened = Pty::open(&mut cli.cmd(["--fullscreen", "--session", db]));
    reopened.until_visible("checked all steps").await;
    check(reopened.parser.screen().contents());
    reopened.send("/quit\r").await;
    reopened.done().await;
}

#[tokio::test]
async fn regrouping_visible_tools_keeps_the_whole_batch_and_answer_in_frame() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::sized(&mut cli.cmd(["--inline", "--no-session"]), None, 80, 48);
    tty.ready().await;
    tty.send("check the batch\r").await;
    let (mut first, _) = request(&sock).await;
    let names: Vec<_> = (0..12).map(|i| format!("true step-{i:02}")).collect();
    bash_batch(
        &mut first,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
    let (mut last, _) = request(&sock).await;
    say(&mut last, "batch complete").await;
    tty.until_idle("batch complete").await;
    for prefix in ["•", "├"] {
        tty.send("/settings\rgroup").await;
        tty.until_visible("› Group tool calls").await;
        tty.send("\r").await;
        // Inspect the first synchronized frame with the new presentation,
        // not just the eventual result after more publication ticks.
        tty.until_visible(&format!("{prefix} Bash true step-00"))
            .await;
        let frame = tty.parser.screen().contents();
        assert!(frame.contains("batch complete"), "{frame}");
        for name in &names {
            assert_eq!(frame.matches(name).count(), 1, "{frame}");
        }
        tty.send("\x03").await;
        tty.until_frame("close settings", |frame| {
            !frame.contains("Group tool calls")
        })
        .await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn inline_tool_disclosure_is_reversible_even_after_a_long_reply() {
    for long_reply in [false, true] {
        let sock = listen().await;
        let cli = Cli::new();
        save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        let mut tty = Pty::open(&mut cli.cmd(["--inline", "--no-session"]));
        tty.parser = vt100::Parser::new(30, 100, 500);
        tty.ready().await;
        tty.send("inspect both\r").await;
        let (mut first, _) = request(&sock).await;
        bash_batch(&mut first, &["echo earlier", "seq 101 145", "seq 201 245"]).await;
        let (mut last, _) = request(&sock).await;
        tty.until_visible("• 3 commands").await;
        let body = if long_reply {
            // Soft breaks are spaces. Force 60 physical rows at 100 columns.
            "answer line\n".repeat(500)
        } else {
            String::new()
        };
        let [answer, stop] = done(&format!("{body}answer complete"));
        respond(&mut last, &[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"checking evidence\n".repeat(48)}}]}),
            answer,
            stop,
        ]).await;
        tty.until_idle("answer complete").await;
        assert_eq!(
            tty.parser.screen().contents().contains("3 commands"),
            !long_reply
        );
        tty.send("kept draft").await;
        for _ in 0..3 {
            tty.send("\x0f").await;
            tty.until_frame("latest tool label and tail above the draft", |s| {
                s.matches("Bash seq 201 245").count() == 1
                    && s.matches("│ 245").count() == 1
                    && s.contains("rows hidden · F10 fullscreen")
                    && s.contains("Preview · Bash") == long_reply
                    && s.contains("kept draft")
                    && !s.contains("3 commands")
            })
            .await;
            assert!(!tty.parser.screen().alternate_screen());
            if long_reply {
                let frame = tty.parser.screen().contents();
                assert!(frame.contains("Earlier results hidden"), "{frame}");
                let (first, second) = frame.split_once("Preview · Bash seq 201 245").unwrap();
                assert!(first.contains("Preview · Bash seq 101 145"), "{frame}");
                assert!(
                    first.contains("│ 145") && second.contains("│ 245"),
                    "{frame}"
                );
            } else {
                for shown in [true, false] {
                    tty.send("\x14").await;
                    tty.until_frame("reasoning leaves evidence and reply intact", |s| {
                        s.contains("checking evidence") == shown
                            && s.contains("Thinking…") != shown
                            && s.contains("│ 245")
                            && s.contains("answer complete")
                    })
                    .await;
                }
            }
            tty.send("\x0f").await;
            tty.until_frame("compact transcript restored", |s| {
                s.contains("Tool output collapsed")
                    && !s.contains("│ 245")
                    && s.matches("answer complete").count() == 1
                    && s.contains("kept draft")
                    && s.contains("3 commands") == !long_reply
            })
            .await;
            assert!(!tty.parser.screen().alternate_screen());
        }
        // Count each physical row once, including rows above the viewport.
        tty.parser.screen_mut().set_scrollback(500);
        let mut history = String::new();
        for offset in (1..=tty.parser.screen().scrollback()).rev() {
            tty.parser.screen_mut().set_scrollback(offset);
            history.push_str(&tty.parser.screen().rows(0, 100).next().unwrap());
            history.push('\n');
        }
        tty.parser.screen_mut().set_scrollback(0);
        history.push_str(&tty.parser.screen().contents());
        for label in [
            "• 3 commands",
            "├ Bash echo earlier",
            "├ Bash seq 101 145",
            "└ Bash seq 201 245",
            "answer complete",
        ] {
            assert_eq!(history.matches(label).count(), 1, "{history}");
        }
        assert!(
            !history.contains("│ 2")
                && !history.contains("│ 1")
                && !history.contains("rows hidden")
                && !history.contains("Earlier results hidden")
                && !history.contains("checking evidence"),
            "{history}"
        );
        if long_reply {
            tty.send("\x0f").await;
            tty.until_visible("Preview · Bash").await;
            for jump in ["\x1b[1;5A", "\x1b[1;5H"] {
                tty.send(jump).await;
                tty.until_visible("History · Esc back").await;
                assert!(tty.parser.screen().alternate_screen());
                if jump == "\x1b[1;5H" {
                    assert!(tty.parser.screen().contents().contains("inspect both"));
                }
                tty.send("\x1b[27u").await;
                tty.until_frame("return to expanded draft", |frame| {
                    frame.contains("Preview · Bash") && frame.contains("kept draft")
                })
                .await;
                assert!(!tty.parser.screen().alternate_screen());
            }
            tty.send("\x15unrelated question\r").await;
            let (mut next, _) = request(&sock).await;
            tty.until_visible("unrelated question").await;
            let frame = tty.parser.screen().contents();
            assert!(!frame.contains("Preview · Bash"), "{frame}");
            say(&mut next, "unrelated answer").await;
            tty.until_idle("unrelated answer").await;
            assert!(!tty.parser.screen().contents().contains("Preview · Bash"));
        }
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn long_tool_runs_publish_before_the_reply_without_repeating_rows() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--inline", "--no-session"]));
    tty.ready().await;
    tty.send("check the steps\r").await;
    for n in 1..=8 {
        let (mut conn, _) = request(&sock).await;
        bash_batch(&mut conn, &[&format!("true step-{n}")]).await;
    }
    let (mut conn, _) = request(&sock).await;
    tty.until_frame("all eight steps before the reply", |screen| {
        (1..=8).all(|n| screen.contains(&format!("Bash true step-{n}")))
    })
    .await;
    say(&mut conn, "steps complete").await;
    tty.until_idle("steps complete").await;
    let screen = tty.parser.screen().contents();
    for n in 1..=8 {
        assert_eq!(
            screen.matches(&format!("Bash true step-{n}")).count(),
            1,
            "{screen}"
        );
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

fn managed_bash(args: Value) -> [Value; 2] {
    [
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"shell","function":{"name":"bash","arguments":args.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]
}

#[tokio::test]
async fn jobs_stop_one_reader_and_send_a_line_only_to_the_other() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let args = ["--session", "jobs.db", "--fullscreen"];
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("start two readers\r").await;
    let (mut conn, _) = request(&sock).await;
    let mut ids = Vec::new();
    for file in ["alpha", "beta"] {
        let command =
            format!("echo waiting-{file}; read x && echo \"$x\" >> {file} && echo RECEI'VED'");
        respond(
            &mut conn,
            &managed_bash(json!({"command":command,"yield_ms":0,"timeout_secs":30})),
        )
        .await;
        let req;
        (conn, req) = request(&sock).await;
        let result = req["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        ids.push(
            result
                .lines()
                .next()
                .unwrap()
                .strip_prefix("Running: command_id=")
                .unwrap()
                .to_owned(),
        );
    }
    // The command list snapshots history at open. The next model request
    // can arrive before the terminal has painted either launch receipt.
    tty.until_frame("both launches recorded", |s| {
        s.matches("· yielded").count() == 2
    })
    .await;
    // A targeted stop is usable even while the model is thinking.
    tty.send("/commands\r").await;
    tty.until_frame("live commands before recorded launches", |frame| {
        frame.contains("Commands (1/4)")
            && frame.contains("Enter manage")
            && frame.contains("running · echo waiting-alpha")
            && frame.contains("yielded")
    })
    .await;
    tty.send("beta\r").await;
    tty.until_frame("live job controls", |frame| {
        frame.contains(&ids[1][ids[1].len() - 6..])
            && frame.contains("Request stop")
            && !frame.contains("› Request stop")
            && frame.contains("waiting-beta")
    })
    .await;
    // Enter on the disabled input row must not default to a destructive stop.
    tty.send("\r\x1b[F").await;
    tty.until_visible("› Request stop").await;
    tty.send("\r").await;
    tty.until_visible("Command stop requested").await;
    say(&mut conn, "Both launched").await;
    tty.until_idle("Both launched").await;
    tty.send("\x1be").await;
    tty.until_visible("awaiting collection").await;
    tty.send("beta\r").await;
    tty.until_visible("Collect result locally").await;
    tty.send("\r").await;
    let history = SqliteHistory::open(cli.path().join("jobs.db")).unwrap();
    super::shell::ended(&history, 2).await;
    // Alt+E over a draft; sending stdin must leave that draft intact.
    tty.send("verify\x1be").await;
    tty.until_frame("remaining reader selected", |frame| {
        frame.contains("Enter manage") && !frame.contains("awaiting collection")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("live job controls", |frame| {
        frame.contains(&ids[0][ids[0].len() - 6..])
            && frame.contains("Send a line of input")
            && frame.contains("Enter compose")
            && frame.contains("waiting-alpha")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("targeted input", |frame| {
        frame.contains("alpha") && frame.contains("Enter send") && frame.contains("not for secrets")
    })
    .await;
    tty.send("/quit\x1b[200~first\nsecond\x1b[201~\r").await;
    tty.until_visible("Enter one line").await;
    // An empty clipboard isn't a correction. Enter must not send the old prefix.
    tty.send("\x1b[200~\x1b[201~\r local-value\r\r").await;
    tty.until_idle("RECEIVED").await;
    super::shell::ended(&history, 3).await;
    assert_eq!(
        fs::read(cli.path().join("alpha")).unwrap(),
        b"/quit local-value\n"
    );
    assert!(!cli.path().join("beta").exists());
    tty.send("\x12local-value").await;
    tty.until_visible("No matches").await;
    tty.send("\x03\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "verify"
    );
    assert!(!req["messages"].to_string().contains("local-value"));
    say(&mut conn, "Checked").await;
    tty.until_idle("Checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    // The composer is usable before replay reaches the last saved answer.
    tty.until_idle("Checked").await;
    tty.send("/commands\r").await;
    tty.until_frame("only receipts after reopen", |frame| {
        frame.contains("Command history")
            && frame.contains("yielded")
            && frame.contains("Enter inspect")
            && !frame.contains("Enter manage")
    })
    .await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn compacted_readers_can_be_identified_and_collected_in_reverse_order() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let args = ["--session", "reader.db"];
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("start two readers and run checks\r").await;
    let (mut conn, _) = request(&sock).await;
    let mut ids = Vec::new();
    for file in ["alpha", "beta"] {
        let command = format!("set -e\nprintf x >> launches\nread x && echo \"$x\" > {file}");
        respond(
            &mut conn,
            &managed_bash(json!({"command":command,"yield_ms":0,"timeout_secs":30})),
        )
        .await;
        let req;
        (conn, req) = request(&sock).await;
        let view = req["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        ids.push(
            view.lines()
                .next()
                .unwrap()
                .strip_prefix("Running: command_id=")
                .unwrap()
                .to_owned(),
        );
    }
    bash_batch(&mut conn, &["true"; 6]).await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Checks complete").await;
    tty.until_idle("Checks complete").await;
    tty.send("/compact\r").await;
    let (pending, _) = request(&sock).await;
    tty.until_visible("Esc cancels").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Compaction cancelled").await;
    drop(pending);
    tty.send("/compact\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Six checks passed.").await;
    tty.until_visible("Context compacted").await;
    tty.send("send mars to beta and venus to alpha\r").await;
    let (mut conn, mut req) = request(&sock).await;
    for (i, input) in [(1, "mars\n"), (0, "venus\n")] {
        let note = req["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let file = ["alpha", "beta"][i];
        let id = note
            .lines()
            .find(|line| line.contains(file))
            .and_then(|line| line.split_once(": "))
            .unwrap()
            .0;
        assert_eq!(id, ids[i], "{note}");
        assert_eq!(note.contains(&ids[1]), i == 1, "{note}");
        respond(
            &mut conn,
            &managed_bash(json!({"command_id":id,"stdin":input,"yield_ms":3000})),
        )
        .await;
        (conn, req) = request(&sock).await;
        assert!(req["messages"].to_string().contains("exited successfully"));
    }
    assert!(!req["messages"].to_string().contains("Uncollected bash"));
    assert_eq!(fs::read(cli.path().join("launches")).unwrap(), b"xx");
    assert_eq!(fs::read(cli.path().join("alpha")).unwrap(), b"venus\n");
    assert_eq!(fs::read(cli.path().join("beta")).unwrap(), b"mars\n");
    say(&mut conn, "Reader finished").await;
    tty.until_idle("Reader finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn model_can_yield_and_finish_a_command_on_the_next_turn() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "managed.db"]));
    tty.ready().await;
    tty.send("start a reader\r").await;
    let (mut conn, _) = request(&sock).await;
    respond(
        &mut conn,
        &managed_bash(
            json!({"command":"set -e\nread x; echo reply-$x","yield_ms":0,"timeout_secs":20}),
        ),
    )
    .await;
    let (mut conn, req) = request(&sock).await;
    let last = |req: &Value| {
        req["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let view = last(&req);
    let id = view
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Running: command_id=")
        .unwrap();
    say(&mut conn, "Reader ready").await;
    tty.until_idle("Reader ready").await;
    let frame = tty.parser.screen().contents();
    assert!(frame.contains("read x"), "{frame}");
    // An idle model can still own a live process. Switching must not kill
    // the reader or throw away the handle needed to collect its output.
    tty.send("/new\r").await;
    tty.until_visible("Collect outstanding commands in /commands")
        .await;
    tty.send("send the value\r").await;
    let (mut conn, _) = request(&sock).await;
    respond(
        &mut conn,
        &managed_bash(json!({"command_id":id,"stdin":"mars\n","yield_ms":3000})),
    )
    .await;
    let (mut conn, req) = request(&sock).await;
    let result = last(&req);
    assert!(
        result.contains("exited successfully") && result.contains("reply-mars"),
        "{result}"
    );
    say(&mut conn, "Reader finished").await;
    tty.until_idle("Reader finished").await;
    // The launch receipt is not an exit verdict, even after the later
    // collection succeeds and both calls are folded into one checkpoint.
    let history = SqliteHistory::open(cli.path().join("managed.db")).unwrap();
    let records = history.page(Seq(0), 100).unwrap();
    let cfg = ion_session::ContextConfig {
        max_input_bytes: 8192,
        reply_reserve_bytes: 1024,
        keep_recent_turns: 0,
    };
    let plan = ion_session::prepare_compaction_prefix(&records, &cfg, None).unwrap();
    let receipts: Vec<_> = plan
        .recent
        .iter()
        .map(|n| (n.target.as_str(), n.status))
        .collect();
    assert_eq!(
        receipts,
        [
            ("set -e\nread x; echo reply-$x", ToolStatus::Yielded),
            (id, ToolStatus::Ok)
        ]
    );
    tty.send("\x1be").await;
    tty.until_frame("command receipts", |frame| {
        frame.contains("yielded")
            && frame.contains("read x")
            && frame.contains("ok")
            && frame.contains(&id[..8])
    })
    .await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn prompt_search_recalls_for_editing_then_returns_to_the_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "recall.db"]));
    tty.ready().await;
    tty.send("check parser\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "checked").await;
    tty.until_idle("checked").await;
    tty.send("parked draft\x12parser").await;
    tty.until_frame("prompt picker", |frame| {
        frame.contains("Prompt history") && frame.contains("Enter recall")
    })
    .await;
    tty.send("\r\x03").await;
    tty.until_visible("Draft cleared").await;
    tty.send("\x12parser").await;
    tty.until_visible("Prompt history").await;
    tty.send("\r again\x1b[B").await;
    tty.until_visible("check parser again").await;
    tty.send("\x12").await;
    tty.until_frame("edited recall stays in the composer", |frame| {
        frame.contains("Send or undo the edited recall") && !frame.contains("Prompt history")
    })
    .await;
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "check parser again"
    );
    say(&mut conn, "rechecked").await;
    // Both can arrive in the last frame; don't require another repaint.
    tty.until_frame("reply and restored draft", |frame| {
        frame.contains("rechecked") && frame.contains("parked draft")
    })
    .await;
    tty.send("\x12parser").await;
    tty.until_visible("Enter recall").await;
    tty.send("\r").await;
    tty.until_frame("recalled prompt ready to send", |frame| {
        !frame.contains("Prompt history") && frame.lines().any(|s| s.trim() == "check parser again")
    })
    .await;
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "check parser again"
    );
    say(&mut conn, "confirmed").await;
    tty.until_idle("confirmed").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn queue_recall_and_branch_refresh_follow_the_turn() {
    let sock = listen().await;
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
    tty.until_frame("queued preview", |frame| {
        frame.contains("Alt+↑ restore unsent") && frame.contains("Follow-up: next task")
    })
    .await;
    tty.send("\x1b[1;3A").await;
    tty.until("Queued prompt restored").await;
    std::fs::write(head, "ref: refs/heads/topic2\n").unwrap();
    say(&mut conn, "finished").await;
    tty.until("topic2").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn terminal_shutdown_joins_the_running_command_and_skips_the_rest() {
    use rustix::{
        io::Errno,
        process::{Pid, Signal, kill_process, test_kill_process},
    };
    for disconnect in [false, true] {
        let sock = listen().await;
        let cli = Cli::new();
        let home = save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        let path = home.sessions().join("shutdown.db");
        let mut tty = Pty::open(&mut cli.cmd(["--session", path.to_str().unwrap()]));
        tty.ready().await;
        tty.send("run checks\r").await;
        let (mut conn, _) = request(&sock).await;
        bash_batch(
            &mut conn,
            &[
                "printf %s $$ > shell.pid; printf '%s%s\\n' SHELL_ READY; exec sleep 20",
                "touch unexpected",
            ],
        )
        .await;
        tty.until_visible("SHELL_READY").await;
        let shell = Pid::from_raw(
            fs::read_to_string(cli.path().join("shell.pid"))
                .unwrap()
                .parse()
                .unwrap(),
        )
        .unwrap();
        tty.send("later task\x1b\r").await;
        tty.until_visible("Follow-up: later task").await;
        if disconnect {
            drop(tty.master);
        } else {
            kill_process(
                Pid::from_raw(tty.child.id().unwrap().try_into().unwrap()).unwrap(),
                Signal::TERM,
            )
            .unwrap();
        }
        let status = timeout(WAIT, tty.child.wait()).await.unwrap().unwrap();
        if disconnect {
            assert!(status.success(), "{status}");
        } else {
            assert_eq!(status.code(), Some(143));
            assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
        }
        assert_eq!(test_kill_process(shell), Err(Errno::SRCH));
        assert!(!cli.path().join("unexpected").exists());
        let h = SqliteHistory::open(&path).unwrap();
        assert_eq!(
            tool_statuses(&h),
            [ToolStatus::Interrupted, ToolStatus::Skipped]
        );
        let records = h.page(Seq(0), 64).unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r.entry, Entry::TurnStarted { .. }))
                .count(),
            1
        );
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnded {
                outcome: TurnOutcome::Stopped,
                ..
            }
        ));
    }
}

#[tokio::test]
async fn copy_replays_the_committed_answer_after_stopping_a_tool_batch() {
    let sock = listen().await;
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
    assert_eq!(
        tool_statuses(&history),
        [ToolStatus::Interrupted, ToolStatus::Skipped]
    );
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--session", "copy.db"]));
    tty.reply_cursor().await;
    tty.until_frame("interrupted and skipped calls after reopen", |screen| {
        screen.contains("1 interrupted")
            && screen.contains("1 skipped")
            && !screen.contains("1 failed")
    })
    .await;
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
    tty.send("/copy\r").await;
    tty.until("\x1b]52;c;aGVsbG8Kd29ybGQ=\x07").await;
    tty.until_visible("Clipboard copy requested").await;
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
    tty.until_idle("received").await;
    tty.send("/compact\r").await;
    let (mut conn, _) = request(&sock).await;
    // A successful summary may omit the stop and its unstarted sibling.
    say(&mut conn, "Reviewed checks.").await;
    tty.until_visible("Context compacted").await;
    tty.send("what remains?\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("bash (bash0): interrupted; verify partial effects before retrying"),
        "{messages}"
    );
    assert!(messages.contains("bash (bash1): skipped"), "{messages}");
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
    say(&mut conn, "verified").await;
    tty.until_visible("verified").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn checkpoint_keeps_codemode_edits_and_failed_checks_after_reopen() {
    async fn script(conn: &mut tokio::net::TcpStream, id: &str, code: &str) {
        let args = json!({"code":code});
        respond(conn, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"codemode","arguments":args.to_string()}}]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
    }

    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let args = ["--session", "repair.db", "--tools", "+codemode"];
    fs::write(cli.path().join("limit.txt"), "8").unwrap();
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("Change the limit and check it\r").await;
    let (mut conn, _) = request(&sock).await;
    let code = r#"
assert not call_tool("edit", {"path":"limit.txt","edits":[{"oldText":"8","newText":"99"}],
    "additional_files":[{"path":"missing.txt","edits":[{"oldText":"private-old","newText":"private-new"}]}]})["ok"]
assert "8" in call_tool("read", {"path":"limit.txt"})["output"]
assert call_tool("edit", {"path":"limit.txt","edits":[{"oldText":"8","newText":"12"}]})["ok"]
check = call_tool("bash", {"command":"printf x >> runs; echo hidden-diagnostic; test $(cat limit.txt) = 10"})
assert not check["ok"]
"script finished"
"#;
    script(&mut conn, "attempt", code).await;
    let (mut conn, req) = request(&sock).await;
    let last = req["messages"].as_array().unwrap().last().unwrap();
    assert!(last.to_string().contains("script finished"), "{last}");
    say(&mut conn, "Script complete").await;
    tty.until_idle("Script complete").await;
    tty.send("/compact\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Script completed successfully.").await;
    tty.until_visible("Context compacted").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("Fix the failing check and verify it\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert_eq!(fs::read(cli.path().join("limit.txt")).unwrap(), b"12");
    assert_eq!(fs::read(cli.path().join("runs")).unwrap(), b"x");
    assert!(messages.contains("Recorded edits and writes"), "{messages}");
    assert!(messages.contains("limit.txt"), "{messages}");
    assert!(!cli.path().join("missing.txt").exists());
    assert!(!messages.contains("private-new"), "{messages}");
    let attempted = messages.find("Error edit").unwrap();
    let edit = messages.find("Ok edit").unwrap();
    assert!(
        messages[attempted..edit].contains("missing.txt"),
        "{messages}"
    );
    assert!(!messages[..attempted].contains("missing.txt"), "{messages}");
    let failed = messages.find("Error bash").unwrap();
    assert!(edit < failed, "{messages}");
    assert!(!messages.contains("hidden-diagnostic"), "{messages}");
    let fix = r#"
assert "12" in call_tool("read", {"path":"limit.txt"})["output"]
assert call_tool("edit", {"path":"limit.txt","edits":[{"oldText":"12","newText":"10"}]})["ok"]
assert call_tool("bash", {"command":"printf y >> runs; test $(cat limit.txt) = 10"})["ok"]
"check passed"
"#;
    script(&mut conn, "fix", fix).await;
    let (mut conn, req) = request(&sock).await;
    let last = req["messages"].as_array().unwrap().last().unwrap();
    assert!(last.to_string().contains("check passed"), "{last}");
    assert_eq!(fs::read(cli.path().join("limit.txt")).unwrap(), b"10");
    assert_eq!(fs::read(cli.path().join("runs")).unwrap(), b"xy");
    say(&mut conn, "Repair verified").await;
    tty.until_idle("Repair verified").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn interrupted_repair_reopens_with_only_the_published_prefix() {
    for partial in [false, true] {
        interrupted_edit(partial).await;
    }
}

async fn blocked_edit(cli: &Cli, sock: &TcpListener, partial: bool) -> (Pty, fs::File) {
    save(cli, vec![route("local", sock.local_addr().unwrap())]);
    let dir = cli.path().join("docs");
    fs::create_dir(&dir).unwrap();
    let first = cli.path().join("main.txt");
    let second = dir.join("usage.txt");
    fs::write(&first, "old").unwrap();
    fs::write(&second, "old").unwrap();
    // Block either rename without delaying preparation of the entire edit.
    let guard = fs::File::open(if partial { &dir } else { cli.path() }).unwrap();
    guard.lock().unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", "repair.db"]));
    tty.ready().await;
    tty.send("Fix both files\r").await;
    let (mut conn, _) = request(sock).await;
    let edits = json!([{"old_text":"old","new_text":"new"}]);
    let args = json!({"path":"main.txt","edits":edits,
        "additional_files":[{"path":"docs/usage.txt","edits":edits}]});
    super::agents::calls(&mut conn, &[("repair", "edit", args)]).await;
    timeout(WAIT, async {
        while if partial {
            fs::read(&first).unwrap() != b"new"
        } else {
            fs::read_dir(&dir).unwrap().count() == 1
        } {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tty.send("check scope\rreview diff\x1b[13;3udraft only")
        .await;
    tty.until_frame("unclaimed inputs during publication", |frame| {
        frame.contains("Steer: check scope")
            && frame.contains("Follow-up: review diff")
            && frame.contains("draft only")
    })
    .await;
    (tty, guard)
}

#[tokio::test]
async fn killed_between_renames_recovers_unknown_without_replaying_the_edit() {
    let sock = listen().await;
    let cli = Cli::new();
    let (mut tty, guard) = blocked_edit(&cli, &sock, true).await;
    let history = SqliteHistory::open(cli.path().join("repair.db")).unwrap();
    let rev = history.rev().unwrap();
    assert!(tool_statuses(&history).is_empty());
    tty.child.kill().await.unwrap();
    drop((tty, guard));

    let mut tty = Pty::open(&mut cli.cmd(["--session", "repair.db"]));
    tty.reply_cursor().await;
    tty.until_visible("/recover").await;
    assert_eq!(history.rev().unwrap(), rev);
    tty.send("/recover\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].as_array().unwrap();
    let results: Vec<_> = messages
        .iter()
        .filter(|m| m["tool_call_id"] == "repair")
        .collect();
    assert_eq!(results.len(), 1);
    assert!(
        results[0]["content"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("unknown"),
        "{results:?}"
    );
    for unsent in ["check scope", "review diff", "draft only"] {
        assert!(
            !messages
                .iter()
                .any(|m| m["role"] == "user" && m["content"].as_str().unwrap().contains(unsent))
        );
    }
    say(&mut conn, "VERIFY_BEFORE_RETRY").await;
    tty.until_idle("VERIFY_BEFORE_RETRY").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(tool_statuses(&history), [ToolStatus::Unknown]);
    assert_eq!(fs::read(cli.path().join("main.txt")).unwrap(), b"new");
    assert_eq!(fs::read(cli.path().join("docs/usage.txt")).unwrap(), b"old");
}

async fn interrupted_edit(partial: bool) {
    let sock = listen().await;
    let cli = Cli::new();
    let (mut tty, guard) = blocked_edit(&cli, &sock, partial).await;
    let first = cli.path().join("main.txt");
    let dir = cli.path().join("docs");
    let second = dir.join("usage.txt");
    tty.send("\x03").await;
    tty.until_idle("Turn stopped").await;
    let screen = tty.parser.screen().contents();
    assert!(
        screen.contains("check scope")
            && screen.contains("review diff")
            && screen.contains("draft only")
            && !screen.contains("Follow-up:"),
        "{screen}"
    );
    // Discard the restored draft explicitly. Reopening must not send it.
    tty.send("\x03/quit\r").await;
    tty.done().await;
    drop(guard);
    let history = SqliteHistory::open(cli.path().join("repair.db")).unwrap();
    assert_eq!(tool_statuses(&history), [ToolStatus::Interrupted]);
    let entries = history.page(Seq(0), 32).unwrap();
    let published = entries
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolResult { evidence, .. } => Some(evidence.published()),
            _ => None,
        })
        .unwrap();
    assert_eq!(published, &["main.txt"][..usize::from(partial)]);
    if partial {
        let artifact = entries
            .iter()
            .find_map(|r| match &r.entry {
                Entry::ToolResult { artifact, .. } => artifact.as_ref(),
                _ => None,
            })
            .unwrap();
        let bytes = history.artifact_slice(&artifact.id, 0, 4096).unwrap();
        let diff = std::str::from_utf8(&bytes).unwrap();
        assert!(
            diff.contains("main.txt") && !diff.contains("usage.txt"),
            "{diff}"
        );
    }
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    let mut reopened = Pty::open(&mut cli.cmd(["--session", "repair.db"]));
    reopened.ready().await;
    reopened.send("Report only\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].as_array().unwrap();
    let users: Vec<_> = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(users, ["Fix both files", "Report only"]);
    let result = messages
        .iter()
        .find(|m| m["tool_call_id"] == "repair")
        .unwrap();
    assert_eq!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("Published \"main.txt\""),
        partial,
        "{result}"
    );
    say(&mut conn, "REPAIR_CHECKED").await;
    reopened.until_idle("REPAIR_CHECKED").await;
    reopened.send("/compact\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Reviewed the repair.").await;
    reopened.until_visible("Context compacted").await;
    reopened.send("What remains?\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("edit (repair): interrupted; verify partial effects before retrying"),
        "{messages}"
    );
    let compacted = history.page(Seq(0), 64).unwrap();
    let modified = compacted
        .iter()
        .find_map(|r| match &r.entry {
            Entry::Compaction { files, .. } => Some(files.modified.as_slice()),
            _ => None,
        })
        .unwrap();
    assert_eq!(modified, published);
    say(&mut conn, "DONE_CHECKING").await;
    reopened.until_idle("DONE_CHECKING").await;
    reopened.send("/quit\r").await;
    reopened.done().await;
    assert_eq!(
        fs::read(first).unwrap(),
        if partial { b"new" } else { b"old" }
    );
    assert_eq!(fs::read(second).unwrap(), b"old");
    assert_eq!(tool_statuses(&history), [ToolStatus::Interrupted]);
}

#[tokio::test]
async fn failed_edit_identifies_the_missing_parent_before_a_coordinated_retry() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let files = ["main.txt", "usage.txt"].map(|name| cli.path().join(name));
    // The generated line fills the saved diff even for a small replacement.
    let prefix = "x".repeat(150_000);
    fs::write(&files[0], format!("{prefix}old\n")).unwrap();
    fs::write(&files[1], "old\n").unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", "edit.db"]));
    tty.ready().await;
    tty.send("Update both files\r").await;
    for (id, path) in [("bad", "docs/usage.txt"), ("retry", "usage.txt")] {
        let (mut conn, req) = request(&sock).await;
        if id == "retry" {
            let last = req["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(last["tool_call_id"], "bad");
            let error = last["content"].as_str().unwrap();
            assert!(
                error.contains("docs/usage.txt") && error.contains("no files changed"),
                "{error}"
            );
            assert_eq!(
                fs::read_to_string(&files[0]).unwrap(),
                format!("{prefix}old\n")
            );
            assert_eq!(fs::read(&files[1]).unwrap(), b"old\n");
            assert!(!cli.path().join("docs").exists());
        }
        let edits = json!([{"old_text":"old","new_text":"new"}]);
        let args = json!({"path":"main.txt","edits":edits,"additional_files":[{"path":path,"edits":edits}]});
        respond(&mut conn, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"edit","arguments":args.to_string()}}]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
    }
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        fs::read_to_string(&files[0]).unwrap(),
        format!("{prefix}new\n")
    );
    assert_eq!(fs::read(&files[1]).unwrap(), b"new\n");
    let last = req["messages"].as_array().unwrap().last().unwrap();
    let feedback = last["content"].as_str().unwrap();
    let (_, second) = feedback.split_once("usage.txt").unwrap();
    assert!(second.contains("-old\n+new"), "{second}");
    say(&mut conn, "Updated both files").await;
    tty.until_idle("Updated both files").await;
    let check_targets = |frame: &str| {
        assert!(
            frame.contains("Edit 2 files: main.txt, docs/usage.txt · error"),
            "{frame}"
        );
        assert!(
            frame.contains("Edit 2 files: main.txt, usage.txt"),
            "{frame}"
        );
    };
    check_targets(&tty.parser.screen().contents());
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--session", "edit.db"]));
    tty.reply_cursor().await;
    tty.until_idle("Updated both files").await;
    check_targets(&tty.parser.screen().contents());
    tty.send("\x1bc").await;
    tty.until_visible("Recorded edits and writes").await;
    let menu = tty.parser.screen().contents();
    let row = menu
        .lines()
        .find(|line| line.contains("edit  main.txt"))
        .unwrap();
    assert_eq!(row.matches("usage.txt").count(), 1, "{menu}");
    tty.send("\x1b[27u").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let history = SqliteHistory::open(cli.path().join("edit.db")).unwrap();
    assert_eq!(tool_statuses(&history), [ToolStatus::Error, ToolStatus::Ok]);
}

#[tokio::test]
async fn directory_write_can_be_corrected_without_cleanup() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "write.db"]));
    tty.ready().await;
    tty.send("Create src/lib.rs\r").await;
    for (id, path) in [("bad", "src/"), ("fixed", "src/lib.rs")] {
        let (mut conn, req) = request(&sock).await;
        if id == "fixed" {
            let last = req["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(last["tool_call_id"], "bad");
            assert!(
                last["content"]
                    .as_str()
                    .unwrap()
                    .contains("expected a file path"),
                "{last}"
            );
            assert!(!cli.path().join("src").exists());
        }
        let args = json!({"path":path,"content":"pub mod app;\n"});
        respond(&mut conn, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"write","arguments":args.to_string()}}]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
    }
    let (mut conn, _) = request(&sock).await;
    assert_eq!(
        fs::read(cli.path().join("src/lib.rs")).unwrap(),
        b"pub mod app;\n"
    );
    say(&mut conn, "Created module").await;
    tty.until_idle("Created module").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let history = SqliteHistory::open(cli.path().join("write.db")).unwrap();
    assert_eq!(tool_statuses(&history), [ToolStatus::Error, ToolStatus::Ok]);
}

#[tokio::test]
async fn checkpoint_dates_a_correction_between_a_pass_and_an_unchecked_write() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let args = ["--session", "correction.db"];
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("Check the default limit\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &["printf '%60000s\\n' noise; test ! -e limit.txt && echo 'PASS limit=8'"],
    )
    .await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Limit checked").await;
    tty.until_idle("Limit checked").await;
    tty.send("Correction: set limit to 12\r").await;
    let (mut conn, _) = request(&sock).await;
    let write = json!({"path":"limit.txt","content":"12"});
    respond(&mut conn, &[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"change","function":{"name":"write","arguments":write.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]).await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Limit changed").await;
    tty.until_idle("Limit changed").await;
    assert_eq!(
        fs::read_to_string(cli.path().join("limit.txt")).unwrap(),
        "12"
    );
    tty.send("/compact\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "The check passed.").await;
    tty.until_visible("Context compacted").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let history = SqliteHistory::open(cli.path().join("correction.db")).unwrap();
    let records = history.page(Seq(0), 64).unwrap();
    let order: Vec<_> = records
        .iter()
        .filter_map(|r| match r.entry {
            Entry::ToolResult {
                status: ToolStatus::Ok,
                ..
            }
            | Entry::TurnStarted { .. } => Some(r.seq.0),
            _ => None,
        })
        .collect();
    let [_, check, correction, write] = order[..] else {
        panic!("{order:?}")
    };
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("Was the new limit checked?\r").await;
    let (mut conn, req) = request(&sock).await;
    let context = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|m| {
            m["content"]
                .as_str()
                .filter(|s| s.contains("The check passed."))
        })
        .expect("resumed checkpoint");
    for label in [
        format!("#{check} Ok bash"),
        format!("#{correction} User: Correction: set limit to 12"),
        format!("#{write} Ok write"),
    ] {
        assert!(context.contains(&label), "missing {label}: {context}");
    }
    say(&mut conn, "Not since the correction.").await;
    tty.until_idle("Not since the correction.").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn stop_during_post_tool_backoff_returns_follow_up_without_repeating_work() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("chat", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "backoff.db"]));
    tty.ready().await;
    tty.send("run once\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &["mkfifo gate; exec 3<>gate; echo GATE_'OPEN'; read line <&3; printf x >> effects"],
    )
    .await;
    tty.until_visible("GATE_OPEN").await;
    tty.send("queued review\x1b[13;3uworking draft").await;
    tty.until_frame("queued while tool runs", |s| {
        s.contains("Follow-up: queued review") && s.contains("working draft")
    })
    .await;
    fs::write(cli.path().join("gate"), "finish\n").unwrap();
    let (mut conn, after) = request(&sock).await;
    assert!(!after.to_string().contains("queued review"));
    conn.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
    conn.shutdown().await.unwrap();
    tty.until_visible("Provider backoff").await;
    tty.send("\x1b[27u").await;
    tty.until_idle("Turn stopped").await;
    let history = SqliteHistory::open(cli.path().join("backoff.db")).unwrap();
    settled(&history).await;
    let frame = tty.parser.screen().contents();
    assert!(
        frame.contains("queued review")
            && frame.contains("working draft")
            && !frame.contains("Follow-up:"),
        "{frame}"
    );
    assert_eq!(tool_statuses(&history), [ToolStatus::Ok]);
    assert_eq!(
        history
            .page(Seq(0), 64)
            .unwrap()
            .iter()
            .filter(|r| matches!(
                r.entry,
                Entry::TurnStarted { .. } | Entry::SteerAdmitted { .. }
            ))
            .count(),
        1
    );
    tty.send(" edited\r").await;
    let (mut conn, next) = request(&sock).await;
    assert_eq!(
        next["messages"].as_array().unwrap().last().unwrap()["content"],
        "queued review\n\nworking draft edited"
    );
    say(&mut conn, "reviewed").await;
    tty.until_idle("reviewed").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
}

#[tokio::test]
async fn escape_during_retry_keeps_draft_and_settles_before_next_prompt() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("chat", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "retry.db"]));
    tty.ready().await;
    tty.send("try once\r").await;
    let (mut conn, _) = request(&sock).await;
    conn.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
    conn.shutdown().await.unwrap();
    tty.until_visible("Provider backoff · Retrying 1/3 in 60s")
        .await;
    tty.send("fresh question").await;
    tty.until_visible("fresh question").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Turn stopped").await;
    let frame = tty.parser.screen().contents();
    assert!(
        frame.contains("fresh question") && !frame.contains("Retrying"),
        "{frame}"
    );
    let history = SqliteHistory::open(cli.path().join("retry.db")).unwrap();
    settled(&history).await;
    assert!(matches!(
        history.page(Seq(0), 64).unwrap().last().unwrap().entry,
        Entry::TurnEnded {
            outcome: TurnOutcome::Stopped,
            ..
        }
    ));
    tty.send("\r").await;
    let (mut conn, next) = request(&sock).await;
    assert_eq!(
        next["messages"].as_array().unwrap().last().unwrap()["content"],
        "fresh question"
    );
    say(&mut conn, "fresh answer").await;
    tty.until_idle("fresh answer").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn history_keeps_the_stream_selected_across_a_full_text_match() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("chat", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen", "--session", "find.db"]));
    tty.ready().await;
    tty.send("first\r").await;
    let (mut conn, _) = request(&sock).await;
    // Markdown hides the delimiter, so only the detached scan finds this reply.
    say(&mut conn, "old needle**bold**").await;
    tty.until_idle("old needlebold").await;
    tty.send("next\r").await;
    let (mut conn, _) = request(&sock).await;
    conn.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let delta = json!({"choices":[{"index":0,"delta":{"content":"streaming needle** here"}}]});
    conn.write_all(format!("data: {delta}\n\n").as_bytes())
        .await
        .unwrap();
    tty.until_visible("streaming needle** here").await;
    tty.send("draft\x1b[102;6uneedle**").await;
    tty.until_frame("selected live result", |s| {
        s.contains("2/2") && s.contains("streaming needle** here")
    })
    .await;

    let stop = json!({"choices":[{"index":0,"finish_reason":"stop"}]});
    conn.write_all(format!("data: {stop}\n\ndata: [DONE]\n\n").as_bytes())
        .await
        .unwrap();
    conn.shutdown().await.unwrap();
    // Preview hits sort before full-text hits, live hits after them.
    tty.until_frame("same reply in its new position", |s| {
        s.contains("1/2") && s.contains("streaming needle** here") && !s.contains("old needlebold")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("next result is the raw Markdown match", |s| {
        s.contains("2/2") && s.contains("old needlebold")
    })
    .await;
    tty.send("\x1b").await;
    tty.until_idle("draft").await;
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn dropped_large_preview_keeps_the_draft_and_retries_only_the_model_step() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("chat", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "retry.db"]));
    tty.ready().await;
    tty.send("run once\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(&mut conn, &["printf x >> effects"]).await;
    let (mut conn, before) = request(&sock).await;
    conn.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    // Fill the preview exactly. The next delta changes only the disclosure.
    for part in ["provisional row\n".repeat(3200), "overflow\n".repeat(1000)] {
        let delta = json!({"choices":[{"index":0,"delta":{"content":part}}]});
        conn.write_all(format!("data: {delta}\n\n").as_bytes())
            .await
            .unwrap();
        if part.starts_with("provisional") {
            tty.until_visible("provisional row").await;
            assert!(!tty.parser.screen().contents().contains("Preview limited"));
        }
    }
    tty.until_visible("Preview limited").await;
    tty.send("draft stays").await;
    tty.until_visible("draft stays").await;
    let args = json!({"command":"printf y >> effects"});
    let pending = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"pending","function":{"name":"bash","arguments":args.to_string()}}]}}]});
    conn.write_all(format!("data: {pending}\n\n").as_bytes())
        .await
        .unwrap();
    conn.shutdown().await.unwrap();
    let (mut conn, retry) = request(&sock).await;
    assert_eq!(retry["messages"], before["messages"]);
    // Hold back the first retry delta: the backoff is already over.
    tty.until_frame("retry dispatched", |frame| {
        frame.contains("draft stays")
            && !frame.contains("Retrying")
            && !frame.contains("Preview limited")
    })
    .await;
    say(&mut conn, "recovered answer").await;
    tty.until_idle("recovered answer").await;
    let frame = tty.parser.screen().contents();
    assert!(frame.contains("draft stays"), "{frame}");
    for stale in ["Preview limited", "provisional", "overflow", "Retrying"] {
        assert!(!frame.contains(stale), "{frame}");
    }
    tty.send("\x15/quit\r").await;
    tty.done().await;
    let history = SqliteHistory::open(cli.path().join("retry.db")).unwrap();
    assert_eq!(tool_statuses(&history), [ToolStatus::Ok]);
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
}

#[tokio::test]
async fn interrupted_repair_reopens_on_responses_with_paired_results() {
    let sock = listen().await;
    let cli = Cli::new();
    let addr = sock.local_addr().unwrap();
    save(
        &cli,
        vec![
            route("chat", addr),
            Route {
                wire: WireFormat::Responses,
                ..route("next", addr)
            },
        ],
    );
    let script = cli.path().join("greet.sh");
    fs::write(cli.path().join("usage.txt"), "greet.sh\r\nhello\nend").unwrap();
    fs::write(&script, "echo hello\n").unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", "repair.db"]));
    tty.ready().await;
    // Only the end of the check output names the failing case. Carry it through
    // a settled checkpoint, then keep the interrupted repair as a live tail.
    tty.send("Diagnose the failing check\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &["printf 'build-start\\n%6000s\\n' noise; printf '%s%s\\n' failed- greeting-42; exit 1"],
    )
    .await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Check failed").await;
    tty.until_idle("Check failed").await;
    let history = SqliteHistory::open(cli.path().join("repair.db")).unwrap();
    tty.send("/compact\r").await;
    let (mut conn, summary) = request(&sock).await;
    let body = summary["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    let evidence: Value = serde_json::from_str(body).unwrap();
    let transcript = evidence["settled_transcript"].to_string();
    assert!(transcript.contains("failed-greeting-42"));
    assert!(!transcript.contains(&" ".repeat(3000)));
    // The summarizer omits the failure entirely. The recorded outcome still
    // needs to reach both the current model and the route used after reopen.
    say(&mut conn, "Investigated greeting behavior.").await;
    tty.until_visible("Context compacted").await;
    tty.send("Make greet.sh greet its argument\r").await;
    let (mut conn, after_cut) = request(&sock).await;
    let checkpoint = after_cut["messages"].to_string();
    assert!(checkpoint.contains("Error bash") && checkpoint.contains("failed-greeting-42"));
    bash_batch(
        &mut conn,
        &["test \"$(sh greet.sh Ada)\" = 'hello Ada' || { echo missing-name; exit 1; }"],
    )
    .await;
    for (name, args, expected) in [
        ("read", json!({"path":"greet.sh"}), "missing-name"),
        (
            "edit",
            json!({"path":"greet.sh","edits":[{"old_text":"echo hello","new_text":"echo hello \"$1\""}],
                "additional_files":[{"path":"usage.txt","edits":[{"old_text":"greet.sh\nhello\n","new_text":"greet.sh NAME\nhello NAME\n"}]}]}),
            "echo hello",
        ),
    ] {
        let (mut conn, req) = request(&sock).await;
        let last = req["messages"].as_array().unwrap().last().unwrap();
        assert!(
            last["content"].as_str().unwrap().contains(expected),
            "{last}"
        );
        respond(&mut conn, &[
            json!({"id":"chat-private","choices":[{"index":0,"delta":{
                "reasoning_content":"private-plan",
                "tool_calls":[{"index":0,"id":name,"function":{"name":name,"arguments":args.to_string()}}]
            }}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
    }
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &[
            "sh greet.sh Ada >> checks; printf '%s%s\\n' VERIFY_ RUNNING; exec sleep 20",
            "echo skipped-effect >> checks",
        ],
    )
    .await;
    tty.until_visible("VERIFY_RUNNING").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Turn stopped").await;
    settled(&history).await;
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd([
        "--session",
        "repair.db",
        "--allow-destination-change",
        "--model",
        "local/next",
    ]));
    tty.reply_cursor().await;
    tty.until_visible("skipped").await;
    // Reopened history must point to the recorded edit, not a fresh worktree diff.
    std::fs::write(cli.path().join("unrelated.txt"), "local draft").unwrap();
    tty.send("parked draft\x1bc").await;
    tty.until_frame("recorded changes", |frame| {
        frame.contains("Recorded edits and writes")
            && frame.contains("greet.sh")
            && frame.contains("usage.txt")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("recorded hunk", |frame| {
        frame.contains("History ·")
            && frame.contains("r revise")
            && frame.contains("+echo hello")
            && !frame.contains("unrelated.txt")
    })
    .await;
    tty.send("r").await;
    tty.until_frame("revision draft", |frame| {
        frame.contains("Revise the change") && frame.contains("greet.sh")
    })
    .await;
    tty.send("Also default to world\r").await;
    let next_request = async || {
        let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
        let req = read_post(&mut conn, "/v1/responses").await;
        (conn, req)
    };
    let (mut conn, req) = next_request().await;
    let input = req["input"].as_array().unwrap();
    let revision = input.last().unwrap().to_string();
    assert!(revision.contains("Revise the change") && revision.contains("greet.sh"));
    assert!(revision.contains("usage.txt"));
    assert_eq!(
        fs::read(cli.path().join("usage.txt")).unwrap(),
        b"greet.sh NAME\r\nhello NAME\nend"
    );
    assert!(!revision.contains("parked draft"));
    assert!(req["input"].to_string().contains("failed-greeting-42"));
    assert!(req["input"].to_string().contains("Error bash"));
    assert!(!req["input"].to_string().contains(&" ".repeat(3000)));
    assert!(
        input
            .last()
            .unwrap()
            .to_string()
            .contains("Also default to world")
    );
    assert!(req.get("previous_response_id").is_none());
    for private in ["chat-private", "private-plan"] {
        assert!(!req.to_string().contains(private));
    }
    let calls: Vec<_> = input
        .iter()
        .filter(|v| v["type"] == "function_call")
        .collect();
    let results: Vec<_> = input
        .iter()
        .filter(|v| v["type"] == "function_call_output")
        .collect();
    assert_eq!(calls.len(), 5);
    assert_eq!(results.len(), 5);
    let mut ids = std::collections::HashSet::new();
    for (call, result) in calls.iter().zip(&results) {
        assert!(ids.insert(call["call_id"].as_str().unwrap()));
        assert_eq!(call["call_id"], result["call_id"]);
    }
    assert!(
        results[3]["output"]
            .to_string()
            .contains("Command cancelled")
    );
    assert!(results[4]["output"].to_string().contains("skipped"));

    // Parallel reads straddle a valid target. Neither failure should hide the
    // successful result or leave the two missing inputs indistinguishable.
    let paths = [
        ("r1", "missing-defaults.txt"),
        ("r2", "greet.sh"),
        ("r3", "missing-examples.txt"),
    ];
    let reads = paths.map(|(id, path)| {
        json!({
            "type":"function_call","call_id":id,"name":"read",
            "arguments":json!({"path":path}).to_string()
        })
    });
    respond(
        &mut conn,
        &[json!({"type":"response.completed","response":{"output":reads}})],
    )
    .await;
    let (mut conn, checked) = next_request().await;
    let items = checked["input"].as_array().unwrap();
    for (result, (id, path)) in items.last_chunk::<3>().unwrap().iter().zip(paths) {
        assert_eq!(result["type"], "function_call_output");
        assert_eq!(result["call_id"], id);
        let expected = if path == "greet.sh" {
            "echo hello"
        } else {
            path
        };
        assert!(result["output"].to_string().contains(expected), "{result}");
    }
    let args =
        json!({"path":"greet.sh","edits":[{"old_text":"\"$1\"","new_text":"\"${1:-world}\""}]});
    let completed = |item: Value| json!({"type":"response.completed","response":{"output":[item]}});
    respond(
        &mut conn,
        &[completed(json!({
            "type":"function_call","call_id":"fallback","name":"edit","arguments":args.to_string()
        }))],
    )
    .await;
    let (mut conn, next) = next_request().await;
    let last = next["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["type"], "function_call_output");
    assert_eq!(last["call_id"], "fallback");
    respond(&mut conn, &[completed(json!({
        "type":"message","role":"assistant","content":[{"type":"output_text","text":"Fallback added"}]
    }))]).await;
    tty.until_frame("restored draft", |frame| {
        frame.contains("Fallback added") && frame.contains("parked draft")
    })
    .await;
    settled(&history).await;
    tty.send("\x15/changes\r").await;
    tty.until_frame("both successful edits", |frame| {
        frame.contains("Recorded edits and writes")
            && frame.contains("1/2")
            && frame.contains("greet.sh")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("newest edit", |frame| {
        frame.contains("History ·") && frame.contains("${1:-world}")
    })
    .await;
    tty.send("\x1b[27u\x1bc").await;
    tty.until_visible("Recorded edits and writes").await;
    tty.send("\x12").await;
    tty.until_visible("Requested revision:").await;
    tty.send("\x1b[27u/quit\r").await;
    assert_eq!(
        fs::read(cli.path().join("unrelated.txt")).unwrap(),
        b"local draft"
    );
    tty.done().await;
    use ToolStatus::{Error, Interrupted, Ok, Skipped};
    // The journal records parallel reads in completion order, unlike the wire.
    let statuses = tool_statuses(&history);
    assert_eq!(
        &statuses[..6],
        &[Error, Error, Ok, Ok, Interrupted, Skipped]
    );
    assert_eq!(&statuses[9..], &[Ok]);
    let reads = &statuses[6..9];
    assert_eq!(reads.iter().filter(|&&s| s == Error).count(), 2);
    assert!(reads.contains(&Ok));
    assert_eq!(fs::read(cli.path().join("checks")).unwrap(), b"hello Ada\n");
    for (args, expected) in [(vec!["Grace"], "hello Grace\n"), (vec![], "hello world\n")] {
        let out = std::process::Command::new("sh")
            .env_clear()
            .current_dir(cli.path())
            .arg(&script)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, expected.as_bytes());
    }
}

#[tokio::test]
async fn history_finds_and_copies_the_middle_of_a_saved_log_without_rerunning_it() {
    let sock = listen().await;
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
    tty.send("/commands\r").await;
    tty.until_frame("saved command", |frame| {
        frame.contains("Command history") && frame.contains("printf x") && frame.contains("ok")
    })
    .await;
    tty.send("\r").await;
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
    tty.until_visible("middle_diagnostic SECOND").await;
    for x in 0..24 {
        assert_eq!(
            tty.parser.screen().cell(1, x).unwrap().inverse(),
            x < 17,
            "column {x}"
        );
    }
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
async fn fork_from_a_steer_restores_only_its_draft_at_the_previous_settled_turn() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd([] as [&str; 0]));
    tty.ready().await;
    tty.send("first prompt\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "saved answer").await;
    tty.until_idle("saved answer").await;
    tty.send("later prompt\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &["printf 'wait%s\\n' ing; while [ ! -f release ]; do sleep 0.02; done"],
    )
    .await;
    tty.until_visible("waiting").await;
    tty.send("change direction\r").await;
    tty.until_visible("Steer: change direction").await;
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "later answer").await;
    tty.until_idle("later answer").await;
    tty.send("\x1b\x1b").await;
    tty.until_visible("Steer (before turn) · change direction")
        .await;
    tty.send("\r").await;
    tty.until_visible("Forked session").await;
    tty.send("!\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        super::sessions::conversation(&req),
        [
            ("user", "first prompt"),
            ("assistant", "saved answer"),
            ("user", "change direction!")
        ]
    );
    say(&mut conn, "branched").await;
    tty.until_idle("branched").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn stopping_a_build_restores_only_unsent_work_above_the_current_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "build.db"]));
    tty.ready().await;
    tty.send("run build\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &["printf '%s%s\\n' BUILD_ STARTED; exec sleep 20"],
    )
    .await;
    tty.until_visible("BUILD_STARTED").await;
    tty.send("only the library\rskip docs\rreview changes\x1b[13;3ukeep draft")
        .await;
    tty.until_frame("two editable corrections, one follow-up", |frame| {
        frame.contains("3 queued")
            && frame.matches("Steer:").count() == 2
            && frame.contains("Alt+↑ restore unsent")
            && frame.contains("Follow-up: review changes")
            && frame.contains("keep draft")
    })
    .await;
    let history = SqliteHistory::open(cli.path().join("build.db")).unwrap();
    assert_eq!(
        history
            .page(Seq(0), 64)
            .unwrap()
            .iter()
            .filter(|r| matches!(r.entry, Entry::SteerAdmitted { .. }))
            .count(),
        0
    );
    tty.send("\x03").await;
    tty.until_frame("stop restores the whole draft", |s| {
        s.contains("queued prompts restored")
            && s.contains("keep draft")
            && s.contains("review changes")
            && !s.contains("Alt+↑ restore")
            && !s.contains("Press Ctrl+C again")
    })
    .await;
    tty.until_idle("Turn stopped").await;
    settled(&history).await;
    assert_eq!(tool_statuses(&history), [ToolStatus::Interrupted]);
    tty.send(" edited\r").await;
    let (mut conn, req) = request(&sock).await;
    let users: Vec<_> = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        users,
        [
            "run build",
            "only the library\n\nskip docs\n\nreview changes\n\nkeep draft edited"
        ]
    );
    say(&mut conn, "reviewed").await;
    tty.until_idle("reviewed").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn recall_during_a_tool_returns_both_queues_above_the_draft_without_admission() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "recall-tool.db"]));
    tty.ready().await;
    tty.send("run fixture\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &["printf 'gate%s\\n' ready; while [ ! -f release ]; do sleep 0.02; done"],
    )
    .await;
    tty.until_visible("gateready").await;
    tty.send("later A\x1b[13;3ufirst edit\rlater B\x1b[13;3usecond edit\rmy draft")
        .await;
    tty.until_frame("four editable drafts", |s| {
        s.contains("4 queued")
            && s.contains("Alt+↑ restore unsent")
            && s.contains("my draft")
            && s.contains("Running Bash")
            && s.contains("Enter steer · Alt+Enter follow-up")
    })
    .await;
    tty.send("\x1b[1;3A").await;
    tty.until_frame("steering then follow-ups then draft", |s| {
        let lines: Vec<_> = s
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        !s.contains("Alt+↑ restore")
            && lines.windows(5).any(|w| {
                w == [
                    "first edit",
                    "second edit",
                    "later A",
                    "later B",
                    "my draft",
                ]
            })
    })
    .await;
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut conn, req) = request(&sock).await;
    for text in [
        "first edit",
        "second edit",
        "later A",
        "later B",
        "my draft",
    ] {
        assert!(!req.to_string().contains(text));
    }
    say(&mut conn, "finished fixture").await;
    tty.until_idle("finished fixture").await;
    let history = SqliteHistory::open(cli.path().join("recall-tool.db")).unwrap();
    assert!(
        !history
            .page(Seq(0), 64)
            .unwrap()
            .iter()
            .any(|r| matches!(r.entry, Entry::SteerAdmitted { .. }))
    );
    tty.send("\x03/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn accepted_steer_stays_visible_but_not_recallable_until_the_tool_result() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("run fixture\r").await;
    let (mut first, _) = request(&sock).await;
    tty.send("one correction\r").await;
    tty.until_visible("Steer: one correction").await;
    bash_batch(
        &mut first,
        &["echo shell-ready; while [ ! -f release ]; do sleep 0.02; done"],
    )
    .await;
    tty.until_frame("committed steer while bash runs", |s| {
        s.contains("shell-ready")
            && s.contains("Accepted: one correction")
            && !s.contains("Alt+↑")
            && !s.contains("1 queued")
    })
    .await;
    tty.send("\x1b[1;3A").await;
    tty.until_visible("No queued prompts to restore").await;
    assert_eq!(
        tty.parser
            .screen()
            .contents()
            .matches("one correction")
            .count(),
        1
    );
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut last, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "one correction"
    );
    tty.until_frame("steer in transcript only", |s| {
        s.contains("┃ one correction")
            && !s.contains("Accepted:")
            && s.matches("one correction").count() == 1
    })
    .await;
    say(&mut last, "checked").await;
    tty.until_idle("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn running_command_keeps_its_place_until_the_queued_steer_is_delivered() {
    let sock = listen().await;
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
    tty.until_frame("queued preview", |frame| {
        frame.contains("Steer: check again")
    })
    .await;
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
        frame.lines().any(|line| line.trim() == "┃ check again")
            && !frame.contains("Steer: check again")
            && !frame.contains("Alt+↑ restore")
    })
    .await;
    say(&mut conn, "verified").await;
    tty.until_idle("verified").await;
    // Even when the command's middle is omitted, its suffix remains searchable.
    tty.send("\x0f").await;
    tty.until_visible("check_file_suffix_marker").await;
    tty.send("\x1b[102;6usuffix_marker").await;
    tty.until_visible("1/1").await;
    tty.send("\x1b[27u\x0f").await;
    tty.until("\x1b[?1049l").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn noisy_failed_check_keeps_the_traceback_location_in_the_model_request() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("build", sock.local_addr().unwrap())]);
    let mut cmd = cli.cmd(["--no-session"]);
    cmd.env("TMPDIR", cli.path());
    let mut tty = Pty::open(&mut cmd);
    tty.ready().await;
    tty.send("diagnose the build\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &[r#"{
        echo 'Traceback (most recent call last):'
        echo '  File "build.py", line 17, in check'
        echo '    config["name"]'
        echo "KeyError: 'name'"
        awk 'BEGIN {for(i=0;i<200;i++) print "cleanup",i}'
    } >&2; exit 1"#],
    )
    .await;
    let (mut conn, req) = request(&sock).await;
    let result = req["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        result.contains("KeyError: 'name'") && result.contains("build.py\", line 17"),
        "{result}"
    );
    assert!(result.ends_with("cleanup 199\n"));
    say(&mut conn, "Missing config key").await;
    tty.until_idle("Missing config key").await;
    tty.send("/compact\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "Investigated build.").await;
    tty.until_visible("Context compacted").await;
    tty.send("What failed?\r").await;
    let (mut conn, req) = request(&sock).await;
    let checkpoint = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .find(|s| s.contains("Error bash"))
        .unwrap();
    assert!(
        checkpoint.contains("exit status: 1")
            && checkpoint.contains("KeyError: 'name'")
            && checkpoint.contains("build.py")
            && checkpoint.contains("line 17")
            && checkpoint.contains("cleanup 199")
            && !checkpoint.contains("[Full output:"),
        "{checkpoint}"
    );
    say(&mut conn, "Missing name").await;
    tty.until_idle("Missing name").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn progress_redraws_preserve_draft_and_final_update() {
    let sock = listen().await;
    let cli = Cli::new();
    let _home = save(&cli, vec![route("build", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("check\r").await;
    let (mut conn, _) = request(&sock).await;
    bash_batch(
        &mut conn,
        &[
            "awk 'BEGIN { for(i=0;i<8000;i++) printf \"building 50%%\\r\" }'; \
        printf '%s%s 99%%' WAIT_ HERE; while [ ! -f release ]; do sleep 0.02; done; \
        printf '\\rfinished 100%%\\n'",
        ],
    )
    .await;
    tty.until_visible("WAIT_HERE").await;
    tty.send("draft-message").await;
    tty.until_visible("draft-message").await;
    fs::write(cli.path().join("release"), "").unwrap();
    let (mut conn, req) = request(&sock).await;
    let result = req["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(result.contains("Full output:"));
    assert!(result.ends_with("finished 100%\n"));
    assert!(!result.contains("building 50%"));
    say(&mut conn, "BUILD_SETTLED").await;
    tty.until_frame("settled draft", |frame| {
        frame.contains("BUILD_SETTLED") && frame.contains("draft-message")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn running_bash_output_previews_then_commits_once() {
    let sock = listen().await;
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
        tty.until_frame("live expanded preview", |frame| {
            frame.contains("Tool output expanded") && frame.contains("ION_BUILD_LIVE")
        })
        .await;
        assert_eq!(history.head().unwrap().rev, rev);

        if stop {
            tty.send("\x0f").await;
            tty.until_visible("Tool output collapsed").await;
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
            tty.until_visible("Tool output collapsed").await;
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
            status,
            artifact: Some(artifact),
            ..
        } = &result.entry
        else {
            panic!("expected a committed command with an artifact: {result:?}");
        };
        assert_eq!(
            *status,
            if stop {
                ToolStatus::Interrupted
            } else {
                ToolStatus::Error
            }
        );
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
        reopened
            .until_frame("reopened command and captured output", |frame| {
                frame.contains("ION_BUILD_LIVE")
                    && if stop {
                        frame.contains("interrupted") && !frame.contains(" · error")
                    } else {
                        frame.contains("ION_BUILD_FAILED") && frame.contains(" · error")
                    }
            })
            .await;
        reopened.send("\x0f").await;
        reopened.until_visible("Tool output collapsed").await;
        reopened.send("/quit\r").await;
        reopened.done().await;
        assert_eq!(history.head().unwrap().rev, settled);
        assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
    }
}
