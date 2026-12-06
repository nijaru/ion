use std::sync::{Arc, Mutex};

use futures_util::stream;
use ion_runtime::*;
use serde_json::{Value, json};

use super::{call, calls, model, say};

#[derive(Default)]
struct Models {
    requests: Mutex<Vec<Request>>,
}

impl ModelProvider for Models {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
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
    s.set_model(models.clone(), model(), None, None)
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
