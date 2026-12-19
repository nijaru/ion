use ion_session::{Entry, Seq, SqliteHistory};

use super::*;

async fn ended(h: &SqliteHistory, count: usize) {
    timeout(WAIT, async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        loop {
            if h.page(Seq(0), 64)
                .unwrap()
                .iter()
                .filter(|r| matches!(r.entry, Entry::TurnEnded { .. }))
                .count()
                == count
            {
                return;
            }
            poll.tick().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn history_copies_top_prompt_as_osc52() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    let home = save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let db = home.sessions().join("copy.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    let h = SqliteHistory::open(&db).unwrap();
    tty.send("!echo copy\r").await;
    ended(&h, 1).await;
    // The journal can settle before the terminal has projected the result.
    tty.until_idle("│ copy").await;
    tty.send("\x1be").await;
    tty.until_visible("Command history").await;
    tty.send("\r").await;
    tty.until_visible("Output 1/1").await;
    tty.send("\x1b[27u\x1b[1;5H").await;
    tty.until_visible("!echo copy").await;
    tty.send("y").await;
    tty.until("\x1b]52;c;IWVjaG8gY29weQ==\x07").await;
    tty.until_visible("Clipboard copy requested").await;
    tty.send("\x1b").await;
    tty.until("\x1b[?1049l").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

// End-to-end wiring check for paged transcript Find: the viewer's search runs
// the detached journal scan, maps the hit to its transcript item, and jumps to
// the matching row. (Matches beyond any previewed text are proven by the
// offline `ion-session` search fixtures, where budgets are directly controllable.)
#[tokio::test]
async fn transcript_find_scans_the_journal_and_jumps_to_a_match() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    let home = save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let db = home.sessions().join("find.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    let h = SqliteHistory::open(&db).unwrap();
    // The marker is spelled so the command text itself never contains it.
    tty.send(
        "!{ i=0; while [ $i -lt 20000 ]; do if [ \"$i\" -eq 500 ]; then \
         printf 'FINDME_%s\\n' 'DEEP''_MARKER'; else printf 'pad line %s\\n' \"$i\"; fi; \
         i=$((i+1)); done; }\r",
    )
    .await;
    ended(&h, 1).await;
    // Wait until the artifact capture is clipped so the viewer is fully live.
    tty.until("Ctrl+O: ≥").await;
    tty.send("\x1b[102;6udeep_marker").await;
    tty.until("1/1").await;
    // Enter jumps to the hit; the matching row becomes visible.
    tty.send("\r").await;
    tty.until("FINDME_DEEP_MARKER").await;
    tty.send("\x1b").await;
    tty.until("\x1b[?1049l").await;
    tty.send("/quit\r").await;
    tty.done().await;
}
