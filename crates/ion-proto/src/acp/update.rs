use super::output::Sender;
use ion_core::{Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus};
use ion_wire::ContentPart;
use serde_json::{Value, json};

use super::wire::send;
use crate::ProtoError;

#[derive(Default)]
pub(super) struct Updates {
    pub seq: Seq,
    text: String,
    reasoning: String,
}

impl Updates {
    pub async fn live(&mut self, tx: &Sender, id: &str, live: LiveTail) -> Result<(), ProtoError> {
        for (prev, next, kind) in [
            (&mut self.text, live.text, "agent_message_chunk"),
            (&mut self.reasoning, live.reasoning, "agent_thought_chunk"),
        ] {
            if let Some(delta) = next.get(prev.len()..).filter(|s| !s.is_empty()) {
                text(tx, id, kind, delta).await?;
                *prev = next;
            }
        }
        Ok(())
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
            Entry::TurnStarted { input, .. } | Entry::SteerAdmitted { input, .. } if replay => {
                for part in &input.parts {
                    let content = match part {
                        ContentPart::Text(s) => {
                            text(tx, id, "user_message_chunk", s).await?;
                            continue;
                        }
                        ContentPart::Image(img) => image(img),
                        _ => continue,
                    };
                    update(
                        tx,
                        id,
                        json!({
                            "sessionUpdate": "user_message_chunk", "content": content
                        }),
                    )
                    .await?;
                }
            }
            Entry::AssistantCommitted { msg, .. } => {
                let mut n = 0u16;
                let mut text = self.text.as_str();
                let mut reasoning = self.reasoning.as_str();
                for part in &msg.parts {
                    match part {
                        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => {
                            committed(tx, id, "agent_message_chunk", &mut text, s).await?;
                        }
                        ContentPart::Reasoning { text, .. } => {
                            committed(tx, id, "agent_thought_chunk", &mut reasoning, text).await?;
                        }
                        ContentPart::ToolCall { name, args, .. } => {
                            let occ = OccurrenceId {
                                seq: rec.seq,
                                idx: n,
                            };
                            update(
                                tx,
                                id,
                                json!({
                                    "sessionUpdate": "tool_call", "toolCallId": call_id(occ),
                                    "title": name, "status": "pending", "rawInput": args
                                }),
                            )
                            .await?;
                            n = n.saturating_add(1);
                        }
                        ContentPart::Image(img) => {
                            update(
                                tx,
                                id,
                                json!({
                                    "sessionUpdate": "agent_message_chunk", "content": image(img)
                                }),
                            )
                            .await?;
                        }
                        _ => {}
                    }
                }
                self.text.clear();
                self.reasoning.clear();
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
                images,
                ..
            } => {
                let status = if *status == ToolStatus::Ok {
                    "completed"
                } else {
                    "failed"
                };
                let mut content = vec![json!({
                    "type": "content", "content": {"type": "text", "text": model_view}
                })];
                content.extend(
                    images
                        .iter()
                        .map(|img| json!({"type": "content", "content": image(img)})),
                );
                update(
                    tx,
                    id,
                    json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": call_id(*occ),
                        "status": status, "content": content
                    }),
                )
                .await?;
            }
            Entry::ModelAborted { .. } | Entry::TurnEnded { .. } => {
                self.text.clear();
                self.reasoning.clear();
            }
            _ => {}
        }
        self.seq = rec.seq;
        Ok(())
    }
}

async fn committed(
    tx: &Sender,
    id: &str,
    kind: &str,
    prev: &mut &str,
    next: &str,
) -> Result<(), ProtoError> {
    if let Some(rest) = prev.strip_prefix(next) {
        *prev = rest;
    } else {
        let delta = next.strip_prefix(*prev).map_or(next, |s| s);
        text(tx, id, kind, delta).await?;
        *prev = "";
    }
    Ok(())
}

fn call_id(occ: OccurrenceId) -> String {
    format!("{}:{}", occ.seq.0, occ.idx)
}

fn image(img: &ion_wire::ImageData) -> Value {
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
    send(
        tx,
        &json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": id, "update": body}
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_core::{AttemptId, TurnId};
    use ion_wire::{Message, Role, StopReason};

    #[tokio::test]
    async fn live_snapshots_emit_only_new_text() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut updates = Updates::default();
        for text in ["α", "αβ", ""] {
            updates
                .live(
                    &tx,
                    "s",
                    LiveTail {
                        text: text.into(),
                        ..LiveTail::default()
                    },
                )
                .await
                .unwrap();
        }
        updates
            .record(
                &tx,
                "s",
                &Record {
                    seq: Seq(1),
                    entry: Entry::AssistantCommitted {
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
        for part in ["α", "β", "γ"] {
            let buf = rx.recv().await.unwrap();
            let msg: Value = serde_json::from_slice(&buf.bytes).unwrap();
            assert_eq!(msg["params"]["update"]["content"]["text"], part);
        }
        assert!(rx.recv().await.is_none());
    }
}
