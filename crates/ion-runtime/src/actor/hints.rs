use ion_wire::{ContentPart, Message, Role};

#[derive(Default)]
pub(super) struct Hint {
    last: Option<(u64, u64)>,
}

impl Hint {
    pub fn note(&mut self, tokens: u64, window: u64) -> Option<Message> {
        if window == 0 || tokens < window.div_ceil(2).min(128_000) {
            return None;
        }
        if let Some((last, old_window)) = self.last
            && window == old_window
            && tokens >= last
        {
            let delta = tokens - last;
            let token_threshold = (window / 40 + u64::from(window % 40 >= 20)).max(10_000);
            if u128::from(delta) * 20 < u128::from(window) && delta < token_threshold {
                return None;
            }
        }
        self.last = Some((tokens, window));
        Some(Message {
            role: Role::User,
            parts: vec![ContentPart::Text(format!(
                "[ctx {}/{}]",
                format_tokens(tokens),
                format_tokens(window),
            ))],
        })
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
