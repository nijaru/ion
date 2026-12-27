use std::sync::{Arc, Mutex};

use futures_util::stream;
use ion_agent::*;
use serde_json::{Value, json};

use super::{call, calls, model, say};

#[derive(Default)]
struct Models {
    requests: Mutex<Vec<Arc<Request>>>,
}

impl ModelProvider for Models {
    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        let mut tool = false;
        let mut image = false;
        for part in req.messages.iter().flat_map(|msg| &msg.parts) {
            match part {
                ContentPart::Image(_) => image = true,
                ContentPart::ToolResult { images, .. } => {
                    tool = true;
                    image |= !images.is_empty();
                }
                _ => {}
            }
        }
        let text_only = req.model == model();
        self.requests.lock().unwrap().push(req);
        Box::pin(async move {
            if text_only && image {
                return Err(WireError::UnsupportedImage("text-only model".into()));
            }
            let resp = if tool || !text_only {
                say("done")
            } else {
                calls(vec![call("read-1", "read", json!({}))])
            };
            Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(resp))])) as EventStream)
        })
    }
}

#[tokio::test]
async fn explicit_image_refuses_a_changed_model_before_admission() {
    let models = Arc::new(Models::default());
    let rt = Runtime::builder(models.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut vision = model();
    vision.model = ModelId("vision".into());
    s.set_model(models.clone(), vision.clone(), None, None, None)
        .await
        .unwrap();
    let before = s.revision().await.unwrap();
    let image = ImageData {
        media_type: "image/gif".into(),
        data_b64: "R0lGODlh".into(),
    };
    assert!(matches!(
        s.submit_image(model(), "inspect".into(), image.clone())
            .await,
        Err(RuntimeError::InvalidConfig(_))
    ));
    assert_eq!(s.revision().await.unwrap(), before);
    assert!(models.requests.lock().unwrap().is_empty());
    let run = s
        .submit_image(vision, "inspect".into(), image)
        .await
        .unwrap();
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
    assert_eq!(models.requests.lock().unwrap().len(), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn retries_with_text_and_keeps_images_for_a_different_model() {
    let img = ImageData {
        media_type: "image/png".into(),
        data_b64: "AQI=".into(),
    };
    let out = img.clone();
    let read = fn_tool(
        ToolSpec {
            name: "read".into(),
            description: "Read an image".into(),
            schema: json!({"type":"object"}),
        },
        move |_: Value, _| {
            let img = out.clone();
            async move {
                Ok(ToolOutput {
                    model_view: "board.png".into(),
                    images: vec![img],
                    ..ToolOutput::default()
                })
            }
        },
    );
    let models = Arc::new(Models::default());
    let rt = Runtime::builder(models.clone(), model())
        .tools(vec![Arc::new(read)])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let s = rt.open_or_create(&path).await.unwrap();
    let history = s.history().unwrap();
    let first = s.prompt("Read the board.").await.unwrap();
    assert_eq!(first.outcome, TurnOutcome::Completed);
    assert_eq!(models.requests.lock().unwrap().len(), 3);
    let input = Message {
        role: Role::User,
        parts: vec![ContentPart::Image(img.clone())],
    };
    let second = s.submit(input.clone()).await.unwrap().turn();
    assert_eq!(
        s.wait(second).await.unwrap().outcome,
        TurnOutcome::Completed
    );

    let req = models.requests.lock().unwrap().clone();
    let [_, rejected, retry, proactive] = req.as_slice() else {
        panic!("expected one retry and one proactive request");
    };
    let notice = "[image omitted: model test does not support image input (image/png, 2 bytes); inspect the file with shell or script tools instead]";
    assert!(rejected.messages.iter().flat_map(|m| &m.parts).any(|part| {
        matches!(part, ContentPart::ToolResult { images, .. } if images == std::slice::from_ref(&img))
    }));
    assert_eq!(retry.messages.len(), rejected.messages.len());
    for req in [retry, proactive] {
        assert!(req.messages.iter().flat_map(|m| &m.parts).any(|part| {
            matches!(part, ContentPart::ToolResult { call_id, text, images, .. }
                if call_id == "read-1" && text == &format!("board.png\n{notice}") && images.is_empty())
        }));
    }
    assert_eq!(
        proactive.messages.last().unwrap().parts,
        [ContentPart::Text(notice.into())]
    );
    let records = history.page(Seq(0), 64).unwrap();
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { images, .. } if images == std::slice::from_ref(&img))));
    assert!(
        records.iter().any(
            |r| matches!(&r.entry, Entry::TurnStarted { input: saved, .. } if saved == &input)
        )
    );
    assert!(
        !records
            .iter()
            .any(|r| matches!(r.entry, Entry::ModelAborted { .. }))
    );
    s.set_model(models.clone(), model(), None, None, None)
        .await
        .unwrap();
    let retry = s.submit(input.clone()).await.unwrap().turn();
    assert_eq!(s.wait(retry).await.unwrap().outcome, TurnOutcome::Completed);
    let req = models.requests.lock().unwrap().clone();
    assert_eq!(req.len(), 6);
    assert!(req[4].messages.contains(&input));
    assert!(!req[5].messages.contains(&input));
    s.close().await.unwrap();

    let mut vision = model();
    vision.model = ModelId("vision".into());
    let rt = Runtime::builder(models.clone(), vision.clone())
        .build()
        .unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(
        s.prompt("Inspect the board.").await.unwrap().outcome,
        TurnOutcome::Completed
    );
    let req = models.requests.lock().unwrap().clone();
    assert_eq!(req.len(), 7);
    assert_eq!(req[6].model, vision);
    assert!(req[6].messages.contains(&input));
    s.close().await.unwrap();
}

#[tokio::test]
async fn parallel_image_results_share_one_admission_budget() {
    struct Read {
        ready: tokio::sync::Barrier,
        bytes: usize,
    }

    impl Tool for Read {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read".into(),
                description: String::new(),
                schema: json!({"type":"object"}),
            }
        }

        fn parallel(&self) -> bool {
            true
        }

        fn execute(&self, args: Value, _: ToolContext) -> ToolFuture<'_> {
            Box::pin(async move {
                self.ready.wait().await;
                let bytes = if args["small"] == true {
                    self.bytes / 4
                } else {
                    self.bytes
                };
                Ok(ToolOutput {
                    images: vec![ImageData {
                        media_type: "image/png".into(),
                        data_b64: "A".repeat(bytes),
                    }],
                    ..ToolOutput::default()
                })
            })
        }
    }

    for (room, bytes) in [
        (4 * 1024 * 1024, 2 * 1024 * 1024),
        (16 * 1024 * 1024, 3 * 1024 * 1024),
    ] {
        let script = Arc::new(ScriptedProvider::new([
            calls(
                ["a", "b", "c"]
                    .into_iter()
                    .map(|id| call(id, "read", json!({"small": id == "b"})))
                    .collect(),
            ),
            say("done"),
        ]));
        let s = Runtime::builder(script.clone(), model())
            .tools(vec![Arc::new(Read {
                ready: tokio::sync::Barrier::new(3),
                bytes,
            })])
            .context(ContextConfig {
                max_input_bytes: room,
                reply_reserve_bytes: 0,
                keep_recent_turns: 1,
            })
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), s.prompt("read images"))
                .await
                .unwrap()
                .unwrap()
                .text,
            "done"
        );
        let rows = s.page(Seq(0), 64).await.unwrap();
        let out = rows
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::ToolResult {
                    status,
                    images,
                    model_view,
                    call_id,
                    ..
                } => Some((call_id, *status, images, model_view)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(out.len(), 3);
        for (id, status, images, text) in out {
            if id == "b" {
                assert_eq!(status, ToolStatus::Ok);
                assert_eq!(images.len(), 1);
            } else {
                assert_eq!(status, ToolStatus::Error);
                assert!(images.is_empty());
                assert!(text.contains("image budget exceeded"));
            }
        }
        let reqs = script.requests();
        let bytes: usize = reqs[1]
            .messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .filter_map(|part| match part {
                ContentPart::ToolResult { images, .. } => Some(
                    images
                        .iter()
                        .map(|img| img.media_type.len() + img.data_b64.len())
                        .sum::<usize>(),
                ),
                _ => None,
            })
            .sum();
        assert!(bytes <= TOOL_IMAGE_BYTES && bytes > 0);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_second_image_rejection_fails_without_another_retry() {
    let err = WireError::UnsupportedImage("text-only model".into());
    let script = Arc::new(ScriptedProvider::from_streams([
        Err(err.clone()),
        Err(err.clone()),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Image(ImageData {
                media_type: "image/png".into(),
                data_b64: "AA==".into(),
            })],
        })
        .await
        .unwrap()
        .turn();
    assert_eq!(
        s.wait(turn).await.unwrap().outcome,
        TurnOutcome::Failed(err.to_string())
    );
    assert_eq!(script.requests().len(), 2);
    s.close().await.unwrap();
}
