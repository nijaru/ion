use std::sync::{Arc, Mutex};

use ion_ai::{ContentPart, Message, Role};
use ion_session::ProjectedContext;

use super::ContextPolicy;

#[derive(Clone, Default)]
pub struct Hint {
    pub(crate) reminder: Option<[String; 2]>,
    last: Arc<Mutex<Option<(u64, u64)>>>,
}

pub struct Receipt {
    hint: Hint,
    usage: (u64, u64),
}

impl Receipt {
    pub fn sent(self) {
        *self.hint.last.lock().unwrap_or_else(|err| err.into_inner()) = Some(self.usage);
    }
}

impl Hint {
    pub fn inject(
        &self,
        cfg: &ContextPolicy<'_>,
        out: &mut ProjectedContext,
        tokens: &mut Option<u64>,
    ) -> Option<Receipt> {
        // Prefer labeled commands, but keep the IDs if only those fit.
        if let Some(variants) = &self.reminder {
            for text in variants {
                let msg = Message {
                    role: Role::User,
                    parts: vec![ContentPart::Text(text.clone())],
                };
                if Self::append(cfg, out, tokens, msg).is_some() {
                    break;
                }
            }
        }
        let n = (*tokens).filter(|_| cfg.hints)?;
        let window = cfg
            .context_window
            .unwrap_or((cfg.context.max_input_bytes / 4) as u64);
        let (msg, sent) = self.note(n, window)?;
        Self::append(cfg, out, tokens, msg)?;
        Some(sent)
    }

    fn append(
        cfg: &ContextPolicy<'_>,
        out: &mut ProjectedContext,
        tokens: &mut Option<u64>,
        msg: Message,
    ) -> Option<()> {
        let bytes = ion_ai::json_len(&msg).ok()? + usize::from(!out.messages.is_empty());
        let total = out.estimated_bytes.checked_add(bytes)?;
        let count = tokens.map(|n| n.saturating_add((bytes as u64 * 2).div_ceil(7)));
        // An optional reminder must never force a cut or crowd out the reply.
        if total
            > cfg
                .context
                .max_input_bytes
                .saturating_sub(cfg.context.reply_reserve_bytes)
            || cfg
                .input_tokens
                .zip(count)
                .is_some_and(|(limit, n)| n > limit)
        {
            return None;
        }
        out.messages.push(msg);
        out.estimated_bytes = total;
        *tokens = count;
        Some(())
    }

    fn note(&self, tokens: u64, window: u64) -> Option<(Message, Receipt)> {
        if window == 0 || tokens < window.div_ceil(2).min(128_000) {
            return None;
        }
        if let Some((last, old_window)) = *self.last.lock().unwrap_or_else(|err| err.into_inner())
            && window == old_window
            && tokens >= last
        {
            let delta = tokens - last;
            let token_threshold = (window / 40 + u64::from(window % 40 >= 20)).max(10_000);
            if u128::from(delta) * 20 < u128::from(window) && delta < token_threshold {
                return None;
            }
        }
        let receipt = Receipt {
            hint: self.clone(),
            usage: (tokens, window),
        };
        Some((
            Message {
                role: Role::User,
                parts: vec![ContentPart::Text(format!(
                    "[ctx {}/{}]",
                    format_tokens(tokens),
                    format_tokens(window),
                ))],
            },
            receipt,
        ))
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{}k", n / 1000 + u64::from(n % 1000 >= 500))
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_previews_yield_to_ids_and_then_to_the_reply_reserve() {
        let hint = Hint {
            reminder: Some(["preview".repeat(100), "ids".into()]),
            ..Hint::default()
        };
        for (room, expected) in [(256, Some("ids")), (1, None)] {
            let cfg = ContextPolicy {
                context: &ion_session::ContextConfig {
                    max_input_bytes: 1024,
                    reply_reserve_bytes: 1024 - room,
                    keep_recent_turns: 0,
                },
                enabled: true,
                hints: false,
                context_window: None,
                input_tokens: None,
            };
            let mut out = ProjectedContext::default();
            let mut tokens = None;
            hint.inject(&cfg, &mut out, &mut tokens);
            assert_eq!(out.messages.first().map(Message::text).as_deref(), expected);
            assert!(out.estimated_bytes <= room);
        }
    }

    #[test]
    fn abandoned_hint_does_not_throttle_the_next_attempt() {
        let hint = Hint::default();
        drop(hint.note(600, 1000).unwrap());
        hint.note(600, 1000).unwrap().1.sent();
        assert!(hint.note(601, 1000).is_none());
    }
}
