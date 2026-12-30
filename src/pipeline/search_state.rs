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
use crate::retrieval::{canonical_url, is_published_key, Candidate, Discovery};

/// Everything that changes what the provider returns. The provider itself is fixed per run.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SearchKey {
    query: String,
    category: Option<&'static str>,
    limit: usize,
}

#[derive(Default)]
struct WorkGroup {
    discoveries: Vec<Discovery>,
    published_id: Option<String>,
    claimed: bool,
}

#[derive(Default)]
struct WorkLedger {
    /// Unified work groups tracking discoveries, published IDs, and claim ownership together.
    groups: Vec<WorkGroup>,
    key_to_group: HashMap<String, usize>,
    /// Dead canonical URLs that failed every reader; never re-claimed even if the work is released.
    failed_urls: HashSet<String>,
}

impl WorkLedger {
    fn non_conflicting_groups(&self, keys: &[String], own_pub: Option<&str>) -> Vec<usize> {
        let mut matched: Vec<usize> = keys
            .iter()
            .filter_map(|key| self.key_to_group.get(key).copied())
            .filter(|&group_id| {
                let existing_pub = self.groups[group_id].published_id.as_deref();
                !matches!((own_pub, existing_pub), (Some(a), Some(b)) if a != b)
            })
            .collect();
        matched.sort_unstable();
        matched.dedup();
        matched
    }

    /// Ensure all non-conflicting keys for a work point to one merged group and return its index.
    fn merge_keys(&mut self, keys: &[String]) -> usize {
        let own_pub = keys.iter().find(|k| is_published_key(k)).cloned();
        let matched = self.non_conflicting_groups(keys, own_pub.as_deref());
        let target = if let Some(&first) = matched.first() {
            first
        } else {
            self.groups.push(WorkGroup {
                published_id: own_pub.clone(),
                ..WorkGroup::default()
            });
            self.groups.len() - 1
        };
        if self.groups[target].published_id.is_none() {
            self.groups[target].published_id = own_pub.clone();
        }
        for &other in matched.iter().skip(1) {
            let moved = std::mem::take(&mut self.groups[other]);
            extend_unique_discoveries(&mut self.groups[target].discoveries, moved.discoveries);
            self.groups[target].claimed |= moved.claimed;
            if self.groups[target].published_id.is_none() {
                self.groups[target].published_id = moved.published_id;
            }
            for group_id in self.key_to_group.values_mut() {
                if *group_id == other {
                    *group_id = target;
                }
            }
        }
        for key in keys {
            // Never overwrite a key already owned by a group with a different published ID.
            let conflicts_existing = self.key_to_group.get(key).is_some_and(|&gid| {
                matches!(
                    (own_pub.as_deref(), self.groups[gid].published_id.as_deref()),
                    (Some(a), Some(b)) if a != b
                )
            });
            if !conflicts_existing {
                self.key_to_group.insert(key.clone(), target);
            }
        }
        target
    }

    fn is_claimed(&self, keys: &[String]) -> bool {
        if keys.iter().any(|key| self.failed_urls.contains(key)) {
            return true;
        }
        let own_pub = keys
            .iter()
            .find(|k| is_published_key(k))
            .map(String::as_str);
        self.non_conflicting_groups(keys, own_pub)
            .into_iter()
            .any(|gid| self.groups[gid].claimed)
    }
}

#[derive(Default)]
pub(crate) struct SharedSearchState {
    sent: Mutex<HashMap<SearchKey, Arc<OnceCell<SearchPage>>>>,
    /// Unified discovery provenance, claim ownership, and dead-URL tracking under one lock.
    ledger: Mutex<WorkLedger>,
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
    /// Merges non-conflicting alias groups transitively so earlier URLs gain discoveries from
    /// later aliases, and newly learned aliases automatically inherit the work's claim state.
    pub(crate) fn record_discoveries(&self, lane: &str, works: &[Candidate<'_>]) {
        let mut ledger = self.ledger.lock().expect("work ledger lock poisoned");
        for work in works {
            let target = ledger.merge_keys(&work.keys);
            let found = work.discoveries.iter().map(|d| Discovery {
                lane: Some(lane.to_string()),
                ..d.clone()
            });
            extend_unique_discoveries(&mut ledger.groups[target].discoveries, found);
        }
    }

    pub(crate) fn discoveries_for(&self, url: &str, work_id: Option<&str>) -> Vec<Discovery> {
        let ledger = self.ledger.lock().expect("work ledger lock poisoned");
        let group = work_id
            .and_then(|id| ledger.key_to_group.get(id).copied())
            .or_else(|| ledger.key_to_group.get(&canonical_url(url)?).copied());
        group
            .and_then(|idx| ledger.groups.get(idx))
            .map(|g| g.discoveries.clone())
            .unwrap_or_default()
    }

    /// True when any key is a failed dead URL or belongs to a non-conflicting claimed work.
    pub(crate) fn is_claimed(&self, keys: &[String]) -> bool {
        self.ledger
            .lock()
            .expect("work ledger lock poisoned")
            .is_claimed(keys)
    }

    /// True when no lane owns this work yet and none of its URLs already failed. The caller then
    /// owns the work group.
    pub(crate) fn claim(&self, keys: &[String]) -> bool {
        let mut ledger = self.ledger.lock().expect("work ledger lock poisoned");
        if ledger.is_claimed(keys) {
            return false;
        }
        let target = ledger.merge_keys(keys);
        ledger.groups[target].claimed = true;
        true
    }

    /// When every version a lane tried for a work failed, mark those dead URLs permanently failed
    /// and release claim ownership on the work group so any untried alias URL can still be read.
    pub(crate) fn release_failed_work(&self, keys: &[String], failed_urls: &[String]) {
        let mut ledger = self.ledger.lock().expect("work ledger lock poisoned");
        let own_pub = keys
            .iter()
            .find(|k| is_published_key(k))
            .map(String::as_str);
        let matched = ledger.non_conflicting_groups(keys, own_pub);
        for gid in matched {
            ledger.groups[gid].claimed = false;
        }
        for url in failed_urls {
            ledger.failed_urls.insert(url.clone());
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

        // If Lane 1 failed to read A, dead url_A stays blocked while previously discovered alias
        // url_B is cleanly unblocked so another lane can read it.
        state.release_failed_work(&a_works[0].keys, &["https://a.test/paper".to_string()]);
        assert!(!state.claim(&["https://a.test/paper".to_string()]));
        assert!(state.claim(&["https://b.test/paper".to_string()]));
    }

    #[test]
    fn distinct_published_dois_with_shared_title_keep_separate_discoveries_and_claims() {
        let state = SharedSearchState::default();
        let title = "Five ways to grow tomatoes indoors";
        let d1_page = single_page(
            "q1",
            SearchHit {
                url: "https://doi.org/10.1000/first".into(),
                title: Some(title.into()),
                author: Some("Ada Smith".into()),
                published_date: Some("2026-03-01".into()),
                ..Default::default()
            },
        );
        let d2_page = single_page(
            "q2",
            SearchHit {
                url: "https://doi.org/10.1000/second".into(),
                title: Some(title.into()),
                author: Some("Smith, Ada".into()),
                published_date: Some("2026-03-05".into()),
                ..Default::default()
            },
        );
        let d1_works = group_hits(std::slice::from_ref(&d1_page));
        state.record_discoveries("Lane 1", &d1_works);
        assert!(state.claim(&d1_works[0].keys));

        let d2_works = group_hits(std::slice::from_ref(&d2_page));
        state.record_discoveries("Lane 2", &d2_works);
        assert!(!state.is_claimed(&d2_works[0].keys));
        assert!(state.claim(&d2_works[0].keys));

        assert_eq!(
            state
                .discoveries_for("https://doi.org/10.1000/first", Some("doi:10.1000/first"))
                .len(),
            1
        );
        assert_eq!(
            state
                .discoveries_for("https://doi.org/10.1000/second", Some("doi:10.1000/second"))
                .len(),
            1
        );
    }
}
