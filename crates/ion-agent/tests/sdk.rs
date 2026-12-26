#![allow(clippy::unwrap_used)]

use std::time::Duration;

use ion_agent::{
    Continuation, Endpoint, HttpClient, HttpProvider, HttpTimeouts, JournalError, MachineError,
    ModelProvider, OpaqueSig, RuntimeError, WireFormat,
};

#[test]
fn sdk_reexports_commit_uncertain_and_from_client() {
    let err: RuntimeError = JournalError::CommitUncertain("ack lost".into()).into();
    assert!(matches!(
        err,
        RuntimeError::Journal(JournalError::CommitUncertain(_))
    ));
    let _: Option<(Continuation, OpaqueSig, MachineError)> = None;

    let ep = Endpoint {
        wire: WireFormat::Responses,
        base_url: "http://127.0.0.1:8080/v1/responses?token=private&route=local"
            .parse()
            .unwrap(),
        api_key: None,
        headers: Vec::new(),
        chat_token_field: None,
        chat_reasoning: None,
    };
    let client = HttpClient::with_timeouts(
        ep.clone(),
        HttpTimeouts {
            headers: Duration::from_millis(250),
            ..HttpTimeouts::default()
        },
    )
    .unwrap();
    let provider = HttpProvider::from_client(client);
    let route = provider.execution_identity();
    assert_eq!(route, HttpProvider::new(ep).unwrap().execution_identity());
    assert!(route.contains("local"));
    assert!(!route.contains("private"));
}
