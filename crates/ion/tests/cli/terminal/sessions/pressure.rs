use super::super::{super::usage, agents::calls};
use super::*;
use ion_session::{Entry, Seq};
use rustix::termios::{Winsize, tcsetwinsize};

async fn workspace() -> (Cli, TcpListener, PathBuf) {
    let sock = listen().await;
    let cli = Cli::new();
    fs::write(cli.path().join("fixture"), "READ_PROOF").unwrap();
    let addr = sock.local_addr().unwrap();
    let home = save(&cli, vec![route("test", addr), route("other", addr)]);
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.compaction.context_window = Some(32_000);
        cfg.compaction.reserve_tokens = 4000;
        cfg.compaction.keep_recent_tokens = 0;
        Ok(())
    })
    .unwrap();
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    (cli, sock, dir)
}

#[tokio::test]
async fn repeated_cuts_keep_published_repairs_and_logs_on_responses() {
    let (cli, sock, dir) = workspace().await;
    IonHome::new(cli.home())
        .update_config::<_, ConfigError>(|cfg| {
            cfg.update_route(Route {
                wire: WireFormat::Responses,
                ..route("next", sock.local_addr().unwrap())
            });
            Ok(())
        })
        .unwrap();
    let db = dir.join("repair.db");
    let args = ["--session", db.to_str().unwrap(), "--tools", "edit,bash"];
    for file in ["src.txt", "docs.txt"] {
        fs::write(cli.path().join(file), "value=0\n").unwrap();
    }
    let mut tty = Pty::open(cli.cmd(args).env("TMPDIR", cli.path()));
    tty.ready().await;
    for i in 0..9 {
        tty.send(&format!("repair step {i}\r")).await;
        let (mut conn, mut req) = request(&sock).await;
        if i == 4 || i == 8 {
            assert!(req["messages"].to_string().contains("settled_transcript"));
            let summary = format!("REPAIR_CUT_{i}");
            say(&mut conn, &summary).await;
            (conn, req) = request(&sock).await;
            assert!(req["messages"].to_string().contains(&summary));
        }
        if i == 1 || i == 5 {
            let n = i / 4;
            let edits =
                json!([{"old_text":format!("value={n}"),"new_text":format!("value={}",n+1)}]);
            let args = json!({
                "path":"src.txt", "edits":edits,
                "additional_files":[{"path":"docs.txt","edits":edits}]
            });
            calls(&mut conn, &[(&format!("patch{i}"), "edit", args)]).await;
            (conn, _) = request(&sock).await;
        }
        if i == 8 {
            // Leave a fresh call/result pair after the last cut for wire conversion.
            calls(
                &mut conn,
                &[("verify", "bash", json!({"command":"cat src.txt docs.txt"}))],
            )
            .await;
            (conn, _) = request(&sock).await;
        }
        if i == 2 {
            let command = "printf x >> effects; printf '%524288s%s%s%524288s' '' DEEP_ LOG ''";
            calls(&mut conn, &[("log", "bash", json!({"command":command}))]).await;
            (conn, req) = request(&sock).await;
            let view = req["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(view.len() < 20000 && !view.contains("DEEP_LOG"));
        }
        let answer = format!("checked step {i}");
        let mut events = done(&answer).to_vec();
        if i == 3 || i == 7 {
            events.push(usage(30_000, 50, 0, 0));
        }
        respond(&mut conn, &events).await;
        tty.until_idle(&answer).await;
    }
    tty.send("/model local/next\r").await;
    tty.until_visible("local/next").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("inspect repair\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_post(&mut conn, "/v1/responses").await;
    assert_eq!(req["model"], "next");
    let input = req["input"].as_array().unwrap();
    let body = req["input"].to_string();
    for needle in ["REPAIR_CUT_8", "src.txt", "docs.txt", "inspect repair"] {
        assert!(body.contains(needle), "missing {needle}");
    }
    let ids = |kind: &str| {
        input
            .iter()
            .filter(|m| m["type"] == kind)
            .map(|m| m["call_id"].clone())
            .collect::<Vec<_>>()
    };
    let calls = ids("function_call");
    assert!(!calls.is_empty());
    assert_eq!(calls, ids("function_call_output"));
    assert!(body.contains("value=2"));
    let answer = json!({
        "type":"message", "role":"assistant",
        "content":[{"type":"output_text","text":"repair inspected"}]
    });
    respond(
        &mut conn,
        &[json!({
            "type":"response.completed", "response":{"output":[answer]}
        })],
    )
    .await;
    tty.until_idle("repair inspected").await;
    tty.send("/changes\r").await;
    tty.until_frame("repair history", |s| {
        s.contains("Recorded edits and writes") && s.contains("src.txt") && s.contains("docs.txt")
    })
    .await;
    tty.send("\x1b[27u").await;
    tty.until_frame("back to prompt", |s| {
        !s.contains("Recorded edits and writes")
    })
    .await;
    tty.send("/quit\r").await;
    tty.done().await;
    let history = SqliteHistory::open(db).unwrap();
    let records = history.page(Seq(0), 128).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
            .count(),
        2
    );
    let mut updates = 0;
    let mut logs = 0;
    for r in records {
        if let Entry::ToolResult {
            tool,
            evidence,
            artifact,
            ..
        } = r.entry
        {
            if tool == "edit" {
                assert_eq!(evidence.published(), ["src.txt", "docs.txt"]);
                updates += 1;
            } else {
                assert_eq!(tool, "bash");
                let log = artifact.unwrap();
                if logs == 0 {
                    assert_eq!(
                        history.artifact_slice(&log.id, 524288, 8).unwrap(),
                        b"DEEP_LOG"
                    );
                } else {
                    assert_eq!(
                        history.artifact_slice(&log.id, 0, 64).unwrap(),
                        b"value=2\nvalue=2\n"
                    );
                }
                logs += 1;
            }
        }
    }
    assert_eq!((updates, logs), (2, 2));
    for file in ["src.txt", "docs.txt"] {
        assert_eq!(
            fs::read_to_string(cli.path().join(file)).unwrap(),
            "value=2\n"
        );
    }
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
}

#[tokio::test]
async fn resizing_during_a_submitted_paste_keeps_the_prompt_tail_and_next_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
    tty.ready().await;
    let prompt = format!(
        "{}CUT {}\nEND OF PASTE",
        "a".repeat(4096),
        "b".repeat(256 * 1024)
    );
    tty.send(&format!("\x1b[200~{prompt}\x1b[201~\r")).await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        prompt
    );
    // Stop reading mid-line so the terminal can't accept the entire paste
    // before we shrink it and type the next draft.
    tty.take_until("CUT ").await;
    resize(&mut tty, 78, 26);
    tty.send("next draft").await;
    say(&mut conn, "REPLIED").await;
    tty.until_frame("submitted paste and next draft", |frame| {
        frame.contains("┃ END OF PASTE")
            && frame.contains("REPLIED")
            && frame.contains("next draft")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn resizing_during_native_output_keeps_the_tail_and_following_paragraph() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
    tty.ready().await;
    tty.send("explain\r").await;
    let (mut conn, _) = request(&sock).await;
    let reply = format!(
        "{}CUT {}TAIL\n\nFINAL",
        "a".repeat(4096),
        "b".repeat(256 * 1024)
    );
    say(&mut conn, &reply).await;
    // Synchronize inside the unwrapped paragraph, after its prefix has
    // scrolled offscreen. Check the result on the rendered frame below.
    tty.take_until("CUT ").await;
    resize(&mut tty, 78, 26);
    tty.send("next draft").await;
    tty.until_frame("complete reply and next draft", |frame| {
        frame.contains("TAIL") && frame.contains("FINAL") && frame.contains("next draft")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

fn resize(tty: &mut Pty, cols: u16, rows: u16) {
    tcsetwinsize(
        &tty.slave,
        Winsize {
            ws_col: cols,
            ws_row: rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    tty.parser.screen_mut().set_size(rows, cols);
}

async fn hold_summary(cmd: &mut Command, sock: &TcpListener) -> (Pty, tokio::net::TcpStream) {
    let mut tty = Pty::open(cmd);
    tty.ready().await;
    for i in 0..8 {
        tty.send(&format!("review part {i}\r")).await;
        let (mut conn, mut req) = request(sock).await;
        if i == 4 {
            assert!(req["messages"].to_string().contains("settled_transcript"));
            say(&mut conn, "FIRST_CUT").await;
            (conn, req) = request(sock).await;
        }
        assert_eq!(req["model"], "test");
        if i >= 4 {
            assert!(req["messages"].to_string().contains("FIRST_CUT"));
        }
        let answer = format!("part {i} checked");
        if i == 2 || i == 6 {
            let id = format!("probe{i}");
            calls(&mut conn, &[(&id, "read", json!({"path":"fixture"}))]).await;
            let (next, after_read) = request(sock).await;
            assert!(
                after_read["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["tool_call_id"] == id
                        && m["content"].as_str().unwrap().contains("READ_PROOF"))
            );
            conn = next;
        }
        let mut events = done(&answer).to_vec();
        if i == 3 || i == 7 {
            // Put the next prompt over the threshold without allocating a huge transcript.
            events.push(usage(30_000, 50, 0, 0));
        }
        respond(&mut conn, &events).await;
        tty.until_idle(&answer).await;
    }
    tty.send("continue review\r").await;
    let (summary, req) = request(sock).await;
    assert!(
        req["messages"].to_string().contains("settled_transcript"),
        "expected automatic compaction"
    );
    tty.until_visible("Compacting context").await;
    resize(&mut tty, 48, 12);
    tty.send("check edge\rreport later\x1b[13;3uparked text")
        .await;
    tty.until_visible("parked text").await;
    resize(&mut tty, 100, 30);
    tty.send("!").await;
    tty.until_frame("queued work after resize", |s| {
        s.contains("Steer: check edge")
            && s.contains("Follow-up: report later")
            && s.contains("parked text!")
    })
    .await;
    (tty, summary)
}

#[tokio::test]
async fn stopping_an_automatic_cut_keeps_unclaimed_input_out_of_the_journal() {
    let (cli, sock, dir) = workspace().await;
    let path = dir.join("alpha.db");
    let args = ["--read-only", "--session", path.to_str().unwrap()];
    let (mut tty, summary) = hold_summary(cli.cmd(args).arg("--fullscreen"), &sock).await;
    let history = SqliteHistory::open(&path).unwrap();
    tty.send("\x03").await;
    tty.until_idle("Turn stopped").await;
    let screen = tty.parser.screen().contents();
    assert!(
        screen.contains("check edge")
            && screen.contains("report later")
            && screen.contains("parked text!")
            && !screen.contains("Follow-up:"),
        "{screen}"
    );
    drop(summary);
    tty.send("\x03/quit\r").await;
    tty.done().await;
    let records = history.page(Seq(0), 128).unwrap();
    // Only the first checkpoint committed. Cancelling the second one must
    // leave the correction retractable and the follow-up unsubmitted.
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
            .count(),
        1
    );
    assert!(
        !records
            .iter()
            .any(|r| matches!(r.entry, Entry::SteerAdmitted { .. }))
    );
    assert_eq!(journal_inputs(&path).last().unwrap(), "continue review");
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("retry review\r").await;
    let (mut next, req) = request(&sock).await;
    assert!(req["messages"].to_string().contains("settled_transcript"));
    say(&mut next, "RETRY_SUMMARY").await;
    let (mut next, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("RETRY_SUMMARY") && messages.contains("retry review"),
        "{messages}"
    );
    for unsent in ["check edge", "report later", "parked text"] {
        assert!(!messages.contains(unsent));
    }
    say(&mut next, "retry checked").await;
    tty.until_idle("retry checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn automatic_cut_preserves_input_across_route_and_session_changes() {
    let (cli, sock, dir) = workspace().await;
    let beta = seeded(
        cli.path(),
        &dir,
        "beta",
        "beta question",
        "beta reply",
        SystemClock::default(),
    )
    .await;
    let path = dir.join("alpha.db");
    let args = ["--read-only", "--session", path.to_str().unwrap()];
    let (mut tty, mut summary) = hold_summary(&mut cli.cmd(args), &sock).await;
    let history = SqliteHistory::open(&path).unwrap();
    say(&mut summary, "CHECKPOINT_83").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("CHECKPOINT_83")
            && messages.contains("continue review")
            && messages.contains("check edge"),
        "{messages}"
    );
    assert!(!messages.contains("report later") && !messages.contains("parked text"));
    say(&mut conn, "edge verified").await;
    let (mut conn, req) = request(&sock).await;
    let last = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"], "report later");
    say(&mut conn, "report ready").await;
    tty.until_idle("report ready").await;
    assert!(tty.parser.screen().contents().contains("parked text!"));
    // Prime command history so Ctrl+R can open the picker over a draft.
    tty.send("\x03/resume\r").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_frame("back at prompt", |s| !s.contains("Sessions · folder"))
        .await;
    tty.send("/model local/other\rcheck new route\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "other");
    assert!(req["messages"].to_string().contains("CHECKPOINT_83"));
    say(&mut conn, "route ready").await;
    tty.until_idle("route ready").await;
    let config = cli.home().join("config.json");
    let valid = fs::read(&config).unwrap();
    fs::write(&config, "{").unwrap();
    tty.send("/reload\rreview before sending\r").await;
    tty.until_frame("rejected reload with editable typeahead", |s| {
        s.contains("config.json") && s.contains("review before sending")
    })
    .await;
    fs::write(config, valid).unwrap();
    recall_command(&mut tty, "/resume").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("beta reply").await;
    assert!(
        !tty.parser
            .screen()
            .contents()
            .contains("review before sending")
    );
    tty.send("/resume\r").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_visible("review before sending").await;
    tty.confirm_draft().await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "other");
    let last = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"], "review before sending");
    assert!(!req["messages"].to_string().contains("beta reply"));
    say(&mut conn, "alpha verified").await;
    tty.until_idle("alpha verified").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(journal_inputs(&beta), ["beta question"]);
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("reopen check\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "other");
    assert!(req["messages"].to_string().contains("CHECKPOINT_83"));
    let tools: Vec<_> = req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(
        tools.contains(&"read")
            && !tools
                .iter()
                .any(|t| matches!(*t, "edit" | "write" | "bash")),
        "{tools:?}"
    );
    let records = history.page(Seq(0), 128).unwrap();
    let inputs = journal_inputs(&path);
    assert_eq!(
        &inputs[8..],
        [
            "continue review",
            "report later",
            "check new route",
            "review before sending",
            "reopen check"
        ]
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::SteerAdmitted { .. }))
            .count(),
        1
    );
    say(&mut conn, "reopen verified").await;
    tty.until_idle("reopen verified").await;
    tty.send("/quit\r").await;
    tty.done().await;
}
