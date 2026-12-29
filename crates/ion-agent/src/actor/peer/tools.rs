//! Peer proposals run in the prompt worker, never in a transport task. Losing
//! the HTTP connection cannot abandon an effect or its publication evidence.
use super::{Port, record};
use crate::{
    AgentToolResult, CancellationToken, PreToolCall, RuntimeError, RuntimeProfile, ToolContext,
    ToolError, ToolOrigin,
    actor::execution::{self, Admission, CallInfo},
    turn::{Room, VIEW_LIMIT},
};
use ion_session::{AgentUpdate, AttemptId, OccurrenceId, SessionId, ToolFacts, TurnId};
use std::sync::Arc;

type Context =
    dyn Fn(OccurrenceId, Option<&ToolFacts>, CancellationToken) -> ToolContext + Send + Sync;

pub(super) struct Workspace {
    pub context: Box<Context>,
    pub profile: Arc<RuntimeProfile>,
    pub session: SessionId,
    pub generation: u64,
    pub cancel: CancellationToken,
    pub remaining: usize,
}

impl Workspace {
    pub async fn invoke(
        &mut self,
        port: &Port,
        (turn, attempt): (TurnId, AttemptId),
        occ: OccurrenceId,
        tool: String,
        args: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<Result<AgentToolResult, String>, RuntimeError> {
        let id = format!("ion:{}:{}", occ.seq.0, occ.idx);
        let proposal = PreToolCall {
            origin: ToolOrigin::Proposed,
            turn,
            idx: occ.idx,
            call_id: id.clone(),
            parent: None,
            tool: tool.clone(),
            args,
        };
        let token = self.cancel.child_token();
        let work = async {
            let args =
                match execution::authorize(&self.profile, &self.session, proposal, &token).await {
                    Ok(args) => args,
                    Err(err) => {
                        let mut msg = err.to_string();
                        if msg.len() > VIEW_LIMIT {
                            msg.truncate(msg.floor_char_boundary(VIEW_LIMIT));
                        }
                        return Ok(Err(msg));
                    }
                };
            let facts = self.profile.tools.facts(&tool, &args);
            let update = |status, output, execution| AgentUpdate::Tool {
                occ: Some(occ),
                id: id.clone(),
                tool: tool.clone(),
                facts: Some(Box::new(facts.clone())),
                status,
                output,
                execution: Some(Box::new(execution)),
            };
            let intent = update(None, String::new(), Default::default());
            let cost = ion_ai::json_len(&intent).unwrap_or(usize::MAX);
            // Reserve both descriptions before dispatch. Once an effect has
            // started, never discard evidence to satisfy the observation cap.
            let Some(room) = self.remaining.checked_sub(cost.saturating_mul(2)) else {
                return Ok(Err("Tool observation limit reached".into()));
            };
            if room < VIEW_LIMIT {
                return Ok(Err("Tool observation limit reached".into()));
            }
            record(port, turn, attempt, intent).await?;
            let call = CallInfo {
                generation: self.generation,
                occ,
                tool: tool.clone(),
                call_id: id.clone(),
                admission: Admission::Approved,
            };
            let ctx = (self.context)(occ, Some(&facts), token.child_token());
            let mut done =
                execution::run_scoped(self.profile.clone(), &call, args, turn, ctx).await;
            let out = &mut done.out;
            // The text cap is independent of the encoded attachment budget.
            Room::new(room).admit(
                &mut done.status,
                &mut out.model_view,
                &mut out.truncated,
                &mut out.images,
            );
            let text = std::mem::take(&mut out.model_view);
            let observed = update(
                Some(done.status),
                text.clone(),
                ion_session::AgentExecution {
                    evidence: std::mem::take(&mut out.evidence),
                    images: out.images.clone(),
                },
            );
            self.remaining = self
                .remaining
                .saturating_sub(cost)
                .saturating_sub(ion_ai::json_len(&observed).unwrap_or(usize::MAX));
            record(port, turn, attempt, observed).await?;
            if !done.cleanup.is_empty() {
                return Err(ToolError::Cleanup(done.cleanup.join("; ")).into());
            }
            Ok(Ok(AgentToolResult {
                facts,
                text: done.status.result_text(text.into()).into_owned(),
                images: std::mem::take(&mut out.images),
                success: !done.status.is_error(),
            }))
        };
        tokio::pin!(work);
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                token.cancel();
                work.await
            }
            result = &mut work => result,
        }
    }
}
