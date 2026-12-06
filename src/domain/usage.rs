//! Usage and cost tracking across LLM calls, search providers, and source ingestion.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::providers::search::SearchPage;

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
}

#[derive(Debug, Default)]
struct TrackerInner {
    input_tokens: u64,
    output_tokens: u64,
    requests: u64,
    per_model: BTreeMap<String, LlmUsage>,
    sources: BTreeMap<String, usize>,
    search: BTreeMap<String, SearchTotals>,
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
        let provider = page.provider.trim().to_ascii_lowercase();
        if provider.is_empty() {
            return;
        }
        let usage = &page.usage;
        let mut guard = self.inner.lock().expect("usage tracker lock poisoned");
        let entry = guard
            .search
            .entry(provider.clone())
            .or_insert_with(|| SearchTotals {
                provider,
                ..Default::default()
            });
        entry.requests += 1;
        entry.requested_results += usage.requested_results;
        entry.returned_results += usage.returned_results;
        if let Some(credits) = usage.reported_credits.or(usage.estimated_credits) {
            entry.credit_total += credits;
            entry.has_credit = true;
            if usage.reported_credits.is_none() {
                entry.any_estimated = true;
            }
        }
        if let Some(cost) = usage.reported_usd.or(usage.estimated_usd) {
            entry.cost_total_usd += cost;
            entry.has_cost = true;
            if usage.reported_usd.is_none() {
                entry.any_estimated = true;
            }
        }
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

        let mut search_requests = 0;
        let mut search_requested = 0;
        let mut search_returned = 0;
        let mut credit_sum = 0.0;
        let mut has_any_credit = false;
        let mut cost_sum = 0.0;
        let mut has_any_cost = false;
        let mut any_estimated = false;

        let search_usage_by_provider = guard
            .search
            .iter()
            .map(|(k, v)| {
                search_requests += v.requests;
                search_requested += v.requested_results;
                search_returned += v.returned_results;
                if v.has_credit {
                    credit_sum += v.credit_total;
                    has_any_credit = true;
                }
                if v.has_cost {
                    cost_sum += v.cost_total_usd;
                    has_any_cost = true;
                }
                if v.any_estimated {
                    any_estimated = true;
                }
                (
                    k.clone(),
                    SearchUsageSnapshot {
                        provider: v.provider.clone(),
                        requests: v.requests,
                        requested_results: v.requested_results,
                        returned_results: v.returned_results,
                        credit_total: v.has_credit.then_some(v.credit_total),
                        cost_total_usd: v.has_cost.then_some(v.cost_total_usd),
                        cost_estimated: v.any_estimated,
                    },
                )
            })
            .collect();

        UsageSnapshot {
            input_tokens: guard.input_tokens,
            output_tokens: guard.output_tokens,
            requests: guard.requests,
            sources: guard.sources.clone(),
            per_model,
            search_requests,
            search_requested_results: search_requested,
            search_returned_results: search_returned,
            search_usage_by_provider,
            search_credit_total: has_any_credit.then_some(credit_sum),
            search_cost_total_usd: has_any_cost.then_some(cost_sum),
            search_cost_any_estimated: any_estimated,
        }
    }
}
