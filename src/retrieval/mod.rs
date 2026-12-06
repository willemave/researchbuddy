//! Reconcile ordered result lists while retaining the URLs and queries used to find evidence.
use crate::providers::search::{SearchHit, SearchPage};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use url::Url;

/// Admit the original question and distinct planner/refiner suggestions in priority order.
pub fn expand_queries(original: &str, suggestions: &[String], limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    std::iter::once(original)
        .chain(suggestions.iter().map(String::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| {
            seen.insert(
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase(),
            )
        })
        .take(limit)
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Discovery {
    pub provider: String,
    pub query: String,
    pub rank: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RankedHit {
    pub hit: SearchHit,
    pub canonical_url: String,
    pub discoveries: Vec<Discovery>,
    pub fusion_score: f64,
}

fn canonical(url: &str) -> Option<(String, String)> {
    let mut parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    let host = parsed.host_str()?.trim_start_matches("www.").to_owned();
    // Preserve client-side routes and signed URLs. Only strip conventional tracking fields.
    if !parsed
        .fragment()
        .is_some_and(|s| s.starts_with('/') || s.starts_with('!'))
    {
        parsed.set_fragment(None);
    }
    if let Some(raw) = parsed.query() {
        let pairs: Vec<_> = raw
            .split('&')
            .filter(|pair| {
                let name = pair
                    .split('=')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                !name.starts_with("utm_") && !matches!(name.as_str(), "fbclid" | "gclid")
            })
            .collect();
        if pairs.len() != raw.split('&').count() {
            let kept = pairs.join("&");
            parsed.set_query((!kept.is_empty()).then_some(&kept));
        }
    }
    Some((parsed.into(), host))
}

/// Supply pages in planner order. Network completion order must not break ties.
pub fn reconcile(pages: &[SearchPage], seen: &HashSet<String>, limit: usize) -> Vec<RankedHit> {
    if limit == 0 {
        return Vec::new();
    }
    let excluded: HashSet<_> = seen
        .iter()
        .filter_map(|s| canonical(s).map(|p| p.0))
        .collect();
    let mut by_url = HashMap::new();
    let mut candidates: Vec<(String, RankedHit)> = Vec::new();
    let mut lists_seen = HashSet::new();
    for page in pages {
        if !lists_seen.insert((&page.provider, &page.query)) {
            continue;
        }
        let mut list_urls = HashSet::new();
        for (index, hit) in page.hits.iter().enumerate() {
            let Some((key, host)) = canonical(&hit.url) else {
                continue;
            };
            if excluded.contains(&key) || !list_urls.insert(key.clone()) {
                continue;
            }
            let index_in_pool = *by_url.entry(key.clone()).or_insert_with(|| {
                candidates.push((
                    host,
                    RankedHit {
                        hit: hit.clone(),
                        canonical_url: key,
                        discoveries: vec![],
                        fusion_score: 0.0,
                    },
                ));
                candidates.len() - 1
            });
            let result = &mut candidates[index_in_pool].1;
            let rank = index + 1;
            result.fusion_score += 1.0 / (60 + rank) as f64;
            result.discoveries.push(Discovery {
                provider: page.provider.clone(),
                query: page.query.clone(),
                rank,
            });
            // Keep the first ranked URL and enrich missing content from later providers.
            if result.hit.markdown.is_none() {
                result.hit.markdown.clone_from(&hit.markdown);
            }
            if result.hit.snippet.is_none() {
                result.hit.snippet.clone_from(&hit.snippet);
            }
            if result.hit.html.is_none() {
                result.hit.html.clone_from(&hit.html);
            }
        }
    }
    candidates.sort_by(|a, b| b.1.fusion_score.total_cmp(&a.1.fusion_score));
    let mut hosts = HashSet::new();
    let (first, repeats): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|(host, _)| hosts.insert(host.clone()));
    first
        .into_iter()
        .chain(repeats)
        .take(limit)
        .map(|(_, hit)| hit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::search::SearchUsage;
    fn page(query: &str, urls: &[&str]) -> SearchPage {
        SearchPage {
            query: query.into(),
            provider: "exa".into(),
            usage: SearchUsage::default(),
            hits: urls
                .iter()
                .map(|url| SearchHit {
                    url: (*url).into(),
                    ..Default::default()
                })
                .collect(),
        }
    }
    #[test]
    fn original_survives_duplicate_planner_suggestions() {
        assert_eq!(
            expand_queries(
                "Pacific Fisheries",
                &[" PACIFIC  fisheries ".into(), "catch records".into()],
                2
            ),
            vec!["Pacific Fisheries", "catch records"]
        );
    }
    #[test]
    fn fuse_once_per_query_and_diversify_before_backfilling() {
        let one = page(
            "one",
            &[
                "https://a.test/1",
                "https://a.test/2?utm_source=x",
                "https://a.test/2",
            ],
        );
        let two = page("two", &["https://a.test/2#sources", "https://b.test/1"]);
        let result = reconcile(&[one.clone(), two, one], &HashSet::new(), 3);
        assert_eq!(
            result
                .iter()
                .map(|h| h.canonical_url.as_str())
                .collect::<Vec<_>>(),
            ["https://a.test/2", "https://b.test/1", "https://a.test/1"]
        );
        assert_eq!(
            result[0]
                .discoveries
                .iter()
                .map(|d| d.rank)
                .collect::<Vec<_>>(),
            [2, 1]
        );
    }
    #[test]
    fn exclude_seen_aliases_but_keep_semantic_query_parameters_and_hash_routes() {
        let page = page(
            "one",
            &[
                "https://a.test/?id=1&utm_medium=x",
                "https://a.test/?id=2",
                "https://a.test/#/stories/2",
                "https://a.test/#/stories/3",
            ],
        );
        let ranked = reconcile(
            &[page],
            &HashSet::from(["https://a.test/?id=1".to_string()]),
            10,
        );
        assert_eq!(ranked.len(), 3);
        assert!(ranked
            .iter()
            .any(|r| r.canonical_url == "https://a.test/?id=2"));
    }
}
