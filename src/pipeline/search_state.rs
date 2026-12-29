//! Search bookkeeping shared by all lanes of a run: request reuse, seen URLs and discoveries.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::OnceCell;
use tracing::{debug, warn};

use crate::config::Settings;
use crate::pipeline::review::RunCtx;
use crate::pipeline::telemetry::{SearchOutcome, SearchSource, TelemetryEvent};
use crate::providers::search::SearchPage;
use crate::retrieval::{canonical_url, reconcile, Discovery};

/// Everything that changes what the provider returns. The provider itself is fixed per run.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SearchKey {
    query: String,
    category: Option<&'static str>,
    limit: usize,
}

#[derive(Default)]
pub(crate) struct SharedSearchState {
    sent: Mutex<HashMap<SearchKey, Arc<OnceCell<SearchPage>>>>,
    /// Canonical URLs already taken by a lane.
    claimed: Mutex<HashSet<String>>,
    discoveries_by_url: Mutex<HashMap<String, Vec<Discovery>>>,
    errors: Mutex<Vec<String>>,
    successes: AtomicUsize,
}

impl SharedSearchState {
    pub(crate) fn record_success(&self) {
        self.successes.fetch_add(1, Ordering::Relaxed);
    }

    /// Message for a run in which every search failed.
    pub(crate) fn total_failure(&self) -> Option<String> {
        let errors = self.errors.lock().expect("search errors lock poisoned");
        let sample = errors.first()?;
        (self.successes.load(Ordering::Relaxed) == 0)
            .then(|| format!("all {} search request(s) failed ({sample})", errors.len()))
    }

    /// Record which lane found each URL, including URLs no lane goes on to read.
    pub(crate) fn record_discoveries(&self, lane: &str, pages: &[SearchPage]) {
        let ranked = reconcile(pages, &HashSet::new(), usize::MAX);
        let mut ledger = self
            .discoveries_by_url
            .lock()
            .expect("discoveries lock poisoned");
        for hit in &ranked {
            let entry = ledger.entry(hit.canonical_url.clone()).or_default();
            for found in &hit.discoveries {
                let known = entry.iter().any(|d| {
                    d.provider == found.provider
                        && d.query == found.query
                        && d.lane.as_deref() == Some(lane)
                });
                if !known {
                    entry.push(Discovery {
                        lane: Some(lane.to_string()),
                        ..found.clone()
                    });
                }
            }
        }
    }

    pub(crate) fn discoveries_for(&self, url: &str) -> Vec<Discovery> {
        let key = canonical_url(url).unwrap_or_else(|| url.to_string());
        self.discoveries_by_url
            .lock()
            .expect("discoveries lock poisoned")
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn claimed(&self) -> HashSet<String> {
        self.claimed.lock().expect("claimed lock poisoned").clone()
    }

    /// True when no lane had this URL yet. The caller then owns it.
    pub(crate) fn claim(&self, canonical_url: &str) -> bool {
        self.claimed
            .lock()
            .expect("claimed lock poisoned")
            .insert(canonical_url.to_string())
    }

    fn cell(&self, key: SearchKey) -> Arc<OnceCell<SearchPage>> {
        self.sent
            .lock()
            .expect("search cache lock poisoned")
            .entry(key)
            .or_default()
            .clone()
    }
}

pub(crate) struct WebSearch<'a> {
    pub(crate) lane: &'a str,
    pub(crate) round: usize,
    pub(crate) query: &'a str,
    pub(crate) intent: &'a str,
    pub(crate) category: Option<&'static str>,
    pub(crate) limit: usize,
}

pub(crate) struct WebSearchResult {
    /// `None` when the request failed.
    pub(crate) page: Option<SearchPage>,
    /// False when an identical request in this run supplied the page.
    pub(crate) sent: bool,
}

/// Search the configured provider once per distinct request in a run. Failures are not kept,
/// so another lane may try the same request again.
pub(crate) async fn web_search(ctx: &RunCtx<'_>, search: WebSearch<'_>) -> WebSearchResult {
    let provider = &ctx.deps.search_provider;
    let cell = ctx.searches.cell(SearchKey {
        query: search.query.to_string(),
        category: search.category,
        limit: search.limit,
    });
    let mut request_ms = None;
    let result = cell
        .get_or_try_init(|| async {
            let _permit = ctx.deps.search_limiter.acquire().await;
            debug!(
                "Search ({}, category={:?}): {}",
                search.lane, search.category, search.query
            );
            let started = Instant::now();
            let response = provider
                .search_with_category(search.query, search.limit, search.category)
                .await;
            request_ms = Some(started.elapsed().as_millis() as u64);
            response
        })
        .await;

    let sent = request_ms.is_some();
    let (page, outcome, error) = match result {
        Ok(page) => {
            let outcome = match (sent, page.hits.is_empty()) {
                (false, _) => SearchOutcome::Reused,
                (true, true) => SearchOutcome::ZeroHits,
                (true, false) => SearchOutcome::Hits,
            };
            (Some(page.clone()), outcome, None)
        }
        Err(err) => (None, SearchOutcome::Failed, Some(format!("{err:#}"))),
    };
    if let Some(page) = page.as_ref().filter(|_| sent) {
        ctx.searches.record_success();
        ctx.usage.add_search(page);
    }
    if let Some(error) = &error {
        warn!("Search query failed in lane {}: {error}", search.lane);
        ctx.searches
            .errors
            .lock()
            .expect("search errors lock poisoned")
            .push(error.clone());
    }
    ctx.telemetry.record(&TelemetryEvent::Search {
        lane: search.lane,
        round: search.round,
        intent: search.intent,
        source_type: SearchSource::Web,
        provider: provider.name(),
        category: search.category,
        query: search.query,
        outcome,
        candidate_count: page.as_ref().map_or(0, |p| p.hits.len()),
        request_count: usize::from(sent),
        latency_ms: request_ms.unwrap_or(0),
        error,
    });
    WebSearchResult { page, sent }
}

/// Results to ask for per query. Defaults to 10, Exa's flat price tier.
pub(crate) fn search_result_request_size(target_count: usize, settings: &Settings) -> usize {
    if target_count == 0 {
        return 0;
    }
    settings
        .search_num_results
        .min((target_count * 2).max(settings.search_min_results_per_query))
}
