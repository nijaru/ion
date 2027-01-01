use ion_agent::ToolOutcome;
use ion_harness::BashTool;

use super::*;

#[test]
fn empty_stdin_records_close_input_in_both_control_labels() {
    let facts = BashTool::default().facts(&json!({"command_id":"job", "stdin":""}));
    assert_eq!(
        facts,
        ion_session::ToolFacts::Control {
            id: "job".into(),
            target: "close input job".into(),
            operator_label: "Command job · close input".into()
        }
    );
}

#[tokio::test]
async fn bash_describes_launch_stdin_and_limits_input_by_utf8_bytes() {
    let bash = BashTool::default();
    let props = &bash.spec().schema["properties"];
    let wait = props["yield_ms"]["description"].as_str().unwrap();
    for term in ["/dev/null", "EOF", "pipe", "command_id", "stdin"] {
        assert!(wait.contains(term), "{wait}");
    }
    let input = &props["stdin"];
    assert!(input.get("maxLength").is_none());
    assert!(
        input["description"]
            .as_str()
            .unwrap()
            .contains("65536 UTF-8 bytes")
    );

    let dir = tempdir().unwrap();
    let err = bash
        .execute(
            json!({"command_id":"job", "stdin":"é".repeat(32_769)}),
            ctx(dir.path(), 1024),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArgs(msg) if msg.contains("65536 UTF-8 bytes")));
    let out = bash
        .execute(
            json!({"command":"read line || printf EOF", "timeout_secs":3}),
            ctx(dir.path(), 1024),
        )
        .await
        .unwrap();
    assert_eq!(out.model_view, "EOF");
}

#[tokio::test]
async fn bash_detaches_from_the_controlling_terminal() {
    let dir = tempdir().unwrap();
    let command = "exec python3 -c 'import os; assert os.getsid(0) == os.getpid() == os.getpgrp()'";
    let out = BashTool::default()
        .execute(json!({"command": command}), ctx(dir.path(), 1024))
        .await
        .unwrap();
    assert!(!out.is_error(), "{}", out.model_view);
}

#[tokio::test]
async fn bash_times_out_and_cancel_reaps() {
    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process},
    };

    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::new(cwd.into());
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        bash.execute(
            json!({
                "command":"printf '%s' $$ > timed; exec sleep 30", "timeout_secs": 0.5
            }),
            ctx(cwd, 1024),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(out.outcome, ToolOutcome::Failure);
    assert!(out.model_view.contains("Command timed out after 0.5s."));
    assert!(out.model_view.contains("partial effects"));
    assert!(out.model_view.contains("timeout_secs"));
    assert!(out.model_view.contains("[Partial output]"));
    assert!(!out.capture.unwrap().complete);
    let pid = |name| {
        std::fs::read_to_string(cwd.join(name))
            .unwrap()
            .parse::<i32>()
            .unwrap()
    };
    assert_eq!(
        test_kill_process(Pid::from_raw(pid("timed")).unwrap()),
        Err(Errno::SRCH)
    );

    let ctx = ctx(cwd, 1024);
    let cancel = ctx.cancel.clone();
    let run = bash.execute(
        json!({"command":"printf '%s' $$ > running; exec sleep 30"}),
        ctx,
    );
    let signal = async {
        loop {
            if std::fs::read_to_string(cwd.join("running")).is_ok_and(|s| !s.is_empty()) {
                cancel.cancel();
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (out, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, signal) })
            .await
            .unwrap();
    let out = out.unwrap();
    assert_eq!(out.outcome, ToolOutcome::Interrupted);
    assert!(out.model_view.contains("cancelled"));
    assert_eq!(
        test_kill_process(Pid::from_raw(pid("running")).unwrap()),
        Err(Errno::SRCH)
    );
}

#[tokio::test]
async fn command_text_cannot_report_a_stop() {
    let dir = tempdir().unwrap();
    for (exit, expected) in [(0, ToolOutcome::Success), (130, ToolOutcome::Failure)] {
        let out = BashTool::default()
            .execute(
                json!({"command":format!("echo 'Command cancelled.'; exit {exit}")}),
                ctx(dir.path(), 1024),
            )
            .await
            .unwrap();
        assert!(out.model_view.contains("Command cancelled."));
        assert_eq!(out.outcome, expected);
    }
}

#[tokio::test]
async fn bash_capture_keeps_exact_bytes_and_prioritizes_stderr() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::new(cwd.into());
    let out = bash.execute(json!({
        "command":"printf 'important diagnostic\n' >&2; printf 'HEAD'; head -c 100000 /dev/zero; printf 'TAIL'; exit 3"
    }), ctx(cwd, 128)).await.unwrap();
    assert!(out.is_error());
    assert!(out.model_view.contains("important diagnostic"));
    assert!(out.model_view.len() <= 128);
    if let Some(path) = spill(&out.model_view) {
        std::fs::remove_file(path).unwrap();
    }
    use std::io::{Read, Seek};

    let mut capture = out.capture.unwrap();
    capture.file.rewind().unwrap();
    let mut raw = Vec::new();
    capture.file.read_to_end(&mut raw).unwrap();
    assert_eq!(capture.bytes, raw.len());
    assert_eq!(raw.len(), 100_029);
    assert_eq!(raw.iter().filter(|&&b| b == 0).count(), 100_000);
    assert!(
        capture.complete,
        "all bytes captured but EOF not observed: {:?}",
        out.model_view
    );
}

#[tokio::test]
async fn bash_artifact_caps_follow_storage_without_losing_preview_tail() {
    use ion_agent::Notice;
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let cwd = dir.path();
    for (in_memory, mib) in [(true, 2), (false, 32)] {
        let bytes = mib * 1024 * 1024;
        let rt = Runtime::builder(
            ScriptedProvider::new([
                calls(vec![call(
                    "a",
                    "bash",
                    json!({"command": format!("head -c {bytes} /dev/zero; printf END")}),
                )]),
                say("done"),
            ]),
            model(),
        )
        .tools(vec![Arc::new(BashTool::new(cwd.into()))])
        .build()
        .unwrap();
        let s = if in_memory {
            rt.open_memory().await.unwrap()
        } else {
            rt.open_or_create(cwd.join("capture.db")).await.unwrap()
        };
        let mut observer = s.observe();
        assert_eq!(s.prompt("capture").await.unwrap().text, "done");
        let span = loop {
            let event = tokio::time::timeout(Duration::from_secs(3), observer.recv())
                .await
                .unwrap()
                .unwrap();
            if let Notice::Committed(rec) = event
                && let Entry::ToolResult {
                    artifact,
                    model_view,
                    ..
                } = rec.entry
            {
                assert!(model_view.ends_with("END"));
                assert!(
                    model_view.contains("Partial output:") && !model_view.contains("Full output")
                );
                let path = spill(&model_view).unwrap();
                assert_eq!(std::fs::metadata(path).unwrap().len(), bytes as u64);
                std::fs::remove_file(path).unwrap();
                break artifact.unwrap();
            }
        };
        assert!(!span.complete);
        assert_eq!(span.bytes, bytes as u64);
        let mut hash = Sha256::new();
        let buf = [0_u8; 64 * 1024];
        for _ in 0..bytes / buf.len() {
            hash.update(buf);
        }
        assert_eq!(span.sha256, <[u8; 32]>::from(hash.finalize()));
        if !in_memory {
            assert_eq!(
                s.history()
                    .unwrap()
                    .artifact_slice(&span.id, 65_530, 20)
                    .unwrap(),
                [0; 20],
            );
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn bash_scrubs_provider_credentials() {
    const CHILD: &str = "ION_BASH_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "bash::bash_scrubs_provider_credentials"])
            .env(CHILD, "fixture")
            .env("OPENAI_API_KEY", "builtin-secret")
            .env("CUSTOM_ROUTE_KEY", "route-secret")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    let dir = tempdir().unwrap();
    let tool = BashTool::with_scrub_env(dir.path().into(), vec!["CUSTOM_ROUTE_KEY".into()]);
    let out = tool.execute(
        json!({"command": "test -z \"${OPENAI_API_KEY+x}${CUSTOM_ROUTE_KEY+x}\" && test \"$ION_BASH_TEST_CHILD\" = fixture"}),
        ctx(dir.path(), 1024),
    ).await.unwrap();
    assert!(!out.is_error(), "{}", out.model_view);
}

#[tokio::test]
async fn leader_exit_terminates_background_members_that_hold_the_pipes() {
    let dir = tempdir().unwrap();
    let tool = BashTool::default();
    let args = json!({"command":"sleep 30 & printf 'leader done\\n'"});
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        tool.execute(args, ctx(dir.path(), 1024)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.is_error());
    assert!(out.model_view.contains("leader done"));
}

pub(super) fn spill(view: &str) -> Option<&std::path::Path> {
    let (_, rest) = view
        .split_once("Full output: ")
        .or_else(|| view.split_once("Partial output: "))?;
    Some(std::path::Path::new(rest.split_once("]\n")?.0))
}

#[tokio::test]
async fn reopened_spill_requires_current_read_access_and_a_live_file() {
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let db = dir.path().join("session.db");
    let script = ScriptedProvider::new([
        calls(vec![call(
            "capture",
            "bash",
            json!({
                "command":"printf '%080000d\\n' 0; printf 'buried evidence\\n'; printf '%080000d\\n' 0"
            }),
        )]),
        say("captured"),
    ]);
    let s = Runtime::builder(script, model())
        .cwd(dir.path())
        .tools(ion_harness::tools())
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    s.prompt("capture").await.unwrap();
    let (path, span) = s
        .page(Seq(0), 64)
        .await
        .unwrap()
        .into_iter()
        .find_map(|r| match r.entry {
            Entry::ToolResult {
                model_view,
                artifact: Some(span),
                ..
            } => {
                assert!(!model_view.contains("buried evidence"));
                Some((
                    tempfile::TempPath::try_from_path(spill(&model_view).unwrap()).unwrap(),
                    span,
                ))
            }
            _ => None,
        })
        .unwrap();
    assert!(span.complete);
    s.close().await.unwrap();

    // Read-only presets still allow host reads. Remove read itself, then
    // restore it after the temporary copy has expired.
    for allowed in [false, true] {
        if allowed {
            std::fs::remove_file(&path).unwrap();
        } else {
            assert_eq!(
                &std::fs::read(&path).unwrap()[80001..80017],
                b"buried evidence\n"
            );
        }
        let script = Arc::new(ScriptedProvider::new([
            calls(vec![call(
                if allowed { "expired" } else { "denied" },
                "read",
                json!({"path":path.to_str().unwrap(),"offset":2,"limit":1}),
            )]),
            say("done"),
        ]));
        let tool: Arc<dyn Tool> = if allowed {
            Arc::new(ReadTool::default())
        } else {
            Arc::new(ion_harness::LsTool::default())
        };
        let s = Runtime::builder(script.clone(), model())
            .cwd(dir.path())
            .tools(vec![tool])
            .build()
            .unwrap()
            .open_existing(&db)
            .await
            .unwrap();
        assert_eq!(s.prompt("retrieve").await.unwrap().text, "done");
        let reqs = script.requests();
        assert_eq!(reqs[0].tools.iter().any(|t| t.name == "read"), allowed);
        let [
            ContentPart::ToolResult {
                is_error: true,
                text,
                ..
            },
        ] = &reqs[1].messages.last().unwrap().parts[..]
        else {
            panic!("expected failed read");
        };
        assert!(!text.contains("buried evidence"));
        assert!(
            text.contains(if allowed {
                "os error 2"
            } else {
                "unknown tool"
            }),
            "{text}"
        );
        assert_eq!(
            s.artifact_slice(span.id.clone(), 80001, 16).await.unwrap(),
            b"buried evidence\n"
        );
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn bash_accepts_bashisms_and_reports_missing_cwd_and_empty_output() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::default();
    let out = bash.execute(json!({"command": "set -o pipefail; xs=(zero one); [[ ${xs[1]} = one ]] && cat <(printf '%s' \"bash works\")"}), ctx(cwd, 1024)).await.unwrap();
    assert_eq!(out.model_view, "bash works");
    assert!(!out.is_error());
    let out = bash
        .execute(json!({"command":":"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "(no output)");
    let cwd = cwd.join("missing");
    let err = bash
        .execute(json!({"command":"false"}), ctx(&cwd, 1024))
        .await
        .unwrap_err();
    assert!(err.to_string().contains(&format!(
        "Working directory does not exist: {}",
        cwd.display()
    )));
}

#[tokio::test]
async fn bash_distinguishes_a_file_from_a_missing_working_directory() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    for cwd in [file.join("child"), file] {
        let err = BashTool::default()
            .execute(json!({"command":"false"}), ctx(&cwd, 1024))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(&format!(
                "Working directory is not a directory: {}",
                cwd.display()
            )),
            "{err}"
        );
    }
}

#[tokio::test]
async fn bash_spills_full_output_on_line_or_byte_truncation() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::default();
    for (command, notice, want_tail) in [
        (
            "awk 'BEGIN { for (i=1;i<=2500;i++) print i }'",
            "[Showing lines 501-2500 of 2500 (2000 line limit).",
            "2500\n",
        ),
        (
            "awk 'BEGIN { for (i=1;i<=200;i++) for (j=0;j<100;j++) printf \"🦀\"; print \"\" }'; printf 'tail\n'",
            "[Showing lines 2-2 of 2 (16384 byte limit).",
            "tail\n",
        ),
    ] {
        let out = bash
            .execute(json!({"command":command}), ctx(cwd, 50 * 1024))
            .await
            .unwrap();
        let view = &out.model_view;
        let path = spill(view).unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(view.starts_with(notice), "{:?}", view.lines().next());
        assert!(view.ends_with(want_tail) && raw.ends_with(want_tail));
        assert!(view.len() <= 50 * 1024 && view.lines().count() <= 2001);
        assert!(!view.contains('\u{fffd}'));
        assert!(raw.len() > view.len() || raw.lines().count() > view.lines().count());
    }
}

#[tokio::test]
async fn successful_checks_use_one_preview_budget_and_preserve_the_full_log() {
    let dir = tempdir().unwrap();
    for count in [100, 700, 9000] {
        let line = "allocation: checked all service levels";
        let command =
            format!("awk 'BEGIN {{ for(i=0;i<{count};i++) print \"{line}\"; print \"PASS\" }}'");
        let out = BashTool::default()
            .execute(json!({"command":command}), ctx(dir.path(), 50 * 1024))
            .await
            .unwrap();
        let full = format!("{}PASS\n", format!("{line}\n").repeat(count));
        if full.len() <= 16 * 1024 {
            assert_eq!(out.model_view, full);
            assert!(!out.truncated);
        } else {
            assert!(out.truncated && out.model_view.ends_with("PASS\n"));
            let path = spill(&out.model_view).unwrap();
            let raw = std::fs::read_to_string(path).unwrap();
            std::fs::remove_file(path).unwrap();
            assert_eq!(raw, full);
            assert!(
                out.model_view.len() <= 16 * 1024,
                "{}",
                out.model_view.len()
            );
        }
    }
}

#[tokio::test]
async fn bash_keeps_the_long_line_before_trailing_blank_lines() {
    let dir = tempdir().unwrap();
    for ending in ["\n\n", "\r\n\r\n", "\n \t\n\n"] {
        let out = BashTool::default()
            .execute(
                json!({"command": format!("printf 'first\\n%60000sEND{ending}' x")}),
                ctx(dir.path(), 50 * 1024),
            )
            .await
            .unwrap();
        let view = out.model_view;
        let path = spill(&view).unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(raw, format!("first\n{:>60000}END{ending}", "x"));
        assert!(view.len() <= 50 * 1024);
        assert!(
            view.ends_with(&format!("xEND{ending}")),
            "{:?}",
            view.lines().next()
        );
        assert!(view.starts_with("[Showing tail of line 2 of "));
    }
}

#[tokio::test]
async fn bash_preserves_the_end_of_a_single_long_diagnostic() {
    let dir = tempdir().unwrap();
    let bash = BashTool::default();
    for cap in [512, 80] {
        let out = bash
            .execute(
                json!({
                    "command":"printf '%4096sFINAL ERROR\\n' '' >&2; exit 1"
                }),
                ctx(dir.path(), cap),
            )
            .await
            .unwrap();
        let view = &out.model_view;
        if let Some(path) = spill(view) {
            assert!(
                std::fs::read_to_string(path)
                    .unwrap()
                    .ends_with("FINAL ERROR\n")
            );
            std::fs::remove_file(path).unwrap();
        }
        assert!(out.is_error() && view.len() <= cap);
        assert!(view.ends_with("FINAL ERROR\n"), "{view}");
        assert!(
            view.contains("tail of line 1") || view.contains("[Truncated]"),
            "{view}"
        );
    }
}

#[tokio::test]
async fn bash_focuses_buried_failures_and_read_recovers_the_omitted_context() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    for (redirect, count, failure, detail) in [
        (
            " >&2",
            3000,
            "error[E0308]: mismatched types",
            " --> src/lib.rs:27:8",
        ),
        (
            "",
            180,
            "thread 'math::sum' panicked at src/math.rs:9:3:",
            "assertion failed: x > 0",
        ),
    ] {
        let command = format!(
            r#"{{
            echo 'building'
            echo 'test math::sum ... FAILED'
            awk 'BEGIN {{for(i=0;i<{count};i++) print "building dependency", i}}'
            printf '\033[31m%s\033[0m\n%s\n' "{failure}" "{detail}"
            printf '  expected 界\n  found 🦀\n  |\n  |\n  |\n  omitted evidence\n'
            awk 'BEGIN {{for(i=0;i<{count};i++) print "cleanup", i}}'
            echo 'finished cleanup'
        }}{redirect}; exit 7"#
        );
        let out = BashTool::default()
            .execute(json!({"command":command}), ctx(cwd, 50 * 1024))
            .await
            .unwrap();
        let view = &out.model_view;
        let path = spill(view).unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        let offset = count + 3;
        let page = ReadTool::default()
            .execute(
                json!({"path":path,"offset":offset,"limit":12}),
                ctx(cwd, 2048),
            )
            .await
            .unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(out.is_error() && out.truncated && view.contains("exit status: 7"));
        assert!(view.len() <= 4096 && view.ends_with("finished cleanup\n"));
        assert!(
            view.contains(&format!("offset={offset} limit=12")),
            "{view}"
        );
        assert_eq!(view.matches(failure).count(), 1);
        assert!(view.contains("[… tail …]"));
        assert!(view.contains(detail) && view.contains("found 🦀"));
        assert!(!view.contains("omitted evidence") && !view.contains('\x1b'));
        assert_eq!(
            raw.lines().nth(offset - 1).unwrap(),
            format!("\x1b[31m{failure}\x1b[0m")
        );
        assert!(page.model_view.contains("omitted evidence") && page.model_view.contains(failure));
        assert!(!page.model_view.contains("finished cleanup"));
    }
}

#[tokio::test]
async fn buried_traceback_points_back_to_the_innermost_frame() {
    let dir = tempdir().unwrap();
    let command = r#"{
        echo 'Traceback (most recent call last):'
        echo '  File "main.py", line 3, in <module>'
        echo '    parse()'
        echo '  File "parser.py", line 42, in parse'
        echo '    int("x")'
        echo '    ^^^^^^^^'
        echo 'ValueError: invalid literal'
        awk 'BEGIN {for(i=0;i<200;i++) print "cleaning", i}'
    } >&2; exit 1"#;
    let out = BashTool::default()
        .execute(json!({"command":command}), ctx(dir.path(), 4096))
        .await
        .unwrap();
    let view = &out.model_view;
    let path = spill(view).unwrap();
    let raw = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    let frame = raw.lines().nth(3).unwrap();
    assert!(out.is_error() && out.truncated);
    assert_eq!(view.matches(frame).count(), 1, "{view}");
    assert!(view.contains("offset=4 limit=12"), "{view}");
    assert_eq!(view.matches("ValueError: invalid literal").count(), 1);
    assert!(view.ends_with("cleaning 199\n"));
}

#[tokio::test]
async fn bash_truncated_failures_preserve_diagnostics_once() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::default();
    let out = bash.execute(json!({
        "command":"printf 'first diagnostic\n' >&2; awk 'BEGIN { for (i=1;i<=2400;i++) print i }'; printf 'last\\001 diagnostic\n' >&2; exit 3"
    }), ctx(cwd, 50 * 1024)).await.unwrap();
    assert!(out.is_error());
    let view = &out.model_view;
    assert_eq!(view.matches("first diagnostic").count(), 1);
    assert_eq!(view.matches("last diagnostic").count(), 1);
    assert!(!view.contains('\x01'));
    let path = spill(view).unwrap();
    assert!(std::fs::read(path).unwrap().contains(&1));
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn bash_drains_until_idle_when_detached_descendant_holds_pipes() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::default();
    let command = r#"
python3 - <<'PY'
import os, select
r, w = os.pipe()
if os.fork() == 0:
    os.setsid()
    os.close(r)
    os.write(1, b"building\nerror[E0308]: detached output\n")
    os.write(w, b"1")
    os.close(w)
    poll = select.poll()
    poll.register(1, select.POLLERR | select.POLLHUP)
    poll.poll(5000)
    os._exit(0)
os.close(w)
os.read(r, 1)
PY
awk 'BEGIN {for(i=0;i<100;i++) print "cleanup", i}'
printf 'leader exit\n'
exit 7
"#;
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        bash.execute(json!({"command": command}), ctx(cwd, 4096)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        out.is_error() && out.model_view.contains("exit status: 7"),
        "{}",
        out.model_view
    );
    assert!(out.model_view.contains("leader exit"));
    let path = spill(&out.model_view).unwrap();
    let raw = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(!out.capture.unwrap().complete);
    assert!(out.model_view.contains("Partial output:"));
    assert!(out.model_view.contains("detached output"));
    assert_eq!(raw.lines().nth(1), Some("error[E0308]: detached output"));
    assert!(raw.ends_with("leader exit\n"));
    assert!(
        out.model_view.contains("[Log lines: offset=2 limit=12]"),
        "{}",
        out.model_view
    );
}
