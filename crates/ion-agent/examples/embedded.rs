use ion_agent::{
    ContentPart, Message, ModelId, ModelRef, RequestKey, Response, Role, Runtime, ScriptedProvider,
    Session, StopReason, TurnOutcome, TurnSummary,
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
        provider: ion_agent::ProviderId("demo".into()),
        model: ModelId("scripted".into()),
    };
    let rt = Runtime::builder(provider, model).build()?;
    let session = rt.open_memory().await?;

    let result = run(&session).await;
    let report = session.close().await?;
    for err in &report.cleanup_errors {
        eprintln!("cleanup: {err}");
    }
    result?;
    if !report.cleanup_errors.is_empty() {
        return Err("session cleanup failed".into());
    }
    Ok(())
}

async fn run(session: &Session) -> Result<(), Box<dyn std::error::Error>> {
    print_answer(session.prompt("Say hello.").await?)?;

    let key = RequestKey("request-1".into());
    let msg = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("Record this request.".into())],
    };
    let admission = session.submit_keyed(key.clone(), msg.clone()).await?;
    let retry = session.submit_keyed(key, msg).await?;
    assert_eq!(admission.turn(), retry.turn());
    let ion_agent::Admission::Started(run) = admission else {
        return Err("expected fresh admission".into());
    };
    print_answer(run.wait().await?)
}

fn print_answer(summary: TurnSummary) -> Result<(), Box<dyn std::error::Error>> {
    if summary.outcome != TurnOutcome::Completed {
        return Err(format!("turn ended: {:?}", summary.outcome).into());
    }
    println!("{}", summary.text);
    Ok(())
}
