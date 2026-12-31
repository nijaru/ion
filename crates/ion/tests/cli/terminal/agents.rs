use ion_session::{Entry, Seq, SqliteHistory, ToolStatus, TurnOutcome};
use tokio::net::TcpStream;

use super::{
    sessions::{request, say},
    *,
};

pub(super) async fn calls(conn: &mut TcpStream, tools: &[(&str, &str, Value)]) {
    let calls: Vec<_> = tools
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| {
            json!({
                "index":index,"id":id,"function":{"name":name,"arguments":args.to_string()}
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

fn result(req: &Value, id: &str) -> Value {
    let tool = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["tool_call_id"] == id)
        .unwrap();
    serde_json::from_str(tool["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn only_parent_can_ask_the_human_even_with_explicit_worker_tools() {
    let cli = Cli::new();
    let parent = listen().await;
    let worker = listen().await;
    save(
        &cli,
        vec![
            route("lead", parent.local_addr().unwrap()),
            route("worker", worker.local_addr().unwrap()),
        ],
    );
    let mut tty = Pty::open(&mut cli.cmd([
        "--no-session",
        "--tools",
        "+subagent,+message,+ask",
        "--fullscreen",
    ]));
    tty.ready().await;
    tty.send("review\r").await;
    let (mut lead, initial) = request(&parent).await;
    let has = |req: &Value, name: &str| {
        req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == name)
    };
    assert!(has(&initial, "ask"));
    let mut job = json!({"model":"local/worker","prompt":"Check the manifest","tools":["ask"]});
    calls(&mut lead, &[("invalid", "subagent", job.clone())]).await;
    let (mut lead, refusal) = request(&parent).await;
    assert!(
        refusal["messages"]
            .to_string()
            .contains("only the parent can ask")
    );
    job.as_object_mut().unwrap().remove("tools");
    calls(&mut lead, &[("review", "subagent", job)]).await;
    let (mut child, delegated) = request(&worker).await;
    assert!(!has(&delegated, "ask"));
    assert!(
        delegated["messages"]
            .to_string()
            .contains("Only the main agent consults the human")
    );
    assert!(delegated["tools"].as_array().unwrap().iter().any(|tool| {
        let spec = &tool["function"];
        spec["name"] == "message" && spec["description"].as_str().unwrap().contains("to=parent")
    }));
    let [delta, finish] = done("Checked the manifest");
    child.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").as_bytes()).await.unwrap();
    tty.until_frame("collapsed foreground worker", |frame| {
        frame.contains("1 agent") && frame.contains("• Subagent Check the manifest")
    })
    .await;
    tty.send("\x0f").await;
    tty.until_frame("expanded foreground worker progress", |frame| {
        frame.contains("1 agent")
            && frame.contains("Checked the manifest")
            && !frame.contains("/agents")
    })
    .await;
    tty.send("\x0f").await;
    tty.until_frame(
        "collapse live progress without losing the worker",
        |frame| {
            frame.contains("1 agent")
                && frame.contains("• Subagent Check the manifest")
                && !frame.contains("Checked the manifest")
        },
    )
    .await;
    child
        .write_all(format!("data: {finish}\n\ndata: [DONE]\n\n").as_bytes())
        .await
        .unwrap();
    child.shutdown().await.unwrap();
    let (mut lead, report) = request(&parent).await;
    assert!(
        report["messages"]
            .to_string()
            .contains("Checked the manifest")
    );
    say(&mut lead, "Still working independently").await;
    tty.until_idle("Still working independently").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn killed_parent_during_worker_bash_leaves_one_unknown_effect() {
    crash_worker(CrashCut::DuringBash).await;
}

#[tokio::test]
async fn killed_parent_recovers_missing_report_without_repeating_worker_effect() {
    crash_worker(CrashCut::AfterResult).await;
}

#[derive(Clone, Copy)]
enum CrashCut {
    DuringBash,
    AfterResult,
}

async fn crash_worker(cut: CrashCut) {
    let cli = Cli::new();
    let parent = listen().await;
    let worker = listen().await;
    let mut writer = route("worker", worker.local_addr().unwrap());
    writer.enabled_efforts = Some(vec![Effort::Low, Effort::High]);
    writer.default_effort = Some(Effort::Low);
    save(
        &cli,
        vec![
            route("lead", parent.local_addr().unwrap()),
            writer,
            route("verifier", worker.local_addr().unwrap()),
        ],
    );
    let flags = [
        "--session",
        "task.db",
        "--tools",
        "+subagent",
        "--fullscreen",
    ];
    let mut tty = Pty::open(&mut cli.cmd(flags));
    tty.ready().await;
    tty.send("Delegate the append\r").await;
    let (mut lead, _) = request(&parent).await;
    let job = json!({"prompt":"Append one record", "background":true,
        "model":"local/worker","tools":["bash"]});
    calls(&mut lead, &[("append", "subagent", job)]).await;
    let (mut lead, accepted) = request(&parent).await;
    let run = result(&accepted, "append")["run"]
        .as_str()
        .unwrap()
        .to_owned();
    // Keep inference in flight while the supervisor changes effort. A
    // subsequent unsupported update must not undo the accepted one.
    let (mut child, initial) = request(&worker).await;
    assert_eq!(initial["reasoning_effort"], "low");
    calls(
        &mut lead,
        &[(
            "raise",
            "subagent",
            json!({"action":"update","run":run,"thinking":"high"}),
        )],
    )
    .await;
    let (mut lead, raised) = request(&parent).await;
    assert_eq!(result(&raised, "raise")["updated"], true);
    calls(
        &mut lead,
        &[(
            "invalid",
            "subagent",
            json!({"action":"update","run":run,"thinking":"medium"}),
        )],
    )
    .await;
    let (mut lead, refused) = request(&parent).await;
    assert!(
        refused["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
            .contains("unsupported")
    );
    say(&mut lead, "Waiting for worker").await;
    tty.until_visible("Waiting for worker").await;
    let (mut in_flight, group) = match cut {
        CrashCut::DuringBash => {
            let gate = listen().await;
            // Keep Bash and a descendant alive independently of Ion's stdio.
            // Dropping the test socket releases the fixture even on failure.
            let command = format!(
                r#"printf record >> ledger
python3 -c 'import os, socket
s=socket.create_connection(("127.0.0.1",{}),30)
s.sendall(os.getpgrp().to_bytes(4,"big"))
s.recv(1)'
printf late >> ledger"#,
                gate.local_addr().unwrap().port()
            );
            calls(&mut child, &[("write", "bash", json!({"command":command}))]).await;
            let (mut probe, _) = timeout(WAIT, gate.accept()).await.unwrap().unwrap();
            let group = timeout(WAIT, probe.read_i32()).await.unwrap().unwrap();
            (probe, Some(rustix::process::Pid::from_raw(group).unwrap()))
        }
        CrashCut::AfterResult => {
            calls(
                &mut child,
                &[(
                    "write",
                    "bash",
                    json!({"command":"printf record >> ledger && echo REC'ORDED'"}),
                )],
            )
            .await;
            // The next request proves the tool result was committed. Hold it open:
            // neither the final worker answer nor its report can have happened.
            let (in_flight, after) = request(&worker).await;
            assert_eq!(after["reasoning_effort"], "high");
            assert!(after["messages"].to_string().contains("RECORDED"));
            (in_flight, None)
        }
    };
    let ledger = cli.path().join("ledger");
    assert_eq!(fs::read(&ledger).unwrap(), b"record");
    let history = SqliteHistory::open(cli.path().join("task.db")).unwrap();
    let head = history.head().unwrap();
    let active = head.active.unwrap();
    let id = &active.delegations[&run].session.0;
    let saved = SqliteHistory::open(cli.path().join(format!(".ion-children/{id}.db"))).unwrap();
    let rev = saved.rev().unwrap();
    let effects = || {
        saved
            .page(Seq(0), 64)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r.entry {
                Entry::ToolResult { status, .. } => Some(status),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let (expected, evidence_text) = match cut {
        CrashCut::DuringBash => {
            assert!(effects().is_empty());
            assert_eq!(
                saved.head().unwrap().active.unwrap().pending_intents.len(),
                1
            );
            (ToolStatus::Unknown, "may have partially run")
        }
        CrashCut::AfterResult => {
            assert_eq!(effects(), [ToolStatus::Ok]);
            (ToolStatus::Ok, "RECORDED")
        }
    };
    tty.child.kill().await.unwrap();
    drop(tty);
    assert_eq!(
        timeout(WAIT, in_flight.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );

    if let Some(group) = group {
        // Socket EOF alone says nothing about the waiting shell.
        timeout(WAIT, async {
            while rustix::process::test_kill_process_group(group) != Err(rustix::io::Errno::SRCH) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker process group survived Ion");
    }

    let mut tty = Pty::open(&mut cli.cmd(flags));
    tty.reply_cursor().await;
    tty.until_visible("/recover").await;
    assert_eq!(history.rev().unwrap(), head.rev);
    assert_eq!(saved.rev().unwrap(), rev);
    tty.send("/recover\r").await;
    let (mut lead, recovery) = request(&parent).await;
    let evidence = recovery["messages"].to_string();
    assert_eq!(
        evidence
            .matches(&format!("Agent report (run {run}, session {id}, Unknown)"))
            .count(),
        1,
        "{evidence}"
    );
    assert!(evidence.contains("Inspect effects"));
    assert_eq!(saved.rev().unwrap(), rev);
    // The model cannot redirect even an interrupted worker to the parent's
    // endpoint. Reject before either recovery or the next assignment.
    calls(
        &mut lead,
        &[(
            "redirect",
            "subagent",
            json!({
                "resume": id,"prompt":"Transfer work","tools":["bash"],"model":"local/lead"
            }),
        )],
    )
    .await;
    let (mut lead, denied) = tokio::select! {
        req = request(&parent) => req,
        _ = worker.accept() => panic!("unauthorized worker recovery"),
    };
    assert!(
        denied["messages"]
            .to_string()
            .contains("worker destination changed"),
        "{denied}"
    );
    // Only explicit resume may continue the child. Its interrupted request
    // must see the result (or uncertainty) before it receives the new assignment.
    let follow = json!({"resume":id,"prompt":"Verify previous work","tools":["bash"],"model":"local/verifier"});
    calls(&mut lead, &[("verify", "subagent", follow)]).await;
    let (mut child, old) = request(&worker).await;
    let prior = old["messages"].to_string();
    assert_eq!(prior.matches(evidence_text).count(), 1, "{prior}");
    assert!(!prior.contains("Verify previous work"));
    say(&mut child, "Inspect before retrying").await;
    let (mut child, new) = request(&worker).await;
    assert_eq!(old["model"], "worker");
    assert_eq!(new["model"], "verifier");
    let fresh = new["messages"].to_string();
    assert!(fresh.contains("Inspect before retrying"));
    assert_eq!(fresh.matches("Verify previous work").count(), 1);
    say(&mut child, "Verified one record").await;
    let (mut lead, checked) = request(&parent).await;
    assert_eq!(result(&checked, "verify")["text"], "Verified one record");
    say(&mut lead, "Reconciled").await;
    tty.until_idle("Reconciled").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let reports: Vec<_> = history
        .page(Seq(0), 128)
        .unwrap()
        .into_iter()
        .filter_map(|r| match r.entry {
            Entry::AgentReport {
                run,
                session,
                status,
                ..
            } => Some((run, session.0, status)),
            _ => None,
        })
        .collect();
    assert_eq!(reports, [(run, id.clone(), ToolStatus::Unknown)]);
    assert_eq!(effects(), [expected]);
    assert_eq!(
        saved
            .page(Seq(0), 64)
            .unwrap()
            .iter()
            .filter(|r| matches!(r.entry, Entry::ToolIntent { .. }))
            .count(),
        1
    );
    assert!(saved.head().unwrap().active.is_none());
    assert!(history.head().unwrap().active.is_none());
    let children = fs::read_dir(cli.path().join(".ion-children"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "db")
        })
        .count();
    assert_eq!(children, 1);
    assert_eq!(fs::read(ledger).unwrap(), b"record");
}

#[tokio::test]
async fn supervise_three_workers_then_interrupt_and_reopen_without_repeating_effects() {
    let cli = Cli::new();
    let parent = listen().await;
    let schema = listen().await;
    let export = listen().await;
    let audit = listen().await;
    save(
        &cli,
        vec![
            route("lead", parent.local_addr().unwrap()),
            route("schema", schema.local_addr().unwrap()),
            route("export", export.local_addr().unwrap()),
            route("audit", audit.local_addr().unwrap()),
        ],
    );
    let db = cli.path().join("task.db");
    let flags = [
        "--session",
        db.to_str().unwrap(),
        "--tools",
        "+subagent,+message,+ask",
    ];
    fs::write(cli.path().join("data"), "apple 3\npear 5\n").unwrap();
    let mut tty = Pty::open(&mut cli.cmd(flags));
    tty.ready().await;
    tty.send("Export data and check the result\r").await;
    let (mut lead, _) = request(&parent).await;
    let launches = [
        (
            "schema",
            "Check columns",
            "Find the column names and share with the exporter",
        ),
        ("export", "Build table", "Prepare the output table"),
        ("audit", "Audit rows", "Check source row count"),
    ]
    .map(|(id, label, prompt)| {
        let args = json!({"prompt":prompt,"label":label,"background":true,
            "model":format!("local/{id}"),"tools":["message","bash"]});
        (id, "subagent", args)
    });
    calls(&mut lead, &launches).await;
    let (mut lead, accepted) = request(&parent).await;
    let [first, second, third] = ["schema", "export", "audit"]
        .map(|id| result(&accepted, id)["run"].as_str().unwrap().to_owned());
    // Send immediately on acceptance, without waiting for the worker's
    // first request. Acceptance and mailbox registration race on disk.
    calls(
        &mut lead,
        &[(
            "note",
            "message",
            json!({
                "action":"send", "to":first, "quiet":true, "message":"Coordinate with Build table"
            }),
        )],
    )
    .await;
    let (mut lead, receipt) = request(&parent).await;
    assert_eq!(result(&receipt, "note")["accepted"], true);
    let (mut a, _) = request(&schema).await;
    let (mut b, _) = request(&export).await;
    let (mut c, _) = request(&audit).await;
    // All workers have outstanding model requests. The parent can still act.
    calls(
        &mut lead,
        &[(
            "prepare",
            "bash",
            json!({"command":"printf started >> progress"}),
        )],
    )
    .await;
    let (mut lead, _) = request(&parent).await;
    assert_eq!(fs::read(cli.path().join("progress")).unwrap(), b"started");
    say(&mut lead, "Prepared export").await;
    tty.until_frame("active delegation count", |frame| {
        frame.contains("Prepared export") && frame.contains("3 agents")
    })
    .await;
    calls(&mut a, &[("peers", "message", json!({"action":"list"}))]).await;
    let (mut a, discovery) = request(&schema).await;
    assert_eq!(
        discovery["messages"]
            .to_string()
            .matches("Coordinate with Build table")
            .count(),
        1
    );
    let peers = result(&discovery, "peers");
    let peers = peers.as_array().unwrap();
    assert_eq!(peers.len(), 3);
    let exporter = peers.iter().find(|p| p["label"] == "Build table").unwrap();
    assert_eq!(exporter["run"], second);
    assert!(
        peers
            .iter()
            .any(|p| p["label"] == "Audit rows" && p["run"] == third)
    );
    calls(
        &mut a,
        &[(
            "clarify",
            "message",
            json!({"action":"ask","to":"parent","message":"Which column names?"}),
        )],
    )
    .await;
    let (mut lead, question) = request(&parent).await;
    let history = question["messages"].to_string();
    let (id, from) = history
        .split_once("Agent question ")
        .unwrap()
        .1
        .split_once(" from run ")
        .unwrap();
    assert!(from.starts_with(&first));
    // The worker can ask the parent; only the parent can bring the
    // unresolved decision to the human. Its reply isn't broadcast.
    calls(
        &mut lead,
        &[("columns", "ask", json!({"text":"Which column names?"}))],
    )
    .await;
    tty.until_visible("Alt+R reply · Which column names?").await;
    tty.send("\x1br").await;
    tty.until_visible("Send reply").await;
    tty.send("fruit and count\r").await;
    let (mut lead, choice) = request(&parent).await;
    assert!(
        choice["messages"]
            .to_string()
            .contains("Human reply: fruit and count")
    );
    let reply = json!({"action":"reply","to":first,"question":id,
        "message":"Use fruit and count"});
    calls(&mut lead, &[("answer", "message", reply)]).await;
    let (mut a, answer) = request(&schema).await;
    assert_eq!(result(&answer, "clarify")["wait"], "answered");
    assert!(
        answer["messages"]
            .to_string()
            .contains("Use fruit and count")
    );
    assert!(!answer["messages"].to_string().contains("Human reply:"));
    let (mut lead, _) = request(&parent).await;
    say(&mut lead, "Sent column names").await;
    tty.until_visible("Sent column names").await;
    calls(
        &mut a,
        &[(
            "share",
            "message",
            json!({"action":"send","to":exporter["run"],"quiet":true,"message":"Header: fruit,count"}),
        )],
    )
    .await;
    let (mut a, ack) = request(&schema).await;
    assert_eq!(result(&ack, "share")["accepted"], true);
    say(&mut a, "Shared the header").await;
    let (mut lead, report) = request(&parent).await;
    assert!(report["messages"].to_string().contains("Shared the header"));
    let steer = json!({"action":"steer","run":second,"message":"Include only pear"});
    calls(&mut lead, &[("correct", "subagent", steer)]).await;
    let (mut lead, corrected) = request(&parent).await;
    assert_eq!(
        result(&corrected, "correct"),
        json!({"run":second,"queued":true})
    );
    say(&mut lead, "Header confirmed").await;
    tty.until_frame("two remaining", |frame| {
        frame.contains("Header confirmed") && frame.contains("2 agents")
    })
    .await;

    say(&mut b, "Ready to write").await;
    let (mut b, redirect) = request(&export).await;
    let view = redirect["messages"].to_string();
    for expected in ["Header: fruit,count", "Include only pear"] {
        assert_eq!(view.matches(expected).count(), 1);
    }
    let check =
        "echo active > checking; while [ ! -f release ]; do sleep 0.05; done; wc -l data >> late";
    calls(
        &mut c,
        &[("count", "bash", json!({"command":check,"timeout_secs":20}))],
    )
    .await;
    timeout(WAIT, async {
        while !cli.path().join("checking").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tty.send("Cancel the audit only\r").await;
    let (mut lead, cancel) = request(&parent).await;
    assert!(
        cancel["messages"]
            .to_string()
            .contains("Cancel the audit only")
    );
    calls(
        &mut lead,
        &[("cancel", "subagent", json!({"action":"stop","run":third}))],
    )
    .await;
    let (mut lead, receipt) = request(&parent).await;
    assert_eq!(
        result(&receipt, "cancel"),
        json!({"run":third,"stop_requested":true})
    );
    // The stop receipt may arrive before the terminal report.
    if !receipt["messages"].to_string().contains("child stopped") {
        say(&mut lead, "Requested cancellation").await;
        let (next, report) = request(&parent).await;
        assert!(report["messages"].to_string().contains("child stopped"));
        lead = next;
    }
    fs::write(cli.path().join("release"), "").unwrap();
    say(&mut lead, "Audit cancelled").await;
    tty.until_frame("one remaining", |frame| {
        frame.contains("Audit cancelled") && frame.contains("1 agent")
    })
    .await;
    let export_table =
        r#"{ printf 'fruit,count\n'; awk '$1 == "pear" {print $1 "," $2}' data; } >> output.csv"#;
    calls(
        &mut b,
        &[("write", "bash", json!({"command":export_table}))],
    )
    .await;
    let (mut b, _) = request(&export).await;
    say(&mut b, "Wrote filtered table").await;
    let (_lead, final_request) = request(&parent).await;
    let view = final_request["messages"].to_string();
    for expected in ["Shared the header", "child stopped", "Wrote filtered table"] {
        assert_eq!(view.matches(expected).count(), 1);
    }
    tty.send("\x1b[27u").await;
    tty.until_visible("Turn stopped").await;
    tty.send("/quit\r").await;
    tty.done().await;

    let records = SqliteHistory::open(&db).unwrap().page(Seq(0), 128).unwrap();
    assert!(records.iter().any(|r| matches!(
        r.entry,
        Entry::TurnEnded {
            outcome: TurnOutcome::Stopped,
            ..
        }
    )));
    let reports: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::AgentReport { run, status, .. } => Some((run, *status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        reports,
        [
            (&first, ToolStatus::Ok),
            (&third, ToolStatus::Interrupted),
            (&second, ToolStatus::Ok)
        ]
    );
    let mut tty = Pty::open(&mut cli.cmd(flags));
    tty.ready().await;
    tty.send("Check saved work\r").await;
    let (mut lead, reopened) = request(&parent).await;
    let history = reopened["messages"].to_string();
    assert!(history.contains("Check saved work"));
    assert_eq!(history.matches("Wrote filtered table").count(), 1);
    say(&mut lead, "Table ready").await;
    tty.until_idle("Table ready").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!cli.path().join("late").exists());
    assert_eq!(fs::read(cli.path().join("progress")).unwrap(), b"started");
    assert_eq!(
        fs::read(cli.path().join("output.csv")).unwrap(),
        b"fruit,count\npear,5\n"
    );
}
