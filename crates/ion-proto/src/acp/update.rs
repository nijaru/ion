use super::output::Sender;
use ion_ai::ContentPart;
use ion_session::{AgentUpdate, Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

use super::wire::send;
use crate::{
    ProtoError,
    framing::{MAX_LINE_BYTES, encode},
};

#[derive(Default)]
pub(super) struct Updates {
    pub seq: Seq,
    preview: Arc<LiveTail>,
    tools: BTreeMap<String, OccurrenceId>,
}

impl Updates {
    pub fn after(seq: Seq) -> Self {
        Self {
            seq,
            ..Self::default()
        }
    }

    pub async fn record(
        &mut self,
        tx: &Sender,
        id: &str,
        rec: &Record,
        replay: bool,
    ) -> Result<(), ProtoError> {
        if rec.seq <= self.seq {
            return Ok(());
        }
        match &rec.entry {
            Entry::TurnStarted {
                input,
                origin: ion_session::PromptOrigin::User | ion_session::PromptOrigin::UserImage,
                ..
            }
            | Entry::SteerAdmitted { input, .. }
                if replay =>
            {
                for part in &input.parts {
                    let content = match part {
                        ContentPart::Text(s) => {
                            text(tx, id, "user_message_chunk", s).await?;
                            continue;
                        }
                        ContentPart::Image(img) => image(img),
                        _ => continue,
                    };
                    let body = json!({
                        "sessionUpdate": "user_message_chunk", "content": content
                    });
                    if fits(id, &body) {
                        update(tx, id, body).await?;
                    } else {
                        text(
                            tx,
                            id,
                            "user_message_chunk",
                            "[Image omitted: exceeds ACP frame limit]",
                        )
                        .await?;
                    }
                }
            }
            Entry::AgentMessage { input, .. } | Entry::AgentReport { input, .. } => {
                text(tx, id, "agent_message_chunk", &input.text()).await?;
            }
            Entry::OperatorStarted { call, .. } => {
                let occ = OccurrenceId {
                    seq: rec.seq,
                    idx: 0,
                };
                pending(tx, id, occ, &format!("Operator: {}", call.tool), &call.args).await?;
            }
            Entry::AgentProgress {
                update: progress, ..
            } => {
                // Text chunks are append-only in ACP. Defer the bounded preview
                // until interruption; a committed answer supplies its own text.
                if let AgentUpdate::Tool {
                    occ,
                    id: peer_id,
                    tool,
                    facts,
                    status,
                    output,
                    execution,
                } = progress
                {
                    let prior = self.tools.remove(peer_id);
                    let occ = occ.or(prior).unwrap_or(OccurrenceId {
                        seq: rec.seq,
                        idx: 0,
                    });
                    if prior != Some(occ) {
                        pending(tx, id, occ, tool, &json!(facts)).await?;
                    }
                    if status.is_none() {
                        self.tools.insert(peer_id.clone(), occ);
                    }
                    let empty = ion_session::AgentExecution::default();
                    let result = execution.as_deref().unwrap_or(&empty);
                    let body = bounded_tool_result(
                        id,
                        occ,
                        *status,
                        output,
                        &result.evidence,
                        &result.images,
                    );
                    update(tx, id, body).await?;
                } else {
                    LiveTail::agent_update(&mut self.preview, progress);
                }
            }
            Entry::AgentInterrupted { .. } => {
                let preview = std::mem::take(&mut self.preview);
                text(tx, id, "agent_thought_chunk", &preview.reasoning).await?;
                text(tx, id, "agent_message_chunk", &preview.text).await?;
                for occ in std::mem::take(&mut self.tools).into_values() {
                    let body = bounded_tool_result(
                        id,
                        occ,
                        Some(ToolStatus::Unknown),
                        "",
                        &Default::default(),
                        &[],
                    );
                    update(tx, id, body).await?;
                }
            }
            Entry::AssistantCommitted { msg, .. } => {
                self.preview = Arc::default();
                self.tools.clear();
                let mut n = 0u16;
                for part in &msg.parts {
                    match part {
                        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => {
                            text(tx, id, "agent_message_chunk", s).await?;
                        }
                        ContentPart::Reasoning { text: s, .. } => {
                            text(tx, id, "agent_thought_chunk", s).await?;
                        }
                        ContentPart::ToolCall { name, args, .. } => {
                            let occ = OccurrenceId {
                                seq: rec.seq,
                                idx: n,
                            };
                            pending(tx, id, occ, name, args).await?;
                            n = n.saturating_add(1);
                        }
                        ContentPart::Image(img) => {
                            let body = json!({
                                "sessionUpdate": "agent_message_chunk", "content": image(img)
                            });
                            if fits(id, &body) {
                                update(tx, id, body).await?;
                            } else {
                                text(
                                    tx,
                                    id,
                                    "agent_message_chunk",
                                    "[Image omitted: exceeds ACP frame limit]",
                                )
                                .await?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Entry::ToolIntent { occ, .. } => {
                update(
                    tx,
                    id,
                    json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": call_id(*occ),
                        "status": "in_progress"
                    }),
                )
                .await?
            }
            Entry::ToolResult {
                occ,
                status,
                model_view,
                evidence,
                images,
                ..
            } => {
                let body =
                    bounded_tool_result(id, *occ, Some(*status), model_view, evidence, images);
                update(tx, id, body).await?;
            }
            _ => {}
        }
        self.seq = rec.seq;
        Ok(())
    }
}

async fn pending(
    tx: &Sender,
    id: &str,
    occ: OccurrenceId,
    name: &str,
    args: &Value,
) -> Result<(), ProtoError> {
    let mut body = json!({
        "sessionUpdate": "tool_call", "toolCallId": call_id(occ),
        "title": name, "status": "pending", "rawInput": args
    });
    if !fits(id, &body) {
        body["rawInput"] = json!({"_omitted": "exceeds ACP frame limit"});
    }
    update(tx, id, body).await
}

fn bounded_tool_result(
    id: &str,
    occ: OccurrenceId,
    status: Option<ToolStatus>,
    model_view: &str,
    evidence: &ion_session::ToolEvidence,
    images: &[ion_ai::ImageData],
) -> Value {
    let mut text = status.map_or_else(|| model_view.into(), |s| s.result_text(model_view.into()));
    let status = match status {
        None => "in_progress",
        Some(s) if s.is_error() => "failed",
        Some(_) => "completed",
    };
    let tool_id = call_id(occ);
    let make = |text: &str, imgs: &[ion_ai::ImageData]| {
        let mut content = vec![json!({
            "type": "content", "content": {"type": "text", "text": text}
        })];
        content.extend(
            imgs.iter()
                .map(|img| json!({"type": "content", "content": image(img)})),
        );
        let mut body = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_id,
            "status": status,
            "content": content
        });
        if !evidence.is_empty() {
            body["rawOutput"] = json!({"evidence": evidence});
        }
        body
    };
    let full = make(&text, images);
    if fits(id, &full) {
        return full;
    }
    if !images.is_empty() {
        if !text.is_empty() {
            text.to_mut().push('\n');
        }
        text.to_mut()
            .push_str("[Image omitted: exceeds ACP frame limit]");
        let without_images = make(&text, &[]);
        if fits(id, &without_images) {
            return without_images;
        }
    }
    let candidate = text.as_ref();
    const SUFFIX: &str = "\n[Tool output truncated: exceeds ACP frame limit]";
    let mut lo = 0;
    let mut hi = candidate.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let end = candidate.floor_char_boundary(mid);
        let text = format!("{}{SUFFIX}", &candidate[..end]);
        if fits(id, &make(&text, &[])) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let end = candidate.floor_char_boundary(lo);
    let text = if end == 0 {
        SUFFIX.trim_start().to_owned()
    } else {
        format!("{}{SUFFIX}", &candidate[..end])
    };
    make(&text, &[])
}

fn envelope(id: &str, body: &Value) -> Value {
    json!({
        "jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": id, "update": body}
    })
}

fn fits(id: &str, body: &Value) -> bool {
    encode(&envelope(id, body), MAX_LINE_BYTES).is_ok()
}

fn call_id(occ: OccurrenceId) -> String {
    format!("{}:{}", occ.seq.0, occ.idx)
}

pub(super) fn image(img: &ion_ai::ImageData) -> Value {
    json!({"type": "image", "mimeType": img.media_type, "data": img.data_b64})
}

async fn text(tx: &Sender, id: &str, kind: &str, mut s: &str) -> Result<(), ProtoError> {
    while !s.is_empty() {
        // A JSON control character can take six bytes after escaping.
        let mut bytes = 0;
        let chunk = &s[..s.floor_char_boundary(s.len().min(1024 * 1024))];
        let end = chunk
            .char_indices()
            .find_map(|(i, ch)| {
                bytes += if ch <= '\u{1f}' {
                    6
                } else if matches!(ch, '"' | '\\') {
                    2
                } else {
                    ch.len_utf8()
                };
                (bytes > crate::framing::MAX_LINE_BYTES - 1024).then_some(i)
            })
            .unwrap_or(chunk.len());
        let (chunk, rest) = s.split_at(end);
        update(
            tx,
            id,
            json!({
                "sessionUpdate": kind, "content": {"type": "text", "text": chunk}
            }),
        )
        .await?;
        s = rest;
    }
    Ok(())
}

async fn update(tx: &Sender, id: &str, body: Value) -> Result<(), ProtoError> {
    send(tx, &envelope(id, &body)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_ai::{ImageData, Message, Role, StopReason};
    use ion_session::{AttemptId, TurnId};

    #[tokio::test]
    async fn oversized_tool_image_is_projected_within_the_frame_limit() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut updates = Updates::default();
        updates
            .record(
                &tx,
                "s",
                &Record {
                    seq: Seq(1),
                    entry: Entry::ToolResult {
                        evidence: Default::default(),
                        turn: TurnId(1),
                        occ: OccurrenceId {
                            seq: Seq(1),
                            idx: 0,
                        },
                        call_id: "c1".into(),
                        tool: "read".into(),
                        status: ToolStatus::Ok,
                        model_view: "Read image file".into(),
                        compact: None,
                        scratch: None,
                        images: vec![ImageData {
                            media_type: "image/png".into(),
                            data_b64: "A".repeat(MAX_LINE_BYTES + 1024),
                        }],
                        artifact: None,
                    },
                },
                false,
            )
            .await
            .unwrap();
        drop(tx);
        let buf = rx.recv().await.unwrap();
        assert!(buf.bytes.len() <= MAX_LINE_BYTES);
        let msg: Value = serde_json::from_slice(&buf.bytes).unwrap();
        assert_eq!(msg["params"]["update"]["status"], "completed");
        let text = msg["params"]["update"]["content"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("Read image file"));
        assert!(text.contains("Image omitted: exceeds ACP frame limit"));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn peer_tools_keep_occurrences_and_only_interruption_flushes_the_preview() {
        for interrupted in [false, true] {
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let mut updates = Updates::default();
            let turn = TurnId(1);
            let attempt = AttemptId(1);
            let tool = |status| AgentUpdate::Tool {
                occ: Some(OccurrenceId {
                    seq: Seq(2),
                    idx: 1,
                }),
                id: "peer-id".into(),
                tool: "test".into(),
                facts: None,
                output: "evidence".into(),
                execution: None,
                status,
            };
            for (n, update) in [
                AgentUpdate::Reasoning("thought".into()),
                AgentUpdate::Text("partial".into()),
                tool(None),
                tool(Some(ToolStatus::Ok)),
            ]
            .into_iter()
            .enumerate()
            {
                let rec = Record {
                    seq: Seq(n as u64 + 3),
                    entry: Entry::AgentProgress {
                        turn,
                        attempt,
                        update,
                    },
                };
                updates.record(&tx, "s", &rec, false).await.unwrap();
                updates.record(&tx, "s", &rec, true).await.unwrap();
            }
            let entry = if interrupted {
                Entry::AgentInterrupted { turn, attempt }
            } else {
                Entry::AssistantCommitted {
                    turn,
                    attempt,
                    input_rev: Seq(1),
                    facts: vec![],
                    usage: None,
                    response_id: None,
                    stop: StopReason::EndTurn,
                    msg: Message {
                        role: Role::Assistant,
                        parts: vec![ContentPart::Text("partial answer".into())],
                    },
                }
            };
            updates
                .record(&tx, "s", &Record { seq: Seq(7), entry }, true)
                .await
                .unwrap();
            drop(tx);
            let mut chunks = vec![];
            let mut statuses = vec![];
            while let Some(frame) = rx.recv().await {
                let msg: Value = serde_json::from_slice(&frame.bytes).unwrap();
                let update = &msg["params"]["update"];
                if let Some(status) = update["status"].as_str() {
                    assert_eq!(update["toolCallId"], "2:1");
                    statuses.push(status.to_owned());
                    if status == "completed" {
                        assert_eq!(update["content"][0]["content"]["text"], "evidence");
                    }
                } else {
                    chunks.push(update["content"]["text"].as_str().unwrap().to_owned());
                }
            }
            assert_eq!(statuses, ["pending", "in_progress", "completed"]);
            assert_eq!(
                chunks,
                if interrupted {
                    vec!["thought", "partial"]
                } else {
                    vec!["partial answer"]
                }
            );
        }
    }

    #[tokio::test]
    async fn committed_assistant_text_emits_once() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut updates = Updates::default();
        updates
            .record(
                &tx,
                "s",
                &Record {
                    seq: Seq(1),
                    entry: Entry::AssistantCommitted {
                        facts: vec![],
                        turn: TurnId(1),
                        attempt: AttemptId(1),
                        input_rev: Seq(0),
                        msg: Message {
                            role: Role::Assistant,
                            parts: vec![ContentPart::Text("αβγ".into())],
                        },
                        stop: StopReason::EndTurn,
                        usage: None,
                        response_id: None,
                    },
                },
                false,
            )
            .await
            .unwrap();
        drop(tx);
        let buf = rx.recv().await.unwrap();
        let msg: Value = serde_json::from_slice(&buf.bytes).unwrap();
        assert_eq!(msg["params"]["update"]["content"]["text"], "αβγ");
        assert!(rx.recv().await.is_none());
    }
}
