use super::{
    agents::calls,
    sessions::{request, say},
    *,
};
use tokio::{
    io::Lines,
    process::{Child, ChildStdout},
};

struct Reader {
    process: Child,
    output: Lines<BufReader<ChildStdout>>,
}

impl Reader {
    async fn open(cli: &Cli, id: &str) -> Self {
        let mut process = cli
            .cmd(["attach", id, "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap()).lines();
        let mut r = Self { process, output };
        let hello = r.read().await;
        assert_eq!(hello["type"], "attached");
        assert_eq!(hello["id"], id);
        r
    }

    async fn read(&mut self) -> Value {
        let s = self
            .output
            .next_line()
            .await
            .unwrap()
            .expect("reader disconnected");
        assert!(!s.contains("private-"), "{s}");
        serde_json::from_str(&s).unwrap()
    }

    async fn until(&mut self, needle: &str) {
        loop {
            let event = self.read().await;
            if event["summary"]
                .as_str()
                .is_some_and(|s| s.contains(needle))
            {
                break;
            }
        }
    }
}

#[tokio::test]
async fn read_only_attachment_rejoins_during_a_turn_without_taking_custody() {
    timeout(WAIT * 2, live()).await.unwrap();
}

async fn live() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    tty.send("earlier\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "private-previous-reply").await;
    tty.until_idle("private-previous-reply").await;
    tty.send("/share on\r").await;
    tty.until_visible("ion attach ").await;
    let screen = tty.parser.screen().contents();
    let id = screen
        .split_once("ion attach ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    let mut first = Reader::open(&cli, id).await;
    tty.send("private-prompt\r").await;
    let (mut conn, _) = request(&sock).await;
    first.until("turn 2 started").await;
    first.process.kill().await.unwrap();
    tty.send("/new\rparked task\r").await;
    let (mut other, _) = request(&sock).await;
    say(&mut other, "private-other-reply").await;
    tty.until_idle("private-other-reply").await;
    calls(
        &mut conn,
        &[(
            "write",
            "write",
            json!({"path":"private-output","content":"private-content"}),
        )],
    )
    .await;
    let (mut conn, _) = request(&sock).await;
    assert_eq!(
        fs::read(cli.path().join("private-output")).unwrap(),
        b"private-content"
    );
    let mut second = Reader::open(&cli, id).await;
    second.until("turn 2 started").await;
    second.until("write: Ok").await;
    let mut third = Reader::open(&cli, id).await;
    say(&mut conn, "public final").await;
    for r in [&mut second, &mut third] {
        r.until("assistant: public final").await;
        r.until("turn 2 completed").await;
    }
    tty.send("/tasks\r").await;
    tty.until_visible("Open tasks").await;
    tty.send("\r").await;
    tty.until_idle("public final").await;
    tty.send("/share off\r").await;
    tty.until_visible("Sharing off").await;
    for r in [&mut second, &mut third] {
        assert!(r.process.wait().await.unwrap().success());
    }
    assert!(!cli.run(&["attach", id]).await.status.success());
    tty.send("/quit\r").await;
    tty.done().await;
}
