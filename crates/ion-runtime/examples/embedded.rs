use ion_runtime::{
    ContentPart, Message, ModelId, ModelRef, RequestKey, Response, Role, Runtime, ScriptedProvider,
    StopReason,
};

fn answer(text: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(text.into())],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let provider = ScriptedProvider::new([answer("Hello from Ion."), answer("Request recorded.")]);
    let model = ModelRef {
        provider: ion_runtime::ProviderId("demo".into()),
        model: ModelId("scripted".into()),
    };
    let rt = Runtime::builder(provider, model).build()?;
    let session = rt.open_memory().await?;

    let summary = session.prompt("Say hello.").await?;
    println!("{}", summary.text);

    let key = RequestKey("request-1".into());
    let msg = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("Record this request.".into())],
    };
    let admission = session.submit_keyed(key.clone(), msg.clone()).await?;
    let retry = session.submit_keyed(key, msg).await?;
    assert_eq!(admission.turn(), retry.turn());
    let summary = session.wait(admission.turn()).await?;
    println!("{}", summary.text);

    let report = session.close().await?;
    for err in report.cleanup_errors {
        eprintln!("{err}");
    }
    Ok(())
}
