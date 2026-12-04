//! Shared JSONL projection of committed coding events and provisional progress.
use ion_app::ReturnReason;
use ion_core::AgentEvent;
use serde_json::{Value, json};

pub(super) fn return_reason(reason: &ReturnReason) -> &'static str {
    match reason {
        ReturnReason::Stopped => "stopped",
        ReturnReason::Cleared => "cleared",
        ReturnReason::TurnEnded => "turn_ended",
        ReturnReason::NotAccepted => "not_accepted",
        ReturnReason::PredecessorFailed => "predecessor_failed",
        ReturnReason::Preparation(_) => "preparation_failed",
    }
}

pub(super) fn event_record(event: &AgentEvent) -> Value {
    match event {
        AgentEvent::CompletionCommitted {
            turn,
            notices,
            new_turn,
            ..
        } => {
            json!({"type":"completion_committed","turn":turn,"notices":notices,"new_turn":new_turn,"automated":true})
        }
        AgentEvent::TurnResumed { point } => json!({"type":"turn_resumed","point":point}),
        // This receipt stream does not echo normalized file contents or image data.
        AgentEvent::TurnAccepted { turn, .. } => json!({"type":"turn_accepted","turn":turn}),
        AgentEvent::TurnEnded { turn, reason, .. } => {
            json!({"type":"turn_ended","turn":turn,"reason":reason})
        }
        AgentEvent::ModelOutputObserved => json!({"type":"model_output_observed"}),
        AgentEvent::TextDelta { block, text } => {
            json!({"type":"text_delta","block":block,"text":text})
        }
        AgentEvent::ThinkingDelta { block, text } => {
            json!({"type":"thinking_delta","block":block,"text":text})
        }
        AgentEvent::AssistantCommitted {
            turn,
            content,
            tool_activities,
            termination,
            ..
        } => {
            json!({"type":"assistant_committed","turn":turn,"content":content,"tool_activities":tool_activities,"termination":termination})
        }
        AgentEvent::SteeringCommitted { turn, input, .. } => {
            json!({"type":"steering_committed","turn":turn,"input":input})
        }
        AgentEvent::ProviderRetry {
            attempt,
            max_retries,
            delay_ms,
        } => {
            json!({"type":"provider_retry","attempt":attempt,"max_retries":max_retries,"delay_ms":delay_ms})
        }
        AgentEvent::ToolOutputProgress {
            occurrence,
            child,
            preview,
        } => match preview.child() {
            Some(run) => json!({
                "type": "child_run_progress",
                "occurrence": occurrence,
                "child": child,
                "provisional": run,
            }),
            None => json!({
                "type": "tool_output_progress",
                "occurrence": occurrence,
                "stdout": String::from_utf8_lossy(preview.bytes(ion_core::OutputStream::Stdout)),
                "stderr": String::from_utf8_lossy(preview.bytes(ion_core::OutputStream::Stderr)),
            }),
        },
        AgentEvent::ToolStarted {
            call_id,
            name,
            arguments,
            activity,
        } => {
            json!({"type":"tool_started","call_id":call_id,"name":name,"arguments":arguments,"activity":activity})
        }
        AgentEvent::ToolFinished {
            call_id,
            name,
            activity,
            outcome,
        } => {
            let evidence = outcome.evidence();
            let output = evidence.output;
            json!({"type":"tool_finished","call_id":call_id,"name":name,"activity":activity,"state":evidence.state,"output":output.value,"artifacts":output.artifacts,"image_mime_types":output.images.iter().map(|image| image.mime_type().as_str()).collect::<Vec<_>>(),"is_error":output.is_error,"model_projection":evidence.projection})
        }
        AgentEvent::ChildToolAdmitted {
            parent_call_id,
            intent,
        } => json!({"type":"child_tool_admitted","parent_call_id":parent_call_id,"intent":intent}),
        AgentEvent::ChildToolStarted { parent, child } => {
            json!({"type":"child_tool_started","parent":parent,"child":child})
        }
        AgentEvent::ChildToolFinished {
            parent,
            child,
            outcome,
        } => {
            let evidence = outcome.evidence();
            let output = evidence.output;
            json!({"type":"child_tool_finished","parent":parent,"child":child,"state":evidence.state,"output":output.value,"artifacts":output.artifacts,"is_error":output.is_error,"image_mime_types":output.images.iter().map(|image| image.mime_type().as_str()).collect::<Vec<_>>()})
        }
        AgentEvent::InterruptedCalls(count) => {
            json!({"type":"interrupted_calls","count":count})
        }
        AgentEvent::ContextCompactionRetry {
            through_entry,
            next_through_entry,
        } => {
            json!({"type":"context_compaction_retry","through_entry":through_entry,"next_through_entry":next_through_entry})
        }
        AgentEvent::ContextCompacted { through_entry } => {
            json!({"type":"context_compacted","through_entry":through_entry})
        }
        AgentEvent::ContextCompactionSkipped { reason } => {
            json!({"type":"context_compaction_skipped","reason":reason})
        }
        AgentEvent::ProviderReplayRebased => json!({"type":"provider_replay_rebased"}),
        AgentEvent::ProviderReplayNotice {
            action,
            reason,
            count,
        } => json!({"type":"provider_replay_notice","action":action,"reason":reason,"count":count}),
        AgentEvent::ResponseRestarted => json!({"type":"response_restarted"}),
        AgentEvent::ToolCatalogWarning(message) => {
            json!({"type":"tool_catalog_warning","message":message})
        }
        AgentEvent::Final(text) => json!({"type":"final","text":text}),
    }
}

/// Build a human diagnostic without performing I/O inside the effect callback.
/// The headless owner handles a failed write by stopping admission and waiting.
pub(super) fn diagnostic(event: &AgentEvent) -> Option<String> {
    let text = match event {
        AgentEvent::ProviderRetry {
            attempt,
            max_retries,
            delay_ms,
        } => format!("[provider retry {attempt}/{max_retries} in {delay_ms}ms]"),
        AgentEvent::ToolStarted { name, .. } => format!("[tool: {name}]"),
        AgentEvent::ToolFinished { name, outcome, .. } => {
            let evidence = outcome.evidence();
            let label = match evidence.state {
                ion_core::ToolEffectState::Observed => "tool",
                ion_core::ToolEffectState::NotDispatched => "tool skipped",
                ion_core::ToolEffectState::Unknown => "tool effect unknown",
            };
            let mut text = output_diagnostic(&format!("{label}: {name}"), &evidence.output);
            if let Some(notice) = evidence
                .projection
                .as_ref()
                .and_then(ion_core::ToolResultProjection::notice)
            {
                text.push_str(&format!("\n[tool: {name}] {}", notice.message()));
            }
            text
        }
        AgentEvent::ChildToolAdmitted { intent, .. } => {
            format!("[child tool: {}]", intent.call.name)
        }
        AgentEvent::ChildToolFinished { outcome, .. } => {
            output_diagnostic("child result", &outcome.evidence().output)
        }
        AgentEvent::CompletionCommitted {
            notices, new_turn, ..
        } => format!(
            "[{}managed-work readiness: {} report(s) ready; not acknowledged]",
            if *new_turn { "automated Turn · " } else { "" },
            notices.len()
        ),
        AgentEvent::TurnResumed { point } => format!(
            "[continued interrupted Turn {} at checkpoint {}]",
            point.turn, point.checkpoint
        ),
        AgentEvent::InterruptedCalls(count) => {
            format!("[recovered {count} incomplete tool call(s); effects unknown]")
        }
        AgentEvent::ContextCompactionRetry {
            next_through_entry, ..
        } => format!("[summary request too large; retrying through entry {next_through_entry}]"),
        AgentEvent::ContextCompacted { through_entry } => {
            format!("[context summarized through entry {through_entry}]")
        }
        AgentEvent::ContextCompactionSkipped { reason } => {
            format!("[Auto-compaction skipped: {reason}; existing context retained]")
        }
        AgentEvent::ProviderReplayRebased => "[provider reasoning context reset]".into(),
        AgentEvent::ProviderReplayNotice {
            action,
            reason,
            count,
        } => format!("[provider reasoning {action}: {count} block(s), {reason}]"),
        AgentEvent::ResponseRestarted => "[incomplete response discarded; retrying]".into(),
        AgentEvent::ToolCatalogWarning(message) => format!("[tool catalog: {message}]"),
        AgentEvent::TurnAccepted { .. }
        | AgentEvent::TurnEnded { .. }
        | AgentEvent::ModelOutputObserved
        | AgentEvent::TextDelta { .. }
        | AgentEvent::ThinkingDelta { .. }
        | AgentEvent::ToolOutputProgress { .. }
        | AgentEvent::AssistantCommitted { .. }
        | AgentEvent::SteeringCommitted { .. }
        | AgentEvent::ChildToolStarted { .. }
        | AgentEvent::Final(_) => return None,
    };
    Some(
        text.chars()
            .map(|ch| {
                if ch == '\n' || ch == '\t' || !ch.is_control() {
                    ch
                } else {
                    '�'
                }
            })
            .collect(),
    )
}

fn output_diagnostic(label: &str, output: &ion_core::ToolOutput) -> String {
    const PREVIEW_BYTES: usize = 1024;
    let value = output.value.to_string();
    let end = value.floor_char_boundary(PREVIEW_BYTES.min(value.len()));
    let mut text = format!("[{label}] {}", &value[..end]);
    if end < value.len() {
        text.push_str("… [result preview truncated; see ion --session <id> inspect]");
    }
    for metadata in crate::tool_output::artifact_metadata(&output.artifacts) {
        text.push('\n');
        text.push_str(&metadata);
    }
    for image in &output.images {
        text.push_str(&format!(
            "\n[{label} image: {}]",
            image.mime_type().as_str()
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_output_bounds_large_results_without_changing_machine_events() {
        let output = ion_core::ToolOutput {
            value: json!({"exit_code": 1, "stderr": format!("OPENING_ERROR {}END", "é".repeat(4096))}),
            artifacts: vec![crate::tool_output::tests::artifact("stderr", true)],
            images: Vec::new(),
            is_error: true,
        };
        let event = AgentEvent::ToolFinished {
            call_id: "exec".into(),
            name: "exec".into(),
            activity: ion_core::ToolActivity::external("exec"),
            outcome: ion_core::ToolOutcome::Observed {
                output: output.clone(),
                projection: ion_core::ToolResultProjection::Observed,
            },
        };
        let human = diagnostic(&event).unwrap();
        assert!(human.len() < 1300);
        assert!(human.contains("OPENING_ERROR"));
        assert!(human.contains("result preview truncated"));
        assert!(!human.contains("END"));
        let machine = event_record(&event);
        assert_eq!(machine["output"], output.value);
        assert_eq!(machine["artifacts"], json!(output.artifacts));
    }

    #[test]
    fn output_events_retain_typed_artifacts_without_echoing_image_data() {
        let image = ion_ai::normalize_rgba(1, 1, vec![20, 40, 60, 255])
            .unwrap()
            .content;
        let output = ion_core::ToolOutput {
            value: json!({"raw_result_artifact": 0, "result": "raw observation"}),
            images: vec![image],
            artifacts: vec![crate::tool_output::tests::artifact(
                "raw_reply\u{1b}",
                false,
            )],
            is_error: false,
        };
        for event in [
            AgentEvent::ToolFinished {
                call_id: "capture".into(),
                name: "capture".into(),
                activity: ion_core::ToolActivity::external("capture"),
                outcome: ion_core::ToolOutcome::Observed {
                    output: output.clone(),
                    projection: ion_core::ToolResultProjection::ImagesUnsupported,
                },
            },
            AgentEvent::ChildToolFinished {
                parent: ion_core::ToolOccurrence {
                    assistant_entry: 1,
                    ordinal: 0,
                },
                child: 0,
                outcome: ion_core::ChildOutcome::Observed {
                    output: output.clone(),
                },
            },
        ] {
            let record = event_record(&event);
            assert_eq!(record["state"], "observed");
            match &event {
                AgentEvent::ToolFinished { .. } => {
                    assert_eq!(record["model_projection"], "images_unsupported");
                }
                _ => assert!(!record.as_object().unwrap().contains_key("model_projection")),
            }
            assert_eq!(record["output"], output.value);
            assert_eq!(
                record["artifacts"],
                serde_json::to_value(&output.artifacts).unwrap()
            );
            assert_eq!(record["image_mime_types"], json!(["image/png"]));
            assert!(!record.to_string().contains(output.images[0].data()));
            let diagnostic = diagnostic(&event).unwrap();
            assert!(
                diagnostic.contains("Session artifact 0 · raw_reply� · 1234 bytes · incomplete")
            );
            assert!(!diagnostic.contains('\u{1b}'));
        }
    }

    #[test]
    fn acceptance_receipt_does_not_disclose_normalized_input() {
        let event = AgentEvent::TurnAccepted {
            entry: 11,
            turn: 7,
            input: ion_ai::Message::user_input("PRIVATE_NORMALIZED_FILE_CONTENT".into(), []),
        };
        assert_eq!(
            event_record(&event),
            json!({"type":"turn_accepted","turn":7})
        );
    }
}
