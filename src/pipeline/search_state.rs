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
use crate::retrieval::{canonical_url, Candidate, Discovery};

/// Everything that changes what the provider returns. The provider itself is fixed per run.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SearchKey {
    query: String,
    category: Option<&'static str>,
    limit: usize,
}

#[derive(Default)]
struct DiscoveryLedger {
    /// Unified discovery lists shared across every alias key of a work.
    groups: Vec<Vec<Discovery>>,
    key_to_group: HashMap<String, usize>,
}

#[derive(Default)]
pub(crate) struct SharedSearchState {
    sent: Mutex<HashMap<SearchKey, Arc<OnceCell<SearchPage>>>>,
    /// Keys (URLs and work ids) of every work already taken by a lane.
    claimed: Mutex<HashSet<String>>,
    /// Each work's alias keys point to one shared discovery list.
    discoveries: Mutex<DiscoveryLedger>,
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

    /// Record which lane found each work, including works no lane goes on to read.
    /// Merges alias groups transitively so earlier URLs gain discoveries from later aliases, and
    /// propagates existing claims to newly learned alias URLs of an already-claimed work.
    pub(crate) fn record_discoveries(&self, lane: &str, works: &[Candidate<'_>]) {
        let mut ledger = self.discoveries.lock().expect("discoveries lock poisoned");
        let mut claimed = self.claimed.lock().expect("claimed lock poisoned");
        for work in works {
            let mut matched: Vec<usize> = work
                .keys
                .iter()
                .filter_map(|key| ledger.key_to_group.get(key).copied())
                .collect();
            matched.sort_unstable();
            matched.dedup();

            let target = if let Some(&first) = matched.first() {
                first
            } else {
                ledger.groups.push(Vec::new());
                ledger.groups.len() - 1
            };

            // Merge any other previously separate alias groups into `target`.
            for &other in matched.iter().skip(1) {
                let moved = std::mem::take(&mut ledger.groups[other]);
                extend_unique_discoveries(&mut ledger.groups[target], moved);
                for group_id in ledger.key_to_group.values_mut() {
                    if *group_id == other {
                        *group_id = target;
                    }
                }
            }

            let found = work.discoveries.iter().map(|d| Discovery {
                lane: Some(lane.to_string()),
                ..d.clone()
            });
            extend_unique_discoveries(&mut ledger.groups[target], found);
            for key in &work.keys {
                ledger.key_to_group.insert(key.clone(), target);
            }

            // If any key of this work is already claimed, bind newly discovered aliases to that
            // claim so a later bare URL without metadata cannot take a second slot.
            if work.keys.iter().any(|key| claimed.contains(key)) {
                claimed.extend(work.keys.iter().cloned());
            }
        }
    }

    pub(crate) fn discoveries_for(&self, url: &str, work_id: Option<&str>) -> Vec<Discovery> {
        let ledger = self.discoveries.lock().expect("discoveries lock poisoned");
        let group = work_id
            .and_then(|id| ledger.key_to_group.get(id).copied())
            .or_else(|| ledger.key_to_group.get(&canonical_url(url)?).copied());
        group
            .and_then(|idx| ledger.groups.get(idx))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn claimed(&self) -> HashSet<String> {
        self.claimed.lock().expect("claimed lock poisoned").clone()
    }

    /// True when no lane had this work yet, under any of its keys. The caller then owns it.
    pub(crate) fn claim(&self, keys: &[String]) -> bool {
        let mut claimed = self.claimed.lock().expect("claimed lock poisoned");
        if keys.iter().any(|key| claimed.contains(key)) {
            return false;
        }
        claimed.extend(keys.iter().cloned());
        true
    }

    /// When every version a lane tried for a work failed, keep the dead URLs claimed so no lane
    /// retries them, but release work-level identifiers so another lane can try a readable version.
    pub(crate) fn release_failed_work(&self, keys: &[String], failed_urls: &[String]) {
        let mut claimed = self.claimed.lock().expect("claimed lock poisoned");
        let failed: HashSet<&str> = failed_urls.iter().map(String::as_str).collect();
        for key in keys {
            if !failed.contains(key.as_str()) {
                claimed.remove(key);
            }
        }
        for url in failed_urls {
            claimed.insert(url.clone());
        }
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

fn extend_unique_discoveries(
    entry: &mut Vec<Discovery>,
    incoming: impl IntoIterator<Item = Discovery>,
) {
    for discovery in incoming {
        let same = |d: &Discovery| {
            d.provider == discovery.provider
                && d.query == discovery.query
                && d.lane == discovery.lane
                && d.url == discovery.url
        };
        if !entry.iter().any(same) {
            entry.push(discovery);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::search::{SearchHit, SearchPage, SearchUsage};
    use crate::retrieval::group_hits;

    fn single_page(query: &str, hit: SearchHit) -> SearchPage {
        SearchPage {
            provider: "exa".into(),
            query: query.into(),
            hits: vec![hit],
            usage: SearchUsage::default(),
        }
    }

    #[test]
    fn cross_lane_aliases_share_discoveries_and_claims_and_failed_work_releases_work_key() {
        let state = SharedSearchState::default();
        let a_page = single_page(
            "q1",
            SearchHit {
                url: "https://a.test/paper".into(),
                title: Some("Staged retrieval improves multi hop answers".into()),
                author: Some("Ada Roe".into()),
                published_date: Some("2024-03-01".into()),
                ..Default::default()
            },
        );
        let b_page = single_page(
            "q2",
            SearchHit {
                url: "https://b.test/paper".into(),
                title: Some("Staged retrieval improves multi hop answers".into()),
                author: Some("Roe, Ada".into()),
                published_date: Some("2024-03-10".into()),
                ..Default::default()
            },
        );

        let a_works = group_hits(std::slice::from_ref(&a_page));
        state.record_discoveries("Lane 1", &a_works);
        assert!(state.claim(&a_works[0].keys));

        // Lane 2 finds B under the same title key: A's URL must gain Lane 2's discovery, and B's
        // bare URL must become claimed so a later metadata-free hit for B cannot take a slot.
        let b_works = group_hits(std::slice::from_ref(&b_page));
        state.record_discoveries("Lane 2", &b_works);
        let a_disc = state.discoveries_for("https://a.test/paper", None);
        assert_eq!(a_disc.len(), 2, "{a_disc:?}");
        assert!(!state.claim(&["https://b.test/paper".to_string()]));

        // If Lane 1 failed to read A, dead url_A stays blocked while a fresh readable URL for the
        // same work can still be claimed by another lane.
        state.release_failed_work(&a_works[0].keys, &["https://a.test/paper".to_string()]);
        assert!(!state.claim(&["https://a.test/paper".to_string()]));
        assert!(state.claim(&[
            "https://c.test/paper".to_string(),
            a_works[0].keys[1].clone()
        ]));
    }
}
