use ion_agent::SessionClient;
use ion_session::transcript::OutputText;

use crate::{
    TuiApp,
    app::history::log,
    view::artifact::{LIMIT, Preview, Request, TAIL},
};

use super::{Job, Work, optional};

type Page = Result<String, String>;
type Found = Result<log::Matches, String>;

#[derive(Default)]
pub(super) struct Jobs<'a> {
    artifact: Option<Work<'a, (Request, Option<Preview>)>>,
    log_page: Job<'a, Page, log::Request>,
    log_find: Job<'a, Found, log::FindRequest>,
}

impl<'a> Jobs<'a> {
    pub(super) fn sync(&mut self, app: &mut TuiApp, session: &'a SessionClient) {
        if self.artifact.is_none() {
            self.artifact = app
                .session
                .viewport
                .artifacts
                .next()
                .map(|req| Box::pin(read(session, req)) as Work<'_, _>);
        }
        let log = app.session.log.as_ref();
        self.log_page.sync(log.and_then(log::Log::request), |req| {
            Some(log_page(session, req.clone()))
        });
        self.log_find
            .sync(log.and_then(log::Log::find_request).as_ref(), |req| {
                Some(find(session, req.clone()))
            });
    }

    pub(super) async fn wait(&mut self) -> Loaded {
        tokio::select! {
            (req, page) = self.log_page.wait() => Loaded::Page(req, page),
            (req, found) = self.log_find.wait() => Loaded::Find(req, found),
            (req, preview) = optional(self.artifact.as_mut()) => {
                self.artifact = None;
                Loaded::Preview(req, preview)
            }
        }
    }
}
pub(super) enum Loaded {
    Page(log::Request, Page),
    Find(log::FindRequest, Found),
    Preview(Request, Option<Preview>),
}

impl Loaded {
    pub(super) fn apply(self, app: &mut TuiApp) {
        match self {
            Self::Page(req, page) => {
                let Some(log) = &mut app.session.log else {
                    return;
                };
                log.loaded(&req, page);
            }
            Self::Find(req, found) => {
                let Some(log) = &mut app.session.log else {
                    return;
                };
                log.found(&req, found);
            }
            Self::Preview(req, preview) => {
                app.session
                    .viewport
                    .artifact_loaded(req.item, req.artifact.id, preview);
            }
        }
        app.session.scheduler.immediate();
    }
}

async fn read(session: &SessionClient, req: Request) -> (Request, Option<Preview>) {
    let preview = capture(session, &req).await;
    (req, preview)
}

async fn capture(session: &SessionClient, req: &Request) -> Option<Preview> {
    let a = &req.artifact;
    let clipped = a.bytes > LIMIT as u64;
    // An incomplete artifact stopped mid-command; view::tool uses the committed preview tail.
    let tail_len = if clipped && req.bash && a.complete {
        TAIL
    } else {
        0
    };
    let head = LIMIT - tail_len;
    let (_, buf) = window(session, a, 0, head as u64).await.ok()?;
    let text = preview_head(&buf, head);
    let tail = if tail_len == 0 {
        None
    } else {
        let start = a.bytes - tail_len as u64;
        let (at, buf) = window(session, a, start, tail_len as u64).await.ok()?;
        Some(preview_tail(&buf, (start - at) as usize))
    };
    Some(Preview {
        text,
        tail,
        clipped,
    })
}

fn preview_head(buf: &[u8], limit: usize) -> String {
    let mut end = limit.min(buf.len());
    if boundary(buf, end) > end {
        while buf[end] & 0xc0 == 0x80 {
            end -= 1;
        }
    }
    OutputText::clean(&buf[..end])
}

fn preview_tail(buf: &[u8], prefix: usize) -> String {
    let mut tail = OutputText::clean_after(buf, boundary(buf, prefix));
    if !buf[..prefix].ends_with(b"\n")
        && let Some((first, rest)) = tail.split_once('\n')
        && !rest.trim().is_empty()
    {
        tail.drain(..=first.len());
    }
    tail
}

async fn log_page(session: &SessionClient, req: log::Request) -> Page {
    window(session, &req.artifact, req.start, log::PAGE)
        .await
        .map(|(base, buf)| page_text(base, &buf, req.start))
}

async fn find(session: &SessionClient, req: log::FindRequest) -> Found {
    const WINDOW: u64 = 8 * log::PAGE;
    let mut cached: Option<(u64, u64, Vec<u8>)> = None;
    req.scan(async |page| {
        let start = page / WINDOW * WINDOW;
        if let Some((at, base, buf)) = &cached
            && *at == start
        {
            return Ok(page_text(*base, buf, page));
        }
        let (base, buf) = window(session, &req.artifact, start, WINDOW).await?;
        let text = page_text(base, &buf, page);
        cached = Some((start, base, buf));
        Ok(text)
    })
    .await
}

async fn window(
    session: &SessionClient,
    a: &ion_session::ArtifactRef,
    start: u64,
    bytes: u64,
) -> Result<(u64, Vec<u8>), String> {
    let at = start.saturating_sub(OutputText::LOOKBEHIND as u64);
    let len = (start - at + bytes + 3) as usize;
    let buf = session
        .artifact_slice(a.id.clone(), at, len)
        .await
        .map_err(|err| err.to_string())?;
    if buf.len() as u64 != (a.bytes - at).min(len as u64) {
        return Err("Captured output ended before its recorded size".into());
    }
    Ok((at, buf))
}

fn page_text(base: u64, buf: &[u8], page: u64) -> String {
    // Search and rendering must use identical text and offsets, including split escape sequences.
    let at = page.saturating_sub(OutputText::LOOKBEHIND as u64);
    let start = (page - at) as usize;
    let buf = &buf[(at - base) as usize..];
    let lo = boundary(buf, start);
    let hi = boundary(buf, (start + log::PAGE as usize).min(buf.len()));
    OutputText::clean_after(&buf[..hi], lo)
}

fn boundary(buf: &[u8], at: usize) -> usize {
    if at >= buf.len() || buf[at] & 0xc0 != 0x80 {
        return at.min(buf.len());
    }
    let head = (at.saturating_sub(3)..at)
        .rev()
        .find(|&i| buf[i] & 0xc0 != 0x80);
    let Some(i) = head else {
        return at;
    };
    for end in at + 1..=(i + 4).min(buf.len()) {
        if let Ok(s) = std::str::from_utf8(&buf[i..end])
            && s.chars().count() == 1
        {
            return end;
        }
    }
    at
}

#[cfg(test)]
mod tests {
    #[test]
    fn preview_clips_only_whole_characters_and_keeps_complete_tail_lines() {
        let buf = "a🦀z\nnext\n".as_bytes();
        for cut in 2..5 {
            assert_eq!(preview_head(buf, cut), "a");
            assert_eq!(preview_tail(&buf[..6], cut), "z");
            assert_eq!(preview_tail(buf, cut), "next\n");
        }
        assert_eq!(preview_tail(b"old\nfirst\nlast", 4), "first\nlast");
        assert_eq!(preview_head(b"bad\xff", 4), "bad�");
    }

    #[test]
    fn paging_keeps_a_split_utf8_character_on_the_preceding_page() {
        let text = "a🦀z".as_bytes();
        for (at, want) in [0, 1, 5, 5, 5, 5, 6].into_iter().enumerate() {
            assert_eq!(super::boundary(text, at), want);
        }
        assert_eq!(super::boundary(b"a\x80z", 1), 1);
    }

    use std::{sync::Arc, time::Instant};

    use ion_agent::{
        ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider, ToolOutput, fn_tool,
    };
    use ion_ai::{ContentPart, Response, StopReason, ToolSpec};

    use super::*;
    use crate::ShadowDiff;

    #[tokio::test]
    async fn committed_artifacts_feed_inline_and_history_on_both_backends() {
        let dir = std::env::temp_dir().join(format!("ion-tui-artifact-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let saved = dir.join("history.db");
        let raw = "--- a\n+++ b\n@@ -1 +1,10 @@\n-old\n".to_owned()
            + &(0..10).map(|i| format!("+new {i}\n")).collect::<String>();
        for disk in [false, true] {
            let raw = raw.clone();
            let tool = fn_tool(
                ToolSpec {
                    name: "edit".into(),
                    description: "Produce a diff".into(),
                    schema: r#"{"type":"object"}"#.parse().unwrap(),
                },
                move |_: std::collections::HashMap<String, String>, _| {
                    let raw = raw.clone();
                    async move {
                        Ok(ToolOutput {
                            model_view: "edited".into(),
                            raw: Some(raw.into_bytes()),
                            ..ToolOutput::default()
                        })
                    }
                },
            );
            let rt = Runtime::builder(
                ScriptedProvider::new([
                    Response {
                        parts: vec![ContentPart::ToolCall {
                            id: "call".into(),
                            name: "edit".into(),
                            args: "{}".parse().unwrap(),
                            replay: None,
                        }],
                        stop: StopReason::ToolUse,
                        response_id: None,
                        usage: None,
                    },
                    Response {
                        parts: vec![ContentPart::Text("done".into())],
                        stop: StopReason::EndTurn,
                        response_id: None,
                        usage: None,
                    },
                ]),
                ModelRef {
                    provider: ProviderId("test".into()),
                    model: ModelId("test".into()),
                },
            )
            .tools(vec![Arc::new(tool)])
            .build()
            .unwrap();
            let session = if disk {
                rt.open_or_create(&saved).await.unwrap()
            } else {
                rt.open_memory().await.unwrap()
            };
            session.prompt("edit").await.unwrap();
            let mut app = TuiApp::new(80, 24);
            app.ui.tool_display.inline_diffs = true;
            app.session.viewport.artifacts.enable();
            let snapshot = super::super::replay::Snapshot::new(
                &mut app,
                session.status_detail().await.unwrap(),
            );
            let page = super::super::replay::read(&session, snapshot, app.session.transcript.rev())
                .await
                .unwrap();
            assert!(super::super::replay::apply(&mut app, page, &()).is_none());

            // Replay alone must not fetch every retained output before a view asks.
            let mut jobs = Jobs::default();
            jobs.sync(&mut app, &session);
            assert!(jobs.artifact.is_none());

            let mut out = ShadowDiff::new(Vec::new());
            let now = Instant::now();
            app.render(now, &mut out).unwrap();
            jobs.sync(&mut app, &session);
            assert!(jobs.artifact.is_some());
            let Loaded::Preview(req, preview) = jobs.wait().await else {
                panic!("expected the requested inline preview");
            };
            assert!(
                preview
                    .as_ref()
                    .is_some_and(|p| p.text.ends_with("+new 9\n"))
            );
            Loaded::Preview(req, preview).apply(&mut app);
            // A log dismissed before its page completes must release the reader.
            app.open_log();
            assert!(app.session.log.is_some());
            jobs.sync(&mut app, &session);
            assert!(jobs.log_page.key().is_some());
            assert!(app.log_key(crate::Key::Escape));
            jobs.sync(&mut app, &session);
            assert!(jobs.log_page.key().is_none());
            drop(jobs);
            for _ in 0..3 {
                app.render(now, &mut out).unwrap();
            }
            let bytes = out.into_inner();
            let history = String::from_utf8_lossy(&bytes);
            assert!(history.contains("+new 5"));
            assert!(!history.contains("+new 9"));

            app.set_mode(crate::Mode::Viewer);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let cells: String = frame.cells().iter().map(|c| c.ch).collect();
            assert!(cells.contains("+new 9"));
            assert!(!cells.contains("[full output captured"));
            session.close().await.unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
