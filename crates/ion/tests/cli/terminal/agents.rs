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

async fn manage(tty: &mut Pty, label: &str, run: &str) {
    tty.send("/agents\r").await;
    tty.until_visible("Active agents").await;
    tty.send(label).await;
    tty.until_frame("one matching agent", |s| {
        s.contains("Active agents (1/1)")
            && s.contains(&format!("› {label} · background"))
            && !s.contains(&format!("{} · {label}", &run[run.len() - 6..]))
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("selected agent", |s| {
        s.contains(label) && s.contains("Steer with a correction")
    })
    .await;
}

#[tokio::test]
async fn foreground_completion_retires_open_controls_without_stopping_the_parent() {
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
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--tools", "+subagent", "--fullscreen"]));
    tty.ready().await;
    tty.send("review\r").await;
    let (mut lead, _) = request(&parent).await;
    let job = json!({"model":"local/worker","prompt":"Check the manifest","tools":[]});
    calls(&mut lead, &[("review", "subagent", job)]).await;
    let (mut child, _) = request(&worker).await;
    tty.send("/agents\r").await;
    tty.until_visible("Check the manifest · foreground").await;
    tty.send("\r").await;
    tty.until_visible("Steer with a correction").await;
    say(&mut child, "Checked the manifest").await;
    let (mut lead, report) = request(&parent).await;
    assert!(
        report["messages"]
            .to_string()
            .contains("Checked the manifest")
    );
    tty.until_visible("Agent unavailable").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("No active agents").await;
    tty.send("\x1b[27u").await;
    say(&mut lead, "Still working independently").await;
    tty.until_idle("Still working independently").await;
    tty.send("/quit\r").await;
    tty.done().await;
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
        "+subagent,+message",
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
    let (mut a, _) = request(&schema).await;
    let (mut b, _) = request(&export).await;
    let (mut c, _) = request(&audit).await;
    let (mut lead, accepted) = request(&parent).await;
    let [first, second, third] = ["schema", "export", "audit"]
        .map(|id| result(&accepted, id)["run"].as_str().unwrap().to_owned());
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
        frame.contains("Prepared export") && frame.contains("3 agents · /agents")
    })
    .await;
    calls(
        &mut a,
        &[(
            "clarify",
            "message",
            json!({"action":"ask","to":"parent","message":"Which exporter and column names?"}),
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
    let reply = json!({"action":"reply","to":first,"question":id,
        "message":format!("Tell {second} to use fruit and count")});
    calls(&mut lead, &[("answer", "message", reply)]).await;
    let (mut a, answer) = request(&schema).await;
    assert_eq!(result(&answer, "clarify")["wait"], "answered");
    assert!(answer["messages"].to_string().contains(&second));
    let (mut lead, _) = request(&parent).await;
    say(&mut lead, "Sent column names").await;
    tty.until_visible("Sent column names").await;
    calls(
        &mut a,
        &[(
            "share",
            "message",
            json!({"action":"send","to":second,"quiet":true,"message":"Header: fruit,count"}),
        )],
    )
    .await;
    let (mut a, ack) = request(&schema).await;
    assert_eq!(result(&ack, "share")["accepted"], true);
    manage(&mut tty, "Check columns", &first).await;
    tty.send("\r").await;
    tty.until_visible("Steer agent").await;
    tty.send("Too late").await;
    say(&mut a, "Shared the header").await;
    let (mut lead, report) = request(&parent).await;
    assert!(report["messages"].to_string().contains("Shared the header"));
    tty.send("\r").await;
    tty.until_frame("unsubmitted correction retained", |s| {
        s.contains("Agent is no longer active") && s.contains("Too late")
    })
    .await;
    tty.send("\x1b[27u\x1b[27u\x1b[27u").await;
    say(&mut lead, "Header confirmed").await;
    tty.until_frame("two remaining", |frame| {
        frame.contains("Header confirmed") && frame.contains("2 agents · /agents")
    })
    .await;

    manage(&mut tty, "Build table", &second).await;
    tty.send("\r").await;
    tty.until_visible("Steer agent · Build table").await;
    tty.send("Include only pear\r").await;
    tty.until_visible("Agent accepted correction").await;
    tty.send("\x12Include only pear").await;
    tty.until_visible("No matches").await;
    tty.send("\x1b[27u").await;
    say(&mut b, "Ready to write").await;
    let (mut b, redirect) = request(&export).await;
    let view = redirect["messages"].to_string();
    for expected in ["Header: fruit,count", "Include only pear"] {
        assert_eq!(view.matches(expected).count(), 1);
    }
    manage(&mut tty, "Audit rows", &third).await;
    let check =
        "echo active > checking; while [ ! -f release ]; do sleep 0.05; done; wc -l data >> late";
    calls(
        &mut c,
        &[("count", "bash", json!({"command":check,"timeout_secs":20}))],
    )
    .await;
    tty.until_visible("bash: echo active").await;
    timeout(WAIT, async {
        while !cli.path().join("checking").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tty.send("\x1b[B\r").await;
    tty.until_visible("Agent stop requested").await;
    let (mut lead, stopped) = request(&parent).await;
    let view = stopped["messages"].to_string();
    assert!(view.contains("child stopped") && !view.contains("Include only pear"));
    fs::write(cli.path().join("release"), "").unwrap();
    say(&mut lead, "Audit cancelled").await;
    tty.until_frame("one remaining", |frame| {
        frame.contains("Audit cancelled") && frame.contains("1 agent · /agents")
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
    tty.send("/agents\r").await;
    tty.until_visible("No active agents").await;
    tty.send("\x1b[27uCheck saved work\r").await;
    let (mut lead, reopened) = request(&parent).await;
    let history = reopened["messages"].to_string();
    assert!(history.contains("Check saved work") && !history.contains("/agents"));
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
