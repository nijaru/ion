use std::{collections::HashMap, time::Duration};

use ion_ai::{ModelRef, Usage};
use ion_session::Entry;

use super::{ModelPricing, TuiHost};

#[derive(Default)]
pub(super) struct SessionUsage {
    pub totals: Usage,
    pub last: Option<Usage>,
    pub cost_usd: f64,
    pub compacted: bool,
    pub pending_timing: Option<(Duration, Duration)>,
    pub ttft: Option<Duration>,
    pub tps: Option<f64>,
    unpriced: bool,
    model: Option<ModelRef>,
    prices: HashMap<ModelRef, Option<ModelPricing>>,
}

impl SessionUsage {
    pub fn reset_request(&mut self) {
        self.last = None;
        self.pending_timing = None;
        self.ttft = None;
        self.tps = None;
    }

    pub fn set_price(&mut self, model: ModelRef, price: Option<ModelPricing>) {
        self.prices.insert(model, price);
    }

    pub fn tokens_label(&self) -> Option<String> {
        let t = self.totals;
        (t != Usage::default()).then(|| format!("↑{} ↓{}", count(t.input), count(t.output)))
    }

    pub fn cost_label(&self) -> Option<String> {
        let cost = self.cost_usd;
        if self.unpriced || cost <= 0.0 || !cost.is_finite() {
            None
        } else if cost >= 1.0 {
            Some(format!("${cost:.2}"))
        } else if cost < 0.0005 {
            Some("<$0.001".into())
        } else {
            Some(format!("${cost:.3}"))
        }
    }

    pub fn session_cost(&self) -> String {
        if self.unpriced || !self.cost_usd.is_finite() {
            "unpriced".into()
        } else {
            self.cost_label().unwrap_or_else(|| "$0.00".into())
        }
    }

    pub fn record(&mut self, entry: &Entry, host: &impl TuiHost) {
        // Only pair transient timing with the committed response, never with
        // replayed history or a subsequent turn after cancellation.
        match entry {
            Entry::AssistantCommitted { usage, .. } => {
                let timing = self.pending_timing.take();
                self.ttft = timing.map(|(first, _)| first);
                self.tps = timing.and_then(|(_, elapsed)| {
                    let n = usage.as_ref()?.output;
                    if n == 0 || elapsed.is_zero() {
                        None
                    } else {
                        Some(n as f64 / elapsed.as_secs_f64())
                    }
                });
            }
            Entry::TurnEnded { .. } | Entry::TurnStarted { .. } => self.pending_timing = None,
            _ => {}
        }
        match entry {
            Entry::AuthorityUpdated { authority, .. } | Entry::TurnResumed { authority, .. } => {
                self.model = Some(authority.model().clone());
            }
            Entry::AssistantCommitted { usage: Some(u), .. } => {
                self.totals.input = self.totals.input.saturating_add(u.input);
                self.totals.output = self.totals.output.saturating_add(u.output);
                self.totals.cache_read = self.totals.cache_read.saturating_add(u.cache_read);
                self.totals.cache_write = self.totals.cache_write.saturating_add(u.cache_write);
                self.last = Some(*u);
                self.compacted = false;
                // The frozen authority, not today's selected route, identifies the response's model.
                if let Some(model) = &self.model
                    && let Some(p) = *self
                        .prices
                        .entry(model.clone())
                        .or_insert_with(|| host.model_meta(model).pricing)
                {
                    self.cost_usd += cost(*u, p);
                } else if *u != Usage::default() {
                    self.unpriced = true;
                }
            }
            Entry::AssistantCommitted { usage: None, .. } => self.last = None,
            Entry::Compaction { .. } => {
                self.last = None;
                self.compacted = true;
            }
            Entry::TurnStarted { .. } | Entry::OperatorStarted { .. } | Entry::TurnEnded { .. } => {
                self.model = None
            }
            _ => {}
        }
    }
}

pub(super) fn context(u: Usage) -> u64 {
    u.input
        .max(u.cache_read.saturating_add(u.cache_write))
        .saturating_add(u.output)
}

pub(super) fn cache_hit(u: Usage) -> Option<f64> {
    let input = u.input.max(u.cache_read.saturating_add(u.cache_write));
    if input == 0 {
        return None;
    }
    Some(100.0 * u.cache_read as f64 / input as f64)
}

pub(super) fn count(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{:.1}k", n as f64 / 1_000.0),
        10_000..1_000_000 => format!("{:.0}k", n as f64 / 1_000.0),
        1_000_000..10_000_000 => format!("{:.1}M", n as f64 / 1_000_000.0),
        _ => format!("{:.0}M", n as f64 / 1_000_000.0),
    }
}

fn cost(u: Usage, p: ModelPricing) -> f64 {
    let uncached = u
        .input
        .saturating_sub(u.cache_read.saturating_add(u.cache_write));
    (uncached as f64 * p.input
        + u.output as f64 * p.output
        + u.cache_read as f64 * p.cache_read
        + u.cache_write as f64 * p.cache_write)
        / 1_000_000.0
}
