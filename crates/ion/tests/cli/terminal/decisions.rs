use super::{
    agents::calls,
    sessions::{request, say},
    *,
};

const OPEN: &str = "\x1br";
const BACK: &str = "\x1b[27u";

#[tokio::test]
async fn question_parks_the_reply_without_taking_over_the_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(fullscreen(&cli, &sock).args(["--tools", "+ask"]));
    tty.ready().await;
    tty.send("choose\r").await;
    let (mut conn, req) = request(&sock).await;
    let ask = req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "ask")
        .unwrap();
    assert!(
        ask["function"]["parameters"]["properties"]
            .get("notify")
            .is_none()
    );

    tty.send("ordinary").await;
    tty.until_visible("ordinary").await;
    calls(&mut conn, &[("q", "ask", json!({"text":"Which color?"}))]).await;
    tty.send(" draft").await;
    tty.until_frame("the question appears beside the draft", |s| {
        s.contains("Alt+R reply · Which color?")
            && s.contains("ordinary draft")
            && !s.contains("Send reply")
    })
    .await;
    tty.send(OPEN).await;
    tty.until_visible("› Send reply").await;
    tty.send("\rambe\x04\x13rx\x7f").await;
    tty.until_frame("edit a reply", |s| {
        s.contains("Reply: amber") && !s.contains("amberx") && s.contains("Decline")
    })
    .await;
    tty.send(BACK).await;
    tty.until_frame("Esc parks the reply without sending", |s| {
        s.contains("Alt+R resume reply") && s.contains("ordinary draft") && !s.contains("amber")
    })
    .await;
    tty.send(" edited").await;
    tty.until_visible("ordinary draft edited").await;
    tty.send(OPEN).await;
    tty.until_frame("restored reply draft", |s| {
        s.contains("Reply: amber") && s.contains("Which color?")
    })
    .await;
    // Never send the old draft or a truncated prefix on a pasted reply + Enter.
    tty.send(&format!("\x1b[200~{}\x1b[201~\r", "🟠".repeat(1023)))
        .await;
    tty.until_frame("oversized reply rejected as a unit", |s| {
        s.contains("Reply exceeds 4096 bytes") && s.contains("amber") && !s.contains('🟠')
    })
    .await;
    tty.send(" gold\r").await;
    let (mut follow, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(messages.contains("Human reply: amber gold"), "{messages}");
    assert!(!messages.contains("ordinary draft"));
    say(&mut follow, "finished").await;
    tty.until_frame("draft remains after the answer", |s| {
        s.contains("finished") && s.contains("ordinary draft edited") && !s.contains("Alt+R")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn declining_a_question_requires_a_choice_and_never_sends_the_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(fullscreen(&cli, &sock).args(["--tools", "+ask"]));
    tty.ready().await;
    tty.send("ask\r").await;
    let (mut conn, _) = request(&sock).await;
    calls(&mut conn, &[("q", "ask", json!({"text":"Which file?"}))]).await;
    tty.until_visible("Alt+R reply · Which file?").await;
    tty.send("still composing").await;
    tty.until_frame("arrival did not claim the empty composer", |s| {
        s.contains("still composing") && !s.contains("Send reply")
    })
    .await;
    tty.send(OPEN).await;
    tty.until_visible("› Send reply").await;
    tty.send("\rwithheld-732\x04\x13").await;
    tty.until_frame("reply stays editable", |s| {
        s.contains("withheld-732") && s.contains("› Send reply")
    })
    .await;
    tty.send("\x1b[B").await;
    tty.until_visible("› Decline").await;
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("Human declined to answer.") && !messages.contains("withheld-732"),
        "{messages}"
    );
    say(&mut conn, "finished").await;
    tty.until_idle("finished").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn stopping_with_a_pending_review_preserves_the_draft_and_never_runs_bash() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(fullscreen(&cli, &sock).arg("--review-bash"));
    tty.ready().await;
    tty.send("run\r").await;
    let (mut conn, _) = request(&sock).await;
    calls(
        &mut conn,
        &[("attempt", "bash", json!({"cmd":"touch marker"}))],
    )
    .await;
    tty.until_visible("Alt+R review · bash").await;
    tty.send("ordinary draft").await;
    tty.until_visible("ordinary draft").await;
    tty.send(BACK).await;
    tty.until_frame("stop withdraws the review", |s| {
        s.contains("Turn stopped") && !s.contains("Alt+R review") && s.contains("ordinary draft")
    })
    .await;
    tty.send(OPEN).await;
    tty.send(" edited").await;
    tty.until_visible("ordinary draft edited").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
    assert!(!cli.path().join("marker").exists());
}

#[tokio::test]
async fn bash_review_is_one_shot_and_text_is_not_approval() {
    timeout(WAIT * 2, review()).await.unwrap();
}

async fn review() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(fullscreen(&cli, &sock).arg("--review-bash"));
    tty.ready().await;
    // The operator chose this command directly. The next model call still
    // requires its own grant, even though both use the Bash tool.
    tty.send("!printf 'operator-%s' ready\r").await;
    tty.until_idle("operator-ready").await;
    tty.send("run\r").await;
    let command = json!({"cmd":"printf x >> marker", "timeout": 9});
    let marker = cli.path().join("marker");
    let (mut conn, _) = request(&sock).await;
    calls(&mut conn, &[("attempt1", "bash", command.clone())]).await;
    tty.until_visible("Alt+R review · bash \"printf x >> marker\"")
        .await;
    tty.send(OPEN).await;
    tty.until_frame("normalized action with no default grant", |s| {
        s.contains("Command: \"printf x >> marker\"")
            && s.contains("Workspace:")
            && s.contains("timeout_secs")
            && s.contains("Allow once")
            && !s.contains("› Allow")
    })
    .await;
    tty.send("yes\r\x04\x13\x1b[B\r\r\x1b[A").await;
    tty.until_visible("› Deny").await;
    assert!(!marker.exists());
    tty.send("\x1b[B").await;
    tty.until_visible("› Allow once").await;
    tty.send("\x1b[200~yes\x1b[201~\r\x1b[A").await;
    tty.until_visible("› Deny").await;
    assert!(!marker.exists());
    tty.send("\x1b[B").await;
    tty.until_visible("› Allow once").await;
    tty.send("\r").await;
    let (mut conn, _) = request(&sock).await;
    assert_eq!(fs::read(&marker).unwrap(), b"x");
    calls(&mut conn, &[("attempt2", "bash", command)]).await;
    tty.until_visible("Alt+R review · bash").await;
    tty.send(OPEN).await;
    tty.until_visible("Allow once").await;
    tty.send("\x1b[B").await;
    tty.until_visible("› Deny").await;
    tty.send("\x1b[B").await;
    tty.until_visible("› Allow once").await;
    tty.send(BACK).await;
    tty.until_visible("Alt+R review · bash").await;
    tty.send(OPEN).await;
    tty.until_frame("reopening disarms the grant", |s| {
        s.contains("Allow once") && !s.contains("› Allow once")
    })
    .await;
    tty.send("\x1b[A").await;
    tty.until_visible("› Deny").await;
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    assert!(
        req["messages"]
            .to_string()
            .contains("Review Bash invocation")
    );
    say(&mut conn, "finished").await;
    tty.until_idle("finished").await;
    assert_eq!(fs::read(&marker).unwrap(), b"x");
    tty.send("/quit\r").await;
    tty.done().await;
}
