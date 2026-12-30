//! Usage and cost tracking across LLM calls, search providers, and source ingestion.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::providers::search::{SearchPage, SearchUsage};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LlmUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
    pub cached_input_tokens: u64,
}

impl LlmUsage {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUsageSnapshot {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchUsageSnapshot {
    pub provider: String,
    pub requests: usize,
    pub requested_results: usize,
    pub returned_results: usize,
    pub credit_total: Option<f64>,
    pub cost_total_usd: Option<f64>,
    pub cost_estimated: bool,
    #[serde(default)]
    pub unknown_cost_requests: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
    pub sources: BTreeMap<String, usize>,
    pub per_model: BTreeMap<String, ModelUsageSnapshot>,
    pub search_requests: usize,
    pub search_requested_results: usize,
    pub search_returned_results: usize,
    pub search_usage_by_provider: BTreeMap<String, SearchUsageSnapshot>,
    pub search_credit_total: Option<f64>,
    pub search_cost_total_usd: Option<f64>,
    pub search_cost_any_estimated: bool,
    /// Provider URL-to-content calls, and author lookups on X. Their cost is part of the search totals above.
    #[serde(default)]
    pub content_usage_by_provider: BTreeMap<String, SearchUsageSnapshot>,
}

impl UsageSnapshot {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

#[derive(Debug, Default)]
struct SearchTotals {
    provider: String,
    requests: usize,
    requested_results: usize,
    returned_results: usize,
    credit_total: f64,
    has_credit: bool,
    cost_total_usd: f64,
    has_cost: bool,
    any_estimated: bool,
    unknown_cost_requests: usize,
}

impl SearchTotals {
    fn add(&mut self, provider: &str, usage: &SearchUsage) {
        self.provider = provider.to_string();
        self.requests += 1;
        self.requested_results += usage.requested_results;
        self.returned_results += usage.returned_results;
        if let Some(credits) = usage.reported_credits.or(usage.estimated_credits) {
            self.credit_total += credits;
            self.has_credit = true;
            self.any_estimated |= usage.reported_credits.is_none();
        }
        if let Some(cost) = usage.reported_usd.or(usage.estimated_usd) {
            self.cost_total_usd += cost;
            self.has_cost = true;
            self.any_estimated |= usage.reported_usd.is_none();
        } else if usage.reported_credits.is_none() && usage.estimated_credits.is_none() {
            self.unknown_cost_requests += 1;
        }
    }

    fn snapshot(&self) -> SearchUsageSnapshot {
        SearchUsageSnapshot {
            provider: self.provider.clone(),
            requests: self.requests,
            requested_results: self.requested_results,
            returned_results: self.returned_results,
            credit_total: self.has_credit.then_some(self.credit_total),
            cost_total_usd: self.has_cost.then_some(self.cost_total_usd),
            cost_estimated: self.any_estimated,
            unknown_cost_requests: self.unknown_cost_requests,
        }
    }
}

#[derive(Debug, Default)]
struct TrackerInner {
    input_tokens: u64,
    output_tokens: u64,
    requests: u64,
    per_model: BTreeMap<String, LlmUsage>,
    sources: BTreeMap<String, usize>,
    search: BTreeMap<String, SearchTotals>,
    content: BTreeMap<String, SearchTotals>,
}

#[derive(Debug, Clone, Default)]
pub struct UsageTracker {
    inner: Arc<Mutex<TrackerInner>>,
}

impl UsageTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_llm(&self, usage: &LlmUsage, model_name: Option<&str>) {
        let mut guard = self.inner.lock().expect("usage tracker lock poisoned");
        guard.input_tokens += usage.input_tokens;
        guard.output_tokens += usage.output_tokens;
        guard.requests += usage.requests;
        if let Some(model) = model_name.filter(|m| !m.trim().is_empty()) {
            let entry = guard.per_model.entry(model.to_string()).or_default();
            entry.input_tokens += usage.input_tokens;
            entry.output_tokens += usage.output_tokens;
            entry.cached_input_tokens += usage.cached_input_tokens;
            entry.requests += usage.requests;
        }
    }

    pub fn add_source(&self, source: &str, count: usize) {
        let normalized = source.trim().to_ascii_lowercase();
        if normalized.is_empty() || count == 0 {
            return;
        }
        let mut guard = self.inner.lock().expect("usage tracker lock poisoned");
        *guard.sources.entry(normalized).or_insert(0) += count;
    }

    pub fn add_search(&self, page: &SearchPage) {
        self.add_search_usage(&page.provider, &page.usage);
    }

    pub fn add_search_usage(&self, provider: &str, usage: &SearchUsage) {
        let provider = provider.trim().to_ascii_lowercase();
        if provider.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().expect("usage tracker lock poisoned");
        guard
            .search
            .entry(provider.clone())
            .or_default()
            .add(&provider, usage);
    }

    pub fn add_content_fetch(&self, provider: &str, usage: &SearchUsage) {
        let mut guard = self.inner.lock().expect("usage tracker lock poisoned");
        guard
            .content
            .entry(provider.to_string())
            .or_default()
            .add(provider, usage);
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let guard = self.inner.lock().expect("usage tracker lock poisoned");
        let per_model = guard
            .per_model
            .iter()
            .map(|(model, u)| {
                (
                    model.clone(),
                    ModelUsageSnapshot {
                        model: model.clone(),
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        requests: u.requests,
                    },
                )
            })
            .collect();

        let billed = || guard.search.values().chain(guard.content.values());
        let snapshots = |totals: &BTreeMap<String, SearchTotals>| {
            totals
                .iter()
                .map(|(name, t)| (name.clone(), t.snapshot()))
                .collect::<BTreeMap<_, _>>()
        };

        UsageSnapshot {
            input_tokens: guard.input_tokens,
            output_tokens: guard.output_tokens,
            requests: guard.requests,
            sources: guard.sources.clone(),
            per_model,
            search_requests: guard.search.values().map(|t| t.requests).sum(),
            search_requested_results: guard.search.values().map(|t| t.requested_results).sum(),
            search_returned_results: guard.search.values().map(|t| t.returned_results).sum(),
            search_usage_by_provider: snapshots(&guard.search),
            search_credit_total: billed()
                .any(|t| t.has_credit)
                .then(|| billed().map(|t| t.credit_total).sum()),
            search_cost_total_usd: billed()
                .any(|t| t.has_cost)
                .then(|| billed().map(|t| t.cost_total_usd).sum()),
            search_cost_any_estimated: billed().any(|t| t.any_estimated),
            content_usage_by_provider: snapshots(&guard.content),
        }
    }
}
