use super::{
    sessions::{request, say},
    *,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ion_ai::{ContentPart, ImageData};
use ion_session::{Entry, Seq, SqliteHistory};

// A one-pixel RGB PNG.
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4X+8AAAQ/Ab83dzFVAAAAAElFTkSuQmCC";

fn inputs(history: &SqliteHistory) -> Vec<Vec<ContentPart>> {
    history
        .page(Seq(0), 64)
        .unwrap()
        .into_iter()
        .filter_map(|record| match record.entry {
            Entry::TurnStarted { input, .. } | Entry::SteerAdmitted { input, .. } => {
                Some(input.parts)
            }
            _ => None,
        })
        .collect()
}

async fn attach(tty: &mut Pty, path: &str) {
    tty.send("\x1bi").await;
    tty.until_visible("Image path:").await;
    tty.send(&format!("\x1b[200~{path}\x1b[201~\r")).await;
    tty.until_visible(&format!("Attached: {path}")).await;
}

#[tokio::test]
async fn rejected_path_paste_cannot_attach_the_previous_image() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    for name in ["old.png", "correct.png", "correcte.png"] {
        fs::write(cli.path().join(name), STANDARD.decode(PNG).unwrap()).unwrap();
    }
    let mut tty = Pty::open(&mut cli.cmd(["--session", "draft.db", "--fullscreen"]));
    tty.ready().await;
    tty.send("keep draft\x1biold.png").await;
    tty.until_visible("Image path: old.png").await;
    tty.send("\x1b[200~bad\npath\x1b[201~\r").await;
    tty.until_visible("Edit the image path").await;
    // Deleting e + combining accent must not select the real sibling file.
    tty.send("\x15correcte\u{301}\x7f.png\r").await;
    tty.until_visible("Attached: correct.png").await;
    tty.send("\x1bi\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "keep draft"
    );
    say(&mut conn, "received").await;
    tty.until_idle("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let history = SqliteHistory::open(cli.path().join("draft.db")).unwrap();
    assert_eq!(
        inputs(&history),
        [vec![ContentPart::Text("keep draft".into())]]
    );
}

#[tokio::test]
async fn image_review_is_reversible_and_only_explicit_send_includes_bytes() {
    for fullscreen in [false, true] {
        let sock = listen().await;
        let cli = Cli::new();
        let addr = sock.local_addr().unwrap();
        save(&cli, vec![route("first", addr), route("other", addr)]);
        let path = cli.path().join("one shot.png");
        fs::write(&path, STANDARD.decode(PNG).unwrap()).unwrap();
        let db = cli.path().join("draft.db");
        let mut cmd = cli.cmd(["--session", "draft.db"]);
        if fullscreen {
            cmd.arg("--fullscreen");
        }
        let mut tty = Pty::open(&mut cmd);
        tty.ready().await;
        let history = SqliteHistory::open(&db).unwrap();
        tty.send("check it\x1b[D").await;
        attach(&mut tty, "one shot.png").await;
        tty.send("\x1biX\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            "check iXt"
        );
        tty.send("\x1bi").await;
        tty.until_visible("Wait for the task").await;
        say(&mut conn, "first answer").await;
        tty.until_idle("first answer").await;
        tty.send("inspect").await;
        attach(&mut tty, "one shot.png").await;
        fs::remove_file(&path).unwrap();
        // Commands cannot move the attachment to another session, even
        // after clearing all the text. Undo restores the original prompt.
        tty.send("\x15/new\r\x1bs").await;
        tty.until_visible("Add a plain text prompt").await;
        tty.send("\x1b[45;5u\x1b[45;5u").await;
        tty.until_visible("inspect").await;
        tty.send("\x10\x12\x1b[A\x1b[13;3u\r").await;
        tty.until_visible("before other actions").await;
        assert!(
            tty.parser
                .screen()
                .contents()
                .contains("Attached: one shot.png")
        );
        assert_eq!(
            inputs(&history),
            [vec![ContentPart::Text("check iXt".into())]]
        );
        tty.send(" now\x1bs").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(req["model"], "first");
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            json!([
                {"type":"text","text":"inspect now"},
                {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG}")}}
            ])
        );
        say(&mut conn, "image answer").await;
        tty.until_idle("image answer").await;
        tty.send("\x1b[A\x1bi").await;
        tty.until_visible("Return to the draft before attaching")
            .await;
        tty.send("\x05 again\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            "inspect now again"
        );
        say(&mut conn, "recall answer").await;
        tty.until_idle("recall answer").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(
            inputs(&history),
            [
                vec![ContentPart::Text("check iXt".into())],
                vec![
                    ContentPart::Text("inspect now".into()),
                    ContentPart::Image(ImageData {
                        media_type: "image/png".into(),
                        data_b64: PNG.into()
                    })
                ],
                vec![ContentPart::Text("inspect now again".into())],
            ]
        );
    }
}

async fn refuse_image(mut conn: tokio::net::TcpStream) {
    use tokio::io::AsyncWriteExt;
    let body = r#"{"error":{"message":"model does not support image input"}}"#;
    conn.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
}

#[tokio::test]
async fn recovered_explicit_image_cannot_fall_back_to_text() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("text", sock.local_addr().unwrap())]);
    fs::write(cli.path().join("shot.png"), STANDARD.decode(PNG).unwrap()).unwrap();
    let flags = ["--session", "image.db"];
    let mut tty = Pty::open(&mut cli.cmd(flags));
    tty.ready().await;
    tty.send("describe").await;
    attach(&mut tty, "shot.png").await;
    tty.send("\x1bs").await;
    let (first, req) = request(&sock).await;
    assert!(req["messages"].to_string().contains(PNG));
    tty.child.kill().await.unwrap();
    drop((tty, first));
    let history = SqliteHistory::open(cli.path().join("image.db")).unwrap();
    let rev = history.rev().unwrap();
    let mut tty = Pty::open(&mut cli.cmd(flags));
    tty.reply_cursor().await;
    tty.until_visible("/recover").await;
    assert_eq!(history.rev().unwrap(), rev);
    tty.send("/recover\r").await;
    let (conn, retry) = request(&sock).await;
    assert_eq!(retry["messages"], req["messages"]);
    refuse_image(conn).await;
    tokio::select! {
        _ = tty.until_idle("unsupported image input") => (),
        (_, req) = request(&sock) => panic!("unexpected fallback: {}", req["messages"]),
    }
    tty.send("/quit\r").await;
    tty.done().await;
    let rows = history.page(rev, 64).unwrap();
    assert!(
        rows.iter()
            .any(|r| matches!(r.entry, Entry::ModelAborted { .. }))
    );
    assert!(
        !rows
            .iter()
            .any(|r| matches!(r.entry, Entry::AssistantCommitted { .. }))
    );
    assert_eq!(inputs(&history).len(), 1);
}

#[tokio::test]
async fn image_refusal_never_retries_as_text_or_consumes_the_next_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("text", sock.local_addr().unwrap())]);
    fs::write(cli.path().join("bad.png"), b"not an image").unwrap();
    File::create(cli.path().join("huge.png"))
        .unwrap()
        .set_len(2 * 1024 * 1024 + 1)
        .unwrap();
    fs::write(
        cli.path().join("board.gif"),
        STANDARD
            .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
            .unwrap(),
    )
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", "refusal.db"]));
    tty.ready().await;
    let history = SqliteHistory::open(cli.path().join("refusal.db")).unwrap();
    tty.send("describe\x1bibad.png\r").await;
    tty.until_visible("unsupported image format").await;
    assert!(inputs(&history).is_empty());
    tty.send("\x15huge.png\r").await;
    tty.until_visible("exceeds 2 MiB").await;
    tty.send("\x15board.gif\r").await;
    tty.until_visible("Attached: board.gif").await;
    tty.send("\x1bs").await;
    let (conn, req) = request(&sock).await;
    assert!(
        req["messages"]
            .to_string()
            .contains("data:image/gif;base64,R0lGODlh")
    );
    refuse_image(conn).await;
    tty.until_idle("unsupported image input").await;
    tty.send("second draft").await;
    attach(&mut tty, "board.gif").await;
    tty.send("\x1bs").await;
    tty.until_visible("Image not sent").await;
    let frame = tty.parser.screen().contents();
    assert!(
        frame.contains("second draft") && frame.contains("Attached: board.gif"),
        "{frame}"
    );
    assert_eq!(inputs(&history).len(), 1);
    tty.send("\x1bi edited\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "second draft edited"
    );
    say(&mut conn, "text answer").await;
    tty.until_idle("text answer").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(inputs(&history).len(), 2);
}
