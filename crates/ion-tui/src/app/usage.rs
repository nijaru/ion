use std::collections::HashMap;

use ion_core::Entry;
use ion_wire::{ModelRef, Usage};

use super::{ModelPricing, TuiHost};

#[derive(Default)]
pub(super) struct SessionUsage {
    pub totals: Usage,
    pub last: Option<Usage>,
    pub cost_usd: f64,
    pub compacted: bool,
    model: Option<ModelRef>,
    prices: HashMap<ModelRef, Option<ModelPricing>>,
}

impl SessionUsage {
    pub fn set_price(&mut self, model: ModelRef, price: Option<ModelPricing>) {
        self.prices.insert(model, price);
    }

    pub fn record(&mut self, entry: &Entry, host: &impl TuiHost) {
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
                }
            }
            Entry::Compaction { .. } => {
                self.last = None;
                self.compacted = true;
            }
            Entry::TurnStarted { .. } | Entry::TurnEnded { .. } => self.model = None,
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
    (u.input > 0 && (u.cache_read > 0 || u.cache_write > 0))
        .then(|| (100.0 * u.cache_read as f64 / u.input as f64).min(100.0))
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
