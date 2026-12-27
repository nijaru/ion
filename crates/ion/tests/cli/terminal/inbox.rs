use super::{
    agents::calls,
    sessions::{request, say},
    *,
};

const OPEN: &str = "\x1br";
const BACK: &str = "\x1b[27u";

#[tokio::test]
async fn questions_keep_focus_and_drafts_across_live_tasks() {
    timeout(WAIT * 2, two_waiters()).await.unwrap();
}

async fn two_waiters() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(fullscreen(&cli, &sock).args(["--tools", "+ask"]));
    tty.ready().await;
    tty.send("alpha\r").await;
    let (mut alpha, _) = request(&sock).await;
    tty.send("/new\rbeta\r").await;
    let (mut beta, _) = request(&sock).await;
    tty.send("ordinary draft").await;
    tty.until_visible("ordinary draft").await;
    calls(&mut alpha, &[("q", "ask", json!({"text":"First color?"}))]).await;
    tty.until_frame("another session wants a decision", |s| {
        s.contains("1 waiting") && s.contains("ordinary draft")
    })
    .await;
    tty.send(OPEN).await;
    tty.until_visible("First color?").await;
    tty.send("\rambe\x04\x13r").await;
    tty.until_frame("first reply", |s| {
        s.contains("› Send reply") && s.contains("Decline") && s.contains("amber")
    })
    .await;
    calls(&mut beta, &[("q", "ask", json!({"text":"Second color?"}))]).await;
    tty.send("\x1b[B").await;
    tty.until_frame("focus stays with first question", |s| {
        s.contains("amber") && s.contains("› Decline") && s.contains("First color?")
    })
    .await;
    tty.send(BACK).await;
    tty.until_frame("both questions", |s| {
        s.contains("Inbox · all tasks (1/2)") && s.contains("draft") && s.contains("Second color?")
    })
    .await;
    tty.send("\x1b[B\r").await;
    tty.until_frame("second reply", |s| {
        s.contains("› Send reply") && s.contains("Second color?") && !s.contains("amber")
    })
    .await;
    tty.send("violet\r").await;
    let (mut follow, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(messages.contains("Human reply: violet"), "{messages}");
    assert!(!messages.contains("amber") && !messages.contains("ordinary draft"));
    calls(
        &mut follow,
        &[("fyi", "ask", json!({"text":"Color applied","notify":true}))],
    )
    .await;
    let (mut follow, req) = request(&sock).await;
    assert!(req["messages"].to_string().contains("Note posted"));
    say(&mut follow, "beta done").await;
    tty.until_frame("no draft loss", |s| {
        s.contains("ordinary draft") && s.contains("1 waiting · 1 FYI") && s.contains("beta done")
    })
    .await;
    tty.send("\x0e").await;
    tty.until_visible("Open tasks").await;
    tty.send("\r").await;
    tty.until_frame("switch away from beta", |s| {
        s.contains("alpha") && !s.contains("Open tasks") && !s.contains("ordinary draft")
    })
    .await;
    tty.send("/inbox\r").await;
    tty.until_visible("Inbox · all tasks").await;
    tty.send("\r").await;
    tty.until_frame("restored reply draft", |s| {
        s.contains("amber") && s.contains("First color?")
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
    assert!(!messages.contains("violet"));
    say(&mut follow, "alpha done").await;
    tty.until_idle("alpha done").await;
    tty.send(OPEN).await;
    tty.until_visible("Color applied").await;
    tty.send("\r\r").await;
    tty.until_frame("note dismissed", |s| {
        s.contains("alpha done") && !s.contains("FYI") && !s.contains("Inbox · all tasks")
    })
    .await;
    tty.send("/quit\r").await;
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
    tty.until_visible("1 waiting").await;
    tty.send(OPEN).await;
    tty.until_visible("Which file?").await;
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
    tty.send("/quit\r").await;
    tty.done().await;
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
    tty.until_visible("1 waiting").await;
    tty.send(OPEN).await;
    tty.until_visible("Review ·").await;
    tty.send("\r").await;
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
    tty.until_visible("1 waiting").await;
    tty.send(OPEN).await;
    tty.until_visible("Review ·").await;
    tty.send("\r").await;
    tty.until_visible("printf x >> marker").await;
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
