use std::{fs, path::PathBuf};

use ion_ai::{Content, Message, ModelExecution, ModelRef, Role, ToolCall, ToolResult, Usage};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{HistoryError, Session};
use crate::{
    ForkPoint, SessionEntry, ToolOutcome, ToolResultProjection, ToolSettlement,
    session::{CompactionPlanning, CompactionRetention},
};

fn fixture() -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("ion-history-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&root).unwrap();
    (root.clone(), root.join("session.sqlite"))
}

fn model() -> ModelRef {
    ModelRef {
        provider: "test".into(),
        model: "test".into(),
    }
}

fn execution() -> ModelExecution {
    ModelExecution {
        route: ion_ai::ModelRoute::direct(model(), ion_ai::ModelRouteReason::Auxiliary),
        returned_model: None,
    }
}

fn settlement(call_id: &str, name: &str, outcome: ToolOutcome) -> ToolSettlement {
    ToolSettlement {
        call_id: call_id.into(),
        name: name.into(),
        outcome,
    }
}

fn history_query(session: &Session, value: Value) -> Result<Value, HistoryError> {
    session
        .prepare_history(
            &serde_json::to_string(&value).unwrap(),
            session.entry_count().unwrap(),
        )?
        .read(&CancellationToken::new())
        .map(|output| {
            assert!(
                output.images.is_empty(),
                "document actions must not return typed images"
            );
            output.value
        })
}

fn read_all(session: &Session, entry: u64, limit: usize) -> Result<String, HistoryError> {
    let mut offset = 0;
    let mut document = String::new();
    loop {
        let value = history_query(
            session,
            json!({"action":"read","entry":entry,"offset":offset,"limit":limit}),
        )?;
        let page = &value["entry"];
        document.push_str(page["content"].as_str().unwrap());
        match page["next_offset"].as_u64() {
            Some(next) => {
                assert!(next > offset as u64);
                offset = usize::try_from(next).unwrap();
            }
            None => break,
        }
    }
    Ok(document)
}

#[test]
fn history_can_retrieve_a_completed_background_result_after_reopen() {
    use crate::{DelegationOutcome, DelegationOwnership, RequestReceipt, TurnEndReason};
    use std::{collections::BTreeSet, sync::Arc};

    let (root, session, _, record) = crate::session::delegation_tests::pending_for(
        false,
        DelegationOwnership::Background {
            owner: uuid::Uuid::now_v7(),
        },
    );
    let lease = Arc::new(());
    session.transfer_delegation(&record, &lease).unwrap();
    session
        .record_tool_result(
            1,
            ToolResult {
                call_id: "call".into(),
                name: "delegate".into(),
                result: json!({"id":record.run,"transferred":true}),
                images: vec![],
                is_error: false,
            },
        )
        .unwrap();
    session
        .end_turn(1, TurnEndReason::Completed, &BTreeSet::new())
        .unwrap();
    let answer = "BACKGROUND_RESULT_FROM_SETTLEMENT 🦀";
    session
        .settle_delegation(
            &record,
            DelegationOutcome::Joined {
                execution_timed_out: false,
                elapsed_ms: Some(12),
                partial_output: None,
                receipt: Some(RequestReceipt {
                    session: record.child,
                    key: record.request_key(),
                    turn: 1,
                    end: Some(TurnEndReason::Completed),
                }),
                error: None,
                answer: Some(answer.into()),
            },
        )
        .unwrap();
    let entry = session.entry_count().unwrap();
    let CompactionPlanning::Plan(plan) = session
        .compaction_plan(
            None,
            CompactionRetention::RecentBytes(0),
            usize::MAX,
            true,
            u64::MAX,
        )
        .unwrap()
    else {
        panic!("expected a settled compaction plan");
    };
    session
        .record_compaction(
            plan.through_entry,
            "Background work was started; its answer was omitted.".into(),
            execution(),
            Usage::unknown(),
        )
        .unwrap();
    let before = session.view().unwrap().entries;
    let path = session.file_path().unwrap().to_path_buf();
    drop(lease);
    drop(session);
    let reopened = Session::open(&path).unwrap();
    assert!(
        matches!(reopened.view().unwrap().delegations()[0].outcome.as_ref(), Some(DelegationOutcome::Joined { answer: Some(saved), .. }) if saved == answer)
    );
    let document: Value = serde_json::from_str(&read_all(&reopened, entry, 31).unwrap()).unwrap();
    assert_eq!(document["run"], record.run.to_string());
    assert_eq!(document["outcome"]["kind"], "joined");
    assert_eq!(document["outcome"]["answer"], answer);
    assert_eq!(document["outcome"]["end"], "completed");
    assert_eq!(document["outcome"]["elapsed_ms"], 12);
    assert!(document["outcome"].get("receipt").is_none());
    assert_eq!(
        document.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["notice", "outcome", "run"]
    );
    let copy = reopened.clone_to(root.join("copy.sqlite")).unwrap();
    assert!(copy.view().unwrap().delegations().is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&read_all(&copy, entry, 31).unwrap()).unwrap(),
        document
    );
    drop(copy);
    let found = history_query(
        &reopened,
        json!({"action":"search","query":"BACKGROUND_RESULT_FROM_SETTLEMENT"}),
    )
    .unwrap();
    assert!(
        found["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["entry"] == entry)
    );
    assert_eq!(reopened.view().unwrap().entries, before);
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn historical_settlements_preserve_unknown_failure_and_request_bounds() {
    use crate::{DelegationOutcome, DelegationPartialOutput, SessionError};

    for outcome in [
        DelegationOutcome::Unknown,
        DelegationOutcome::Joined {
            execution_timed_out: true,
            elapsed_ms: Some(17),
            partial_output: Some(DelegationPartialOutput {
                text: "PROVISIONAL 🦀".into(),
                truncated: true,
                observation_gap: true,
            }),
            receipt: None,
            error: Some("deadline exceeded".into()),
            answer: None,
        },
    ] {
        let (root, session, _, record) = crate::session::delegation_tests::pending_for(
            false,
            crate::DelegationOwnership::Foreground,
        );
        let bound = session.entry_count().unwrap();
        let frozen_list = session
            .prepare_history(r#"{"action":"list"}"#, bound)
            .unwrap();
        let frozen_read = session
            .prepare_history(&json!({"action":"read","entry":bound+1}).to_string(), bound)
            .unwrap();
        session.settle_delegation(&record, outcome.clone()).unwrap();
        let entry = session.entry_count().unwrap();
        assert!(matches!(
            frozen_read.read(&CancellationToken::new()),
            Err(HistoryError::Request(_))
        ));
        assert!(
            !frozen_list.read(&CancellationToken::new()).unwrap().value["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hit| hit["entry"] == entry)
        );
        let document: Value =
            serde_json::from_str(&read_all(&session, entry, 31).unwrap()).unwrap();
        match &outcome {
            DelegationOutcome::Unknown => {
                assert_eq!(document["outcome"], json!({"kind":"unknown"}))
            }
            DelegationOutcome::Joined { partial_output, .. } => {
                assert_eq!(document["outcome"]["execution_timed_out"], true);
                assert_eq!(document["outcome"]["elapsed_ms"], 17);
                assert_eq!(document["outcome"]["error"], "deadline exceeded");
                assert_eq!(document["outcome"]["partial_output"], json!(partial_output));
                assert!(document["outcome"]["answer"].is_null());
                assert!(document["outcome"]["end"].is_null());
            }
        }
        let hits = history_query(
            &session,
            json!({"action":"search","query":record.run.to_string()}),
        )
        .unwrap();
        assert_eq!(hits["entries"].as_array().unwrap().len(), 1);
        assert_eq!(hits["entries"][0]["entry"], entry);
        assert_eq!(hits["entries"][0]["run"], record.run.to_string());
        assert_eq!(hits["entries"][0]["state"], document["outcome"]["kind"]);
        for secret in ["child/v1", "parent/v1"] {
            assert!(history_query(&session, json!({"action":"search","query":secret})).unwrap()["entries"].as_array().unwrap().is_empty());
        }
        assert!(
            history_query(&session, json!({"action":"list","tool":"delegate"})).unwrap()["entries"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            history_query(&session, json!({"action":"read","entry":bound})),
            Err(HistoryError::Request(_))
        ));
        assert!(matches!(
            session
                .prepare_history(
                    &json!({"action":"image","entry":entry,"image":0}).to_string(),
                    entry
                )
                .unwrap()
                .read(&CancellationToken::new()),
            Err(HistoryError::Request(_))
        ));
        // A malformed typed state and a contradictory joined claim both fail
        // as storage corruption, never as an empty/missing historical answer.
        let path = if matches!(outcome, DelegationOutcome::Unknown) {
            "$.data.outcome.kind"
        } else {
            "$.data.outcome.error"
        };
        session.store().lock().unwrap().connection.execute(
            "UPDATE entries SET body=CAST(json_set(CAST(body AS TEXT),?2,NULL) AS BLOB) WHERE seq=?1",
            rusqlite::params![i64::try_from(entry).unwrap(), path],
        ).unwrap();
        for request in [
            json!({"action":"read","entry":entry}),
            json!({"action":"list"}),
            json!({"action":"search","query":"not present"}),
        ] {
            assert!(matches!(
                history_query(&session, request),
                Err(HistoryError::Session(SessionError::InvalidHistory))
            ));
        }
        let nil_run = serde_json::to_vec(&SessionEntry::DelegationSettled {
            run: uuid::Uuid::nil(),
            outcome,
        })
        .unwrap();
        session
            .store()
            .lock()
            .unwrap()
            .connection
            .execute(
                "UPDATE entries SET body=?2 WHERE seq=?1",
                rusqlite::params![i64::try_from(entry).unwrap(), nil_run],
            )
            .unwrap();
        assert!(matches!(
            history_query(&session, json!({"action":"read","entry":entry})),
            Err(HistoryError::Session(SessionError::InvalidHistory))
        ));
        drop(session);
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn image_retrieval_restores_a_compacted_user_attachment_to_the_model() {
    use crate::{Agent, AgentLimits, ToolSet};
    use ion_ai::{
        ModelResponse, ModelStreamEvent, ResponseTermination, Script, ScriptedModelService,
    };
    use std::sync::Arc;

    let (root, path) = fixture();
    let session = Arc::new(Session::create(&path, None).unwrap());
    let first = ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255])
        .unwrap()
        .content;
    let second = ion_ai::normalize_rgba(1, 1, vec![255, 0, 0, 255])
        .unwrap()
        .content;
    let (turn, _) = session
        .begin_turn_message(
            Message {
                role: Role::User,
                content: vec![
                    Content::Text("Two screenshots".into()),
                    Content::Image(first),
                    Content::Text("Second screenshot".into()),
                    Content::Image(second.clone()),
                ],
                provider_replay: None,
            },
            model(),
        )
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("Observed".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let CompactionPlanning::Plan(plan) = session
        .compaction_plan(
            None,
            CompactionRetention::RecentBytes(0),
            usize::MAX,
            true,
            u64::MAX,
        )
        .unwrap()
    else {
        panic!("expected a settled compaction plan");
    };
    session
        .record_compaction(
            plan.through_entry,
            "Earlier screenshots were discussed.".into(),
            execution(),
            Usage::unknown(),
        )
        .unwrap();
    let before = session.view().unwrap().entries;
    let source = before
        .iter()
        .position(|entry| matches!(entry, SessionEntry::TurnStarted { .. }))
        .unwrap() as u64
        + 1;
    let response = |content| {
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content,
                provider_replay: None,
            },
            usage: Usage::unknown(),
            termination: ResponseTermination::Completed,
            returned_model: None,
        })])
    };
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::ToolCall(ToolCall {
            id: "recover-picture".into(),
            name: "history".into(),
            arguments: json!({"action":"image","entry":source,"image":1}),
            raw_arguments: None,
        })]),
        response(vec![Content::Text("Recovered".into())]),
    ]));
    let agent = Agent::with_tool_set(
        scripts.clone(),
        Arc::new(ToolSet::new([]).with_history(crate::ToolExposure::Direct)),
        model(),
    )
    .with_limits(AgentLimits {
        image_input: true,
        ..AgentLimits::default()
    });
    agent
        .submit(
            session.clone(),
            "Inspect the second screenshot again".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let requests = scripts.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[0]
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|part| matches!(part, Content::Image(_)))
    );
    let result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|part| match part {
            Content::ToolResult(result) if result.name == "history" => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(!result.is_error, "{}", result.result);
    assert_eq!(result.images.as_slice(), std::slice::from_ref(&second));
    assert_eq!(result.result["entry"], source);
    assert_eq!(result.result["image_index"], 1);
    assert!(!result.result.to_string().contains(second.data()));
    assert_eq!(
        &session.view().unwrap().entries[..before.len()],
        before.as_slice()
    );
    session.shutdown().await.unwrap();
    drop((agent, session));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn image_reads_recover_steering_and_withheld_observations_without_crossing_their_bound() {
    let (root, path) = fixture();
    let session = Session::create(&path, None).unwrap();
    let first = ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255])
        .unwrap()
        .content;
    let second = ion_ai::normalize_rgba(1, 1, vec![255, 0, 0, 255])
        .unwrap()
        .content;
    let (turn, _) = session.begin_turn("Images".into(), model()).unwrap();
    session
        .record_steerings(
            turn,
            vec![Message {
                role: Role::User,
                content: vec![
                    Content::Text("Steered picture".into()),
                    Content::Image(first.clone()),
                ],
                provider_replay: None,
            }],
        )
        .unwrap();
    let steering = session.entry_count().unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: ["picture", "opaque", "unknown", "skipped"]
                    .into_iter()
                    .map(|id| {
                        Content::ToolCall(ToolCall {
                            id: id.into(),
                            name: "picture".into(),
                            arguments: json!({}),
                            raw_arguments: None,
                        })
                    })
                    .collect(),
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let bound = session.entry_count().unwrap();
    let picture = bound + 1;
    let query = json!({"action":"image","entry":picture,"image":1}).to_string();
    let frozen = session.prepare_history(&query, bound).unwrap();
    session
        .record_tool_result_with_context(
            turn,
            ToolResult {
                call_id: "picture".into(),
                name: "picture".into(),
                result: json!({"historical":true}),
                images: vec![first.clone(), second.clone()],
                is_error: false,
            },
            ToolResultProjection::ImagesUnsupported,
            None,
        )
        .unwrap();
    assert!(
        !serde_json::to_string(&session.context_messages().unwrap())
            .unwrap()
            .contains(second.data())
    );
    assert!(matches!(
        frozen.read(&CancellationToken::new()),
        Err(HistoryError::Request(_))
    ));
    let observed = session
        .prepare_history(&query, picture)
        .unwrap()
        .read(&CancellationToken::new())
        .unwrap();
    assert_eq!(observed.images.as_slice(), std::slice::from_ref(&second));
    assert_eq!(observed.value["kind"], "tool_result");
    assert_eq!(observed.value["image_count"], 2);
    assert_eq!(observed.value["image_index"], 1);
    assert_eq!(observed.value["provenance"]["through_entry"], picture);
    assert_eq!(observed.value["provenance"]["historical"], true);
    assert!(!observed.value.to_string().contains(second.data()));
    let steered = session
        .prepare_history(
            &json!({"action":"image","entry":steering,"image":0}).to_string(),
            picture,
        )
        .unwrap()
        .read(&CancellationToken::new())
        .unwrap();
    assert_eq!(steered.images, [first]);
    assert_eq!(steered.value["kind"], "steering");
    assert_eq!(steered.value["image_count"], 1);
    // An opaque output containing valid image-shaped JSON grants no image access.
    session
        .record_tool_result(
            turn,
            ToolResult {
                call_id: "opaque".into(),
                name: "picture".into(),
                result: json!({"Image":second,"images":[second]}),
                images: Vec::new(),
                is_error: false,
            },
        )
        .unwrap();
    let opaque = session.entry_count().unwrap();
    session
        .record_tool_settlement_with_context(
            turn,
            session.tool_occurrence(turn, "unknown").unwrap(),
            settlement("unknown", "picture", ToolOutcome::Unknown),
            None,
        )
        .unwrap();
    let unknown = session.entry_count().unwrap();
    session
        .record_tool_settlement_with_context(
            turn,
            session.tool_occurrence(turn, "skipped").unwrap(),
            settlement(
                "skipped",
                "picture",
                ToolOutcome::NotDispatched {
                    reason: "not admitted".into(),
                },
            ),
            None,
        )
        .unwrap();
    let skipped = session.entry_count().unwrap();
    for (entry, image) in [
        (1, 0),
        (bound, 0),
        (picture, 2),
        (opaque, 0),
        (unknown, 0),
        (skipped, 0),
        (skipped + 1, 0),
    ] {
        let query = json!({"action":"image","entry":entry,"image":image}).to_string();
        assert!(
            matches!(
                session
                    .prepare_history(&query, skipped)
                    .unwrap()
                    .read(&CancellationToken::new()),
                Err(HistoryError::Request(_))
            ),
            "{query}"
        );
    }
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn image_reads_validate_arguments_and_report_malformed_retained_images_as_storage_failures() {
    let (root, path) = fixture();
    let session = Session::create(&path, None).unwrap();
    let image = ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255])
        .unwrap()
        .content;
    session
        .begin_turn_message(
            Message {
                role: Role::User,
                content: vec![
                    Content::Text("Stored picture".into()),
                    Content::Image(image),
                ],
                provider_replay: None,
            },
            model(),
        )
        .unwrap();
    let entry = session.entry_count().unwrap();
    for query in [
        json!({"action":"image","entry":entry}),
        json!({"action":"image","image":0}),
        json!({"action":"image","entry":0,"image":0}),
        json!({"action":"image","entry":entry,"image":null}),
        json!({"action":"image","entry":entry,"image":-1}),
        json!({"action":"image","entry":entry,"image":u64::MAX}),
        json!({"action":"image","entry":entry,"image":0,"offset":0}),
    ] {
        assert!(
            matches!(
                session.prepare_history(&query.to_string(), entry),
                Err(HistoryError::Request(_))
            ),
            "{query}"
        );
    }
    let read = session
        .prepare_history(
            &json!({"action":"image","entry":entry,"image":0}).to_string(),
            entry,
        )
        .unwrap();
    let stop = CancellationToken::new();
    stop.cancel();
    assert!(matches!(read.read(&stop), Err(HistoryError::Request(_))));
    let seq = i64::try_from(entry).unwrap();
    let original: Vec<u8> = session
        .lock_store()
        .unwrap()
        .connection
        .query_row("SELECT body FROM entries WHERE seq=?1", [seq], |row| {
            row.get(0)
        })
        .unwrap();
    for malformed in [
        json!(null),
        json!({"mime_type":"image/png","data":"not base64"}),
    ] {
        // Preserve the journal's kind-first envelope so this reaches image
        // decoding, rather than failing the bounded kind-prefix reader first.
        session
            .lock_store()
            .unwrap()
            .connection
            .execute(
                "UPDATE entries SET body=CAST(json_set(CAST(?1 AS TEXT),'$.data.input.content[1].Image',json(?2)) AS BLOB) WHERE seq=?3",
                rusqlite::params![original, malformed.to_string(), seq],
            )
            .unwrap();
        assert!(matches!(
            read.read(&CancellationToken::new()),
            Err(HistoryError::Session(super::SessionError::InvalidHistory))
        ));
    }
    session
        .lock_store()
        .unwrap()
        .connection
        .execute(
            "UPDATE entries SET body=?1 WHERE seq=?2",
            rusqlite::params![original, seq],
        )
        .unwrap();
    let mut recovered = read.read(&CancellationToken::new()).unwrap();
    assert_eq!(recovered.images.len(), 1);
    let image = recovered.images.pop().unwrap();
    session
        .record_assistant(
            1,
            Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "stored-tool-image".into(),
                    name: "picture".into(),
                    arguments: json!({}),
                    raw_arguments: None,
                })],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    session
        .record_tool_result(
            1,
            ToolResult {
                call_id: "stored-tool-image".into(),
                name: "picture".into(),
                result: json!({}),
                images: vec![image],
                is_error: false,
            },
        )
        .unwrap();
    let entry = session.entry_count().unwrap();
    let seq = i64::try_from(entry).unwrap();
    let read = session
        .prepare_history(
            &json!({"action":"image","entry":entry,"image":0}).to_string(),
            entry,
        )
        .unwrap();
    let original: Vec<u8> = session
        .lock_store()
        .unwrap()
        .connection
        .query_row("SELECT body FROM entries WHERE seq=?1", [seq], |row| {
            row.get(0)
        })
        .unwrap();
    let tool_body: Value = serde_json::from_slice(&original).unwrap();
    let json_looking_string =
        tool_body["data"]["result"]["outcome"]["output"]["images"][0].to_string();
    for malformed in [
        json!(null),
        json!(1),
        json!("not JSON"),
        json!({}),
        json!(json_looking_string),
    ] {
        session
            .lock_store()
            .unwrap()
            .connection
            .execute(
                "UPDATE entries SET body=CAST(json_set(CAST(?1 AS TEXT),'$.data.result.outcome.output.images[0]',json(?2)) AS BLOB) WHERE seq=?3",
                rusqlite::params![original, malformed.to_string(), seq],
            )
            .unwrap();
        assert!(matches!(
            read.read(&CancellationToken::new()),
            Err(HistoryError::Session(super::SessionError::InvalidHistory))
        ));
    }
    session
        .lock_store()
        .unwrap()
        .connection
        .execute(
            "UPDATE entries SET body=?1 WHERE seq=?2",
            rusqlite::params![original, seq],
        )
        .unwrap();
    assert_eq!(
        read.read(&CancellationToken::new()).unwrap().images.len(),
        1
    );
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compaction_keeps_original_tool_output_bounded_states_and_utf8_pages() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let (turn, _) = session
        .begin_turn("investigate historical evidence".into(), model())
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Text("calling exec".into()),
                    Content::ToolCall(ToolCall {
                        id: "duplicate-call-id".into(),
                        name: "exec".into(),
                        arguments: json!({"command":"historical command"}),
                        raw_arguments: None,
                    }),
                ],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let large_output = json!({
        "stdout": format!("HISTORY_NEEDLE_START 😀 {}😀 Ran 8 tests in 0.01s\nOK\n", "雪".repeat(4000)),
        "exit_code": 0
    });
    session
        .record_tool_result_with_context(
            turn,
            ToolResult {
                call_id: "duplicate-call-id".into(),
                name: "exec".into(),
                result: large_output.clone(),
                images: Vec::new(),
                is_error: false,
            },
            ToolResultProjection::RequestLimitExceeded,
            None,
        )
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "not-dispatched".into(),
                    name: "exec".into(),
                    arguments: json!({"command":"never dispatch"}),
                    raw_arguments: None,
                })],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    session
        .record_tool_settlement_with_context(
            turn,
            session.tool_occurrence(turn, "not-dispatched").unwrap(),
            settlement(
                "not-dispatched",
                "exec",
                ToolOutcome::NotDispatched {
                    reason: "test dispatch refusal".into(),
                },
            ),
            None,
        )
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("answer after evidence".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let (second, _) = session.begin_turn("later turn".into(), model()).unwrap();
    session
        .record_assistant(
            second,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("later answer".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let CompactionPlanning::Plan(plan) = session
        .compaction_plan(
            None,
            CompactionRetention::RecentBytes(0),
            usize::MAX,
            true,
            u64::MAX,
        )
        .unwrap()
    else {
        panic!("expected a settled compaction plan");
    };
    session
        .record_compaction(
            plan.through_entry,
            "summary omits the historical needle".into(),
            execution(),
            Usage::unknown(),
        )
        .unwrap();
    let view = session.view().unwrap();
    assert!(
        !serde_json::to_string(&session.context_messages().unwrap())
            .unwrap()
            .contains("HISTORY_NEEDLE_START")
    );
    let tool_entry = view
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::ToolResult { result, .. } if result.call_id == "duplicate-call-id"))
        .unwrap() as u64
        + 1;

    let found = history_query(
        &session,
        json!({"action":"search","query":"history_needle_start"}),
    )
    .unwrap();
    assert_eq!(found["provenance"]["historical"], true);
    assert_eq!(found["provenance"]["through_entry"], view.entries.len());
    assert_eq!(found["entries"].as_array().unwrap().len(), 1);
    let hit = &found["entries"][0];
    assert_eq!(hit["entry"], tool_entry);
    assert_eq!(hit["kind"], "tool_result");
    assert_eq!(hit["state"], "observed");
    assert_eq!(hit["is_error"], false);
    assert_eq!(
        hit["tool"],
        json!({"call_id":"duplicate-call-id","name":"exec"})
    );
    assert!(
        hit["preview"]
            .as_str()
            .unwrap()
            .contains("HISTORY_NEEDLE_START")
    );

    let tail = history_query(
        &session,
        json!({"action":"search","query":"ran 8 tests","tool":"exec"}),
    )
    .unwrap();
    assert_eq!(tail["entries"][0]["entry"], tool_entry);
    let preview = tail["entries"][0]["preview"].as_str().unwrap();
    assert!(preview.contains("Ran 8 tests"), "{preview}");
    assert!(preview.len() <= 384);
    assert_eq!(tail["entries"][0]["preview_truncated"], true);

    let document = read_all(&session, tool_entry, 7).unwrap();
    let decoded: Value = serde_json::from_str(&document).unwrap();
    assert_eq!(decoded, large_output);
    let emoji = document.find('😀').unwrap();
    assert!(
        history_query(
            &session,
            json!({"action":"read","entry":tool_entry,"offset":emoji + 1,"limit":32})
        )
        .is_err()
    );

    let not_dispatched_entry = view
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::ToolResult { result, .. } if result.call_id == "not-dispatched"))
        .unwrap() as u64
        + 1;
    let not_dispatched = read_all(&session, not_dispatched_entry, 64).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&not_dispatched).unwrap(),
        json!({"state":"not_dispatched","reason":"test dispatch refusal"})
    );

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        session
            .prepare_history(
                &json!({"action":"list"}).to_string(),
                session.entry_count().unwrap()
            )
            .unwrap()
            .read(&cancelled)
            .is_err()
    );

    // Reopen and a copy preserve the exact coordinate and original output.
    drop(session);
    let reopened = Session::open(&path).unwrap();
    assert_eq!(read_all(&reopened, tool_entry, 4096).unwrap(), document);
    let clone = reopened.clone_to(root.join("clone.sqlite")).unwrap();
    assert_eq!(read_all(&clone, tool_entry, 4096).unwrap(), document);
    let fork = reopened
        .fork_to(root.join("fork.sqlite"), ForkPoint::AfterTurn(1))
        .unwrap();
    assert_eq!(read_all(&fork, tool_entry, 4096).unwrap(), document);
    drop((fork, clone, reopened));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn tool_result_documents_preserve_json_scalar_types() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let (turn, _) = session.begin_turn("scalars".into(), model()).unwrap();
    let values = [
        json!(true),
        json!(false),
        json!(null),
        json!("line\n雪"),
        json!(42),
        json!(1.5),
    ];
    let calls = values
        .iter()
        .enumerate()
        .map(|(index, _)| {
            Content::ToolCall(ToolCall {
                id: format!("scalar-{index}"),
                name: "scalar".into(),
                arguments: json!({}),
                raw_arguments: None,
            })
        })
        .collect::<Vec<_>>();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: calls,
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    for (index, value) in values.iter().enumerate() {
        session
            .record_tool_result(
                turn,
                ToolResult {
                    call_id: format!("scalar-{index}"),
                    name: "scalar".into(),
                    result: value.clone(),
                    images: Vec::new(),
                    is_error: false,
                },
            )
            .unwrap();
    }
    let view = session.view().unwrap();
    for (index, value) in values.iter().enumerate() {
        let entry = view
            .entries
            .iter()
            .position(|entry| matches!(entry, SessionEntry::ToolResult { result, .. } if result.call_id == format!("scalar-{index}")))
            .unwrap() as u64
            + 1;
        assert_eq!(
            read_all(&session, entry, 64).unwrap(),
            serde_json::to_string(value).unwrap()
        );
    }
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn search_metadata_is_bounded_while_entry_coordinates_stay_authoritative() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let (turn, _) = session
        .begin_turn("bounded metadata".into(), model())
        .unwrap();
    let long_call_id = format!(
        "CALL_PREFIX{}雪{}",
        "x".repeat(super::records::MAX_METADATA_BYTES - "CALL_PREFIX".len() - 1),
        "y".repeat(1_024)
    );
    let long_name = format!("exec{}", "n".repeat(1_024));
    let exact_call_id = format!(
        "EXACT{}",
        "z".repeat(super::records::MAX_METADATA_BYTES - "EXACT".len())
    );
    let exact_name = long_name[..super::records::MAX_METADATA_BYTES].to_owned();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::ToolCall(ToolCall {
                        id: long_call_id.clone(),
                        name: long_name.clone(),
                        arguments: json!({}),
                        raw_arguments: None,
                    }),
                    Content::ToolCall(ToolCall {
                        id: exact_call_id.clone(),
                        name: exact_name.clone(),
                        arguments: json!({}),
                        raw_arguments: None,
                    }),
                ],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    for (call_id, name) in [
        (long_call_id.clone(), long_name.clone()),
        (exact_call_id.clone(), exact_name.clone()),
    ] {
        session
            .record_tool_result(
                turn,
                ToolResult {
                    call_id,
                    name,
                    result: json!({"ok":true}),
                    images: Vec::new(),
                    is_error: false,
                },
            )
            .unwrap();
    }
    let view = session.view().unwrap();
    let long_entry = view
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::ToolResult { result, .. } if result.call_id == long_call_id))
        .unwrap() as u64
        + 1;
    let found = history_query(&session, json!({"action":"search","query":"CALL_PREFIX"})).unwrap();
    assert_eq!(found["entries"].as_array().unwrap().len(), 1, "{found}");
    let hit = &found["entries"][0];
    assert_eq!(hit["entry"], long_entry);
    assert_eq!(hit["tool_truncated"], true);
    let expected_call_id = &long_call_id[..super::records::MAX_METADATA_BYTES - 1];
    let expected_name = &long_name[..super::records::MAX_METADATA_BYTES];
    assert_eq!(hit["tool"]["call_id"], expected_call_id);
    assert_eq!(hit["tool"]["name"], expected_name);
    let read = history_query(&session, json!({"action":"read","entry":long_entry})).unwrap();
    let metadata = &read["entry"];
    assert_eq!(metadata["tool_truncated"], true);
    assert_eq!(metadata["tool"]["call_id"], expected_call_id);
    assert_eq!(metadata["tool"]["name"], expected_name);
    assert!(
        read_all(&session, long_entry, 64)
            .unwrap()
            .contains("{\"ok\":true}")
    );

    let exact = history_query(&session, json!({"action":"search","query":"EXACT"})).unwrap();
    assert_eq!(exact["entries"].as_array().unwrap().len(), 1, "{exact}");
    let exact_hit = &exact["entries"][0];
    assert!(exact_hit.get("tool_truncated").is_none());
    assert_eq!(exact_hit["tool"]["call_id"], exact_call_id);
    assert_eq!(exact_hit["tool"]["name"], exact_name);
    let exact_entry = exact_hit["entry"].as_u64().unwrap();
    let exact_read = history_query(&session, json!({"action":"read","entry":exact_entry})).unwrap();
    assert!(exact_read["entry"].get("tool_truncated").is_none());
    assert_eq!(exact_read["entry"]["tool"]["call_id"], exact_call_id);
    assert_eq!(exact_read["entry"]["tool"]["name"], exact_name);
    // These two tools have identical displayed names after truncation. A
    // selector must compare the full stored name, not the bounded metadata.
    for action in ["search", "list"] {
        let mut query = json!({"action":action,"tool":exact_name});
        if action == "search" {
            query["query"] = json!("ok");
        }
        let selected = history_query(&session, query).unwrap();
        let coordinates = selected["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["entry"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(coordinates, [exact_entry]);
        assert_eq!(selected["provenance"]["tool"], exact_name);
    }
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn private_shell_thinking_replay_and_image_bytes_are_excluded_from_search_and_read() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let private = session
        .admit_user_shell("printf PRIVATE_SHELL_COMMAND".into(), true)
        .unwrap();
    session
        .record_user_shell(
            private,
            crate::ToolOutput::success(json!({"stdout":"PRIVATE_SHELL_OUTPUT"})),
            None,
        )
        .unwrap();
    let public = session
        .admit_user_shell("printf PUBLIC_SHELL_COMMAND".into(), false)
        .unwrap();
    session
        .record_user_shell(
            public,
            crate::ToolOutput::success(json!({"stdout":"PUBLIC_SHELL_OUTPUT"})),
            None,
        )
        .unwrap();
    let (turn, _) = session
        .begin_turn("inspect picture".into(), model())
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Thinking("THINKING_SECRET_BETA".into()),
                    Content::Text("calling picture".into()),
                    Content::ToolCall(ToolCall {
                        id: "picture-call".into(),
                        name: "picture".into(),
                        arguments: json!({}),
                        raw_arguments: None,
                    }),
                ],
                provider_replay: Some(ion_ai::ProviderReplay::new(
                    "test",
                    "opaque",
                    json!("REPLAY_SECRET_BETA"),
                )),
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let image = ion_ai::ImageContent::from_bytes(PNG).unwrap();
    let image_prefix = image.data()[..24].to_owned();
    session
        .record_tool_result(
            turn,
            ToolResult {
                call_id: "picture-call".into(),
                name: "picture".into(),
                result: json!({"path":"picture.png"}),
                images: vec![image],
                is_error: false,
            },
        )
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("picture observed".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let view = session.view().unwrap();
    let private_entry = view
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::UserShellAdmitted { command, .. } if command.contains("PRIVATE_SHELL_COMMAND")))
        .unwrap() as u64
        + 1;
    for hidden in [
        "PRIVATE_SHELL_COMMAND",
        "PRIVATE_SHELL_OUTPUT",
        "THINKING_SECRET_BETA",
        "REPLAY_SECRET_BETA",
        image_prefix.as_str(),
    ] {
        let found = history_query(&session, json!({"action":"search","query":hidden})).unwrap();
        assert!(
            found["entries"].as_array().unwrap().is_empty(),
            "{hidden}: {found}"
        );
    }
    assert!(history_query(&session, json!({"action":"read","entry":private_entry})).is_err());
    let public_found = history_query(
        &session,
        json!({"action":"search","query":"PUBLIC_SHELL_COMMAND"}),
    )
    .unwrap();
    assert_eq!(public_found["entries"].as_array().unwrap().len(), 1);
    assert_eq!(public_found["entries"][0]["state"], "observed");
    let public_entry = public_found["entries"][0]["entry"].as_u64().unwrap();
    let public_document = read_all(&session, public_entry, 64).unwrap();
    assert!(public_document.contains("PUBLIC_SHELL_COMMAND"));
    assert!(public_document.contains("PUBLIC_SHELL_OUTPUT"));
    assert!(!public_document.contains("PRIVATE"));

    let picture = history_query(&session, json!({"action":"search","query":"picture"})).unwrap();
    let picture_hit = picture["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == "tool_result")
        .unwrap();
    assert_eq!(picture_hit["image_count"], 1);
    assert_eq!(picture_hit["images_omitted"], true);
    let picture_entry = picture_hit["entry"].as_u64().unwrap();
    let picture_document = read_all(&session, picture_entry, 64).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&picture_document).unwrap(),
        json!({"path":"picture.png"})
    );
    let assistant = picture["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["kind"] == "assistant"
                && entry["preview"]
                    .as_str()
                    .unwrap()
                    .contains("calling picture")
        })
        .unwrap();
    let assistant_document = read_all(&session, assistant["entry"].as_u64().unwrap(), 64).unwrap();
    assert!(assistant_document.contains("calling picture"));
    assert!(!assistant_document.contains("THINKING_SECRET_BETA"));
    assert!(!assistant_document.contains("REPLAY_SECRET_BETA"));
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn search_cursor_scan_bound_and_committed_upper_snapshot_are_truthful() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    // Leave the matching record beyond one bounded page of newer physical
    // entries.
    let needle = session
        .admit_user_shell("printf OLD_UNIQUE_NEEDLE".into(), false)
        .unwrap();
    session
        .record_user_shell(
            needle,
            crate::ToolOutput::success(json!({"stdout":"OLD_UNIQUE_NEEDLE"})),
            None,
        )
        .unwrap();
    for index in 0..(super::MAX_SCAN_ENTRIES + 8) {
        let admission = session
            .admit_user_shell(format!("printf filler-{index}"), false)
            .unwrap();
        session
            .record_user_shell(
                admission,
                crate::ToolOutput::success(json!({"stdout":format!("filler-{index}")})),
                None,
            )
            .unwrap();
    }
    let committed_upper = session.entry_count().unwrap();
    let prepared = session
        .prepare_history(
            &json!({"action":"search","query":"OLD_UNIQUE_NEEDLE"}).to_string(),
            session.entry_count().unwrap(),
        )
        .unwrap();
    let first = prepared.read(&CancellationToken::new()).unwrap().value;
    assert!(first["entries"].as_array().unwrap().is_empty(), "{first}");
    assert!(first["scanned_entries"].as_u64().unwrap() <= super::MAX_SCAN_ENTRIES as u64);
    let mut cursor = first["next_before"].as_u64().unwrap();
    let mut found = None;
    for _ in 0..8 {
        let page = history_query(
            &session,
            json!({"action":"search","query":"OLD_UNIQUE_NEEDLE","before":cursor}),
        )
        .unwrap();
        if let Some(hit) = page["entries"].as_array().unwrap().first() {
            found = Some(hit["entry"].as_u64().unwrap());
            break;
        }
        cursor = page["next_before"].as_u64().unwrap();
    }
    assert_eq!(found, Some(needle));

    // A prepared read cannot see later commits, including a read of their exact
    // entry coordinate.
    let stale_read = session
        .prepare_history(
            &json!({"action":"read","entry":committed_upper + 1}).to_string(),
            session.entry_count().unwrap(),
        )
        .unwrap();
    let later = session
        .admit_user_shell("printf LATER_COMMIT".into(), false)
        .unwrap();
    session
        .record_user_shell(
            later,
            crate::ToolOutput::success(json!({"stdout":"LATER_COMMIT"})),
            None,
        )
        .unwrap();
    let bounded = prepared.read(&CancellationToken::new()).unwrap().value;
    assert_eq!(bounded["provenance"]["through_entry"], committed_upper);
    assert!(
        bounded["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["entry"].as_u64().unwrap() <= committed_upper)
    );
    assert!(stale_read.read(&CancellationToken::new()).is_err());
    assert_eq!(session.entry_count().unwrap(), later + 1);
    assert!(
        session
            .prepare_history(
                &json!({"action":"search","query":""}).to_string(),
                session.entry_count().unwrap()
            )
            .is_err()
    );
    assert!(
        session
            .prepare_history(
                &json!({"action":"list","limit":0}).to_string(),
                session.entry_count().unwrap()
            )
            .is_err()
    );
    for invalid in [
        json!({"action":"search","query":"x","before":null}),
        json!({"action":"list","before":null}),
        json!({"action":"list","tool":null}),
        json!({"action":"list","tool":" "}),
        json!({"action":"search","query":"Ran","tool":"x".repeat(513)}),
    ] {
        assert!(
            session
                .prepare_history(&invalid.to_string(), session.entry_count().unwrap())
                .is_err(),
            "{invalid}"
        );
    }
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn read_offset_is_bounded_by_projected_document_size_not_stored_entry_bytes() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let (turn, _) = session
        .begin_turn("short projected document".into(), model())
        .unwrap();
    let entry = session
        .view()
        .unwrap()
        .entries
        .iter()
        .position(|entry| {
            matches!(entry, SessionEntry::TurnStarted { turn: candidate, .. } if *candidate == turn)
        })
        .unwrap() as u64
        + 1;
    let total = history_query(&session, json!({"action":"read","entry":entry}))
        .unwrap()["entry"]["total_bytes"]
        .as_u64()
        .unwrap();
    let offset = crate::session::MAX_ENTRY_BYTES + 1;
    assert!(u64::try_from(offset).unwrap() > total);

    let prepared = session
        .prepare_history(
            &json!({"action":"read","entry":entry,"offset":offset}).to_string(),
            session.entry_count().unwrap(),
        )
        .unwrap();
    let error = prepared.read(&CancellationToken::new()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("history read offset {offset} exceeds document size {total}")
    );
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prepared_history_does_not_join_shell_settlement_committed_after_its_bound() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let admission = session
        .admit_user_shell("printf PREPARED_SHELL_COMMAND".into(), false)
        .unwrap();
    let prepared_read = session
        .prepare_history(
            &json!({"action":"read","entry":admission}).to_string(),
            session.entry_count().unwrap(),
        )
        .unwrap();
    let prepared_search = session
        .prepare_history(
            &json!({"action":"search","query":"PREPARED_SHELL_OUTPUT"}).to_string(),
            session.entry_count().unwrap(),
        )
        .unwrap();
    session
        .record_user_shell(
            admission,
            crate::ToolOutput::success(json!({"stdout":"PREPARED_SHELL_OUTPUT"})),
            None,
        )
        .unwrap();

    let bounded = prepared_read.read(&CancellationToken::new()).unwrap().value;
    assert_eq!(bounded["provenance"]["through_entry"], admission);
    let document: Value =
        serde_json::from_str(bounded["entry"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(document["outcome"]["state"], "unknown");
    assert!(!document.to_string().contains("PREPARED_SHELL_OUTPUT"));

    let search = prepared_search
        .read(&CancellationToken::new())
        .unwrap()
        .value;
    assert!(search["entries"].as_array().unwrap().is_empty(), "{search}");
    let fresh = read_all(&session, admission, 64).unwrap();
    assert!(fresh.contains("PREPARED_SHELL_OUTPUT"));
    assert!(fresh.contains("\"state\":\"observed\""));
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn search_charges_a_shell_settlement_outside_its_cursor_window() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let output = format!("HUGE_SETTLEMENT_OUTPUT{}", "x".repeat(9 * 1024 * 1024));
    let admission = session
        .admit_user_shell("printf HUGE_SETTLEMENT_COMMAND".into(), false)
        .unwrap();
    session
        .record_user_shell(
            admission,
            crate::ToolOutput::success(json!({"stdout":output})),
            None,
        )
        .unwrap();
    let page = history_query(
        &session,
        json!({
            "action":"search",
            "query":"HUGE_SETTLEMENT_OUTPUT",
            "before":admission + 1
        }),
    )
    .unwrap();
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    assert_eq!(page["entries"][0]["entry"], admission);
    assert_eq!(page["entries"][0]["state"], "observed");
    assert!(
        page["scanned_bytes"].as_u64().unwrap() >= output.len() as u64,
        "{page}"
    );
    assert_eq!(page["oversized_entry"], true);
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn search_previews_show_the_matching_message_part_and_shell_output() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    let text = format!("a\0{} LATE_EVIDENCE", "😀".repeat(500));
    let content = vec![
        Content::Text("unrelated first part".into()),
        Content::Text(text.clone()),
    ];
    let (turn, _) = session
        .begin_turn_message(
            Message {
                role: Role::User,
                content: content.clone(),
                provider_replay: None,
            },
            model(),
        )
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content,
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let admission = session
        .admit_user_shell("printf original-command".into(), false)
        .unwrap();
    session
        .record_user_shell(
            admission,
            crate::ToolOutput::success(json!({"stdout":text})),
            None,
        )
        .unwrap();
    let found =
        history_query(&session, json!({"action":"search","query":"LATE_EVIDENCE"})).unwrap();
    let entries = found["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    for entry in entries {
        let preview = entry["preview"].as_str().unwrap();
        assert!(preview.contains("LATE_EVIDENCE"), "{entry}");
        assert!(preview.len() <= 384);
        assert_eq!(entry["preview_truncated"], true);
    }
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn list_is_newest_first_and_pages_without_repeating_or_skipping_entries() {
    let (root, path) = fixture();
    let session = Session::create(&path, Some(&root)).unwrap();
    for index in 0..12 {
        let admission = session
            .admit_user_shell(format!("printf list-{index}"), false)
            .unwrap();
        session
            .record_user_shell(
                admission,
                crate::ToolOutput::success(json!({"stdout":format!("list-{index}")})),
                None,
            )
            .unwrap();
    }
    let first = history_query(&session, json!({"action":"list","limit":5})).unwrap();
    let entries = first["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0]["entry"], 23);
    assert_eq!(entries[4]["entry"], 15);
    let next = first["next_before"].as_u64().unwrap();
    assert_eq!(next, 15);
    let second = history_query(&session, json!({"action":"list","limit":5,"before":next})).unwrap();
    let entries = second["entries"].as_array().unwrap();
    assert_eq!(entries[0]["entry"], 13);
    assert_eq!(entries[4]["entry"], 5);
    drop(session);
    fs::remove_dir_all(root).unwrap();
}
