//! Reconcile ordered result lists while retaining the URLs and queries used to find evidence.
use crate::providers::search::{SearchHit, SearchPage};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use url::Url;

mod coverage;
mod work;

pub use coverage::{is_text_relevant, rank_by_coverage, CoveredHit, SentQuery};
pub(crate) use work::is_published_key;
pub use work::published_id;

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
    /// Lane that ran the query. Absent in runs stored before lanes were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// The URL this search returned, which may be another version of the page that was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// One work, found at one or more URLs.
#[derive(Clone, Debug)]
pub struct RankedHit {
    /// The version with the richest text.
    pub hit: SearchHit,
    pub canonical_url: String,
    /// The other versions, richest first.
    pub alternates: Vec<SearchHit>,
    /// Canonical URLs and work identifiers. A result sharing any of them is the same work.
    pub keys: Vec<String>,
    pub work_id: Option<String>,
    pub discoveries: Vec<Discovery>,
    pub fusion_score: f64,
    /// `fusion_score` after the penalty for repeated hosts.
    pub priority: f64,
}

pub fn canonical_url(url: &str) -> Option<String> {
    let mut parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    parsed.host_str()?;
    // Keep hash routes and preserve the encoding and order of non-tracking fields.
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
    Some(parsed.into())
}

/// Results that share a key, directly or through another result.
#[derive(Default)]
struct WorkGroups {
    parent: Vec<usize>,
    published: Vec<Option<String>>,
    by_key: HashMap<String, usize>,
}

impl WorkGroups {
    fn root(&self, mut group: usize) -> usize {
        while self.parent[group] != group {
            group = self.parent[group];
        }
        group
    }

    fn add(&mut self, keys: &[String]) -> usize {
        let mut group = self.parent.len();
        self.parent.push(group);
        let own_pub = keys.iter().find(|k| work::is_published_key(k)).cloned();
        self.published.push(own_pub);
        for key in keys {
            if let Some(&known) = self.by_key.get(key) {
                let known = self.root(known);
                let g_root = self.root(group);
                // Distinct published identifiers (e.g. different DOIs) must never merge via a
                // shared title key. Explicit arXiv-DOI equivalence already normalizes to `arxiv:`.
                let conflict = match (&self.published[g_root], &self.published[known]) {
                    (Some(a), Some(b)) => a != b,
                    _ => false,
                };
                if conflict {
                    continue;
                }
                let joined = g_root.min(known);
                let other = g_root.max(known);
                self.parent[other] = joined;
                if self.published[joined].is_none() {
                    self.published[joined] = self.published[other].clone();
                }
                group = joined;
            } else {
                self.by_key.insert(key.clone(), group);
            }
        }
        self.root(group)
    }
}

struct Listed<'a> {
    hit: &'a SearchHit,
    canonical_url: String,
    keys: Vec<String>,
    group: usize,
    list: usize,
    rank: usize,
}

#[derive(Default)]
pub(crate) struct Candidate<'a> {
    /// One entry per canonical URL, in the order found.
    versions: Vec<(String, Vec<&'a SearchHit>)>,
    pub(crate) keys: Vec<String>,
    lists: HashSet<usize>,
    pub(crate) discoveries: Vec<Discovery>,
    score: f64,
}

impl<'a> Candidate<'a> {
    fn add(&mut self, listed: Listed<'a>, page: &SearchPage) {
        // Several versions in one list are one vote for the work.
        if self.lists.insert(listed.list) {
            self.score += 1.0 / (60.0 + listed.rank as f64);
        }
        self.discoveries.push(Discovery {
            provider: page.provider.clone(),
            query: page.query.clone(),
            rank: listed.rank,
            lane: None,
            url: Some(listed.hit.url.clone()),
        });
        for key in listed.keys {
            if !self.keys.contains(&key) {
                self.keys.push(key);
            }
        }
        let known = self
            .versions
            .iter_mut()
            .find(|(url, _)| *url == listed.canonical_url);
        match known {
            Some((_, hits)) => hits.push(listed.hit),
            None => self.versions.push((listed.canonical_url, vec![listed.hit])),
        }
    }

    fn into_ranked(self) -> RankedHit {
        let work_id = work::work_id(&self.keys, self.versions.len());
        let mut versions: Vec<(String, SearchHit)> = self
            .versions
            .into_iter()
            .map(|(url, hits)| (url, merge_hits(&hits)))
            .collect();
        // Stable, so equally rich versions keep the order they were found in.
        versions.sort_by_key(|(_, hit)| std::cmp::Reverse(work::richness(hit)));
        let mut versions = versions.into_iter();
        let (canonical_url, hit) = versions.next().expect("a candidate has a version");
        RankedHit {
            hit,
            canonical_url,
            alternates: versions.map(|(_, hit)| hit).collect(),
            keys: self.keys,
            work_id,
            discoveries: self.discoveries,
            fusion_score: self.score,
            priority: self.score,
        }
    }
}

/// Combine results for the same URL, taking the first value found for each field.
fn merge_hits(hits: &[&SearchHit]) -> SearchHit {
    let first = |field: fn(&SearchHit) -> &Option<String>| {
        hits.iter().find_map(|hit| field(hit).as_ref()).cloned()
    };
    SearchHit {
        rank: hits[0].rank,
        url: hits[0].url.clone(),
        title: first(|h| &h.title),
        author: first(|h| &h.author),
        published_date: first(|h| &h.published_date),
        snippet: first(|h| &h.snippet),
        markdown: first(|h| &h.markdown),
        html: first(|h| &h.html),
    }
}

/// Fuse result lists into works that share no key with `seen`, best first.
/// Supply pages in planner order. Network completion order must not break ties.
pub fn reconcile(pages: &[SearchPage], seen: &HashSet<String>, limit: usize) -> Vec<RankedHit> {
    rank_unclaimed(
        group_hits(pages),
        |keys| keys.iter().any(|key| seen.contains(key)),
        limit,
    )
}

/// The works that the result lists contain, in the order found.
pub(crate) fn group_hits(pages: &[SearchPage]) -> Vec<Candidate<'_>> {
    let mut groups = WorkGroups::default();
    let mut listed = Vec::new();
    let mut lists_seen = HashSet::new();
    for (list, page) in pages.iter().enumerate() {
        if !lists_seen.insert((&page.provider, &page.query)) {
            continue;
        }
        let mut list_urls = HashSet::new();
        for (index, hit) in page.hits.iter().enumerate() {
            let Some(canonical_url) = canonical_url(&hit.url) else {
                continue;
            };
            if !list_urls.insert(canonical_url.clone()) {
                continue;
            }
            let mut keys = vec![canonical_url.clone()];
            keys.extend(work::work_keys(hit));
            listed.push(Listed {
                hit,
                group: groups.add(&keys),
                canonical_url,
                keys,
                list,
                rank: hit.rank.unwrap_or(index + 1),
            });
        }
    }

    let mut by_group = HashMap::new();
    let mut candidates: Vec<Candidate> = Vec::new();
    for item in listed {
        let slot = *by_group.entry(groups.root(item.group)).or_insert_with(|| {
            candidates.push(Candidate::default());
            candidates.len() - 1
        });
        let page = &pages[item.list];
        candidates[slot].add(item, page);
    }

    // Strip any weak `title:` key shared by works with distinct published IDs so downstream
    // discovery ledgers and claim checks never conflate them.
    let mut title_pubs: HashMap<String, HashSet<String>> = HashMap::new();
    for c in &candidates {
        if let Some(pub_id) = c.keys.iter().find(|k| work::is_published_key(k)) {
            for k in c.keys.iter().filter(|k| work::is_title_key(k)) {
                title_pubs
                    .entry(k.clone())
                    .or_default()
                    .insert(pub_id.clone());
            }
        }
    }
    let conflicted_titles: HashSet<String> = title_pubs
        .into_iter()
        .filter(|(_, pubs)| pubs.len() > 1)
        .map(|(title, _)| title)
        .collect();
    if !conflicted_titles.is_empty() {
        for c in &mut candidates {
            c.keys.retain(|k| !conflicted_titles.contains(k));
        }
    }

    candidates
}

/// Rank the works not excluded by `is_claimed`. Claimed works must be excluded first, because a
/// claimed page would otherwise push down other pages of its host.
pub(crate) fn rank_unclaimed<F>(
    candidates: Vec<Candidate<'_>>,
    mut is_claimed: F,
    limit: usize,
) -> Vec<RankedHit>
where
    F: FnMut(&[String]) -> bool,
{
    let mut ranked: Vec<RankedHit> = candidates
        .into_iter()
        .filter(|c| !is_claimed(&c.keys))
        .map(Candidate::into_ranked)
        .collect();
    ranked.sort_by(|a, b| b.fusion_score.total_cmp(&a.fusion_score));
    // A second page on the same host can still outrank a weak match elsewhere.
    let mut per_host: HashMap<String, usize> = HashMap::new();
    for hit in &mut ranked {
        let previous = per_host.entry(host_of(&hit.canonical_url)).or_insert(0);
        hit.priority = hit.fusion_score / (1.0 + 0.25 * *previous as f64);
        *previous += 1;
    }
    ranked.sort_by(|a, b| b.priority.total_cmp(&a.priority));
    ranked.truncate(limit);
    ranked
}

fn host_of(canonical_url: &str) -> String {
    let parsed = Url::parse(canonical_url).ok();
    let host = parsed.as_ref().and_then(Url::host_str).unwrap_or_default();
    host.trim_start_matches("www.").to_string()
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
    fn a_claimed_page_does_not_push_down_others_of_its_host() {
        let pages = [page(
            "q",
            &["https://a.test/1", "https://a.test/2", "https://b.test/1"],
        )];
        let seen = HashSet::from([canonical_url("https://a.test/1").unwrap()]);
        let urls: Vec<_> = rank_unclaimed(
            group_hits(&pages),
            |keys| keys.iter().any(|key| seen.contains(key)),
            usize::MAX,
        )
        .into_iter()
        .map(|r| r.hit.url)
        .collect();
        assert_eq!(urls, ["https://a.test/2", "https://b.test/1"]);
    }

    #[test]
    fn two_widely_returned_papers_can_share_a_host() {
        let one = page(
            "one",
            &[
                "https://papers.test/a",
                "https://papers.test/b",
                "https://other.test/",
            ],
        );
        let two = page(
            "two",
            &[
                "https://papers.test/a",
                "https://papers.test/b",
                "https://else.test/",
            ],
        );
        let selected = reconcile(&[one, two], &HashSet::new(), 2);
        assert_eq!(selected[1].hit.url, "https://papers.test/b");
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

    #[test]
    fn versions_of_a_paper_are_one_work_with_one_vote_per_search() {
        let hit = |url: &str, title: &str, author: &str| SearchHit {
            url: url.into(),
            title: Some(title.into()),
            author: Some(author.into()),
            published_date: Some("2024-03-01".into()),
            ..Default::default()
        };
        let title = "Staged retrieval improves multi hop answers";
        let mut one = page("one", &[]);
        one.hits = vec![
            hit(
                "https://arxiv.org/abs/2403.01234",
                title,
                "Ada Roe, Sam Poe",
            ),
            hit(
                "https://arxiv.org/pdf/2403.01234v2",
                title,
                "Ada Roe, Sam Poe",
            ),
            hit(
                "https://other.test/",
                "Another page with a long title",
                "Kim Lee",
            ),
        ];
        let mut two = page("two", &[]);
        two.hits = vec![
            hit("https://lab.test/staged-retrieval", title, "Ada Roe"),
            hit("https://arxiv.org/html/2403.01234", title, ""),
        ];
        let pages = [one, two];
        let ranked = reconcile(&pages, &HashSet::new(), 10);
        assert_eq!(ranked.len(), 2);
        let paper = &ranked[0];
        assert_eq!(paper.work_id.as_deref(), Some("arxiv:2403.01234"));
        assert_eq!(paper.hit.url, "https://arxiv.org/html/2403.01234");
        assert_eq!(paper.alternates.len(), 3);
        assert_eq!(paper.discoveries.len(), 4);
        assert!((paper.fusion_score - 2.0 / 61.0).abs() < 1e-9);
        assert_eq!(ranked[1].work_id, None);

        // Reading any version takes the work.
        let seen = HashSet::from(["arxiv:2403.01234".to_string()]);
        assert_eq!(reconcile(&pages, &seen, 10).len(), 1);
    }

    #[test]
    fn distinct_dois_with_shared_title_never_merge_while_arxiv_doi_still_matches() {
        let shared = "Five ways to grow tomatoes indoors";
        let mut p = page("q", &[]);
        p.hits = vec![
            SearchHit {
                url: "https://doi.org/10.1000/first".into(),
                title: Some(shared.into()),
                author: Some("Ada Smith".into()),
                published_date: Some("2026-03-01".into()),
                ..Default::default()
            },
            SearchHit {
                url: "https://doi.org/10.1000/second".into(),
                title: Some(shared.into()),
                author: Some("Smith, Ada".into()),
                published_date: Some("2026-03-05".into()),
                ..Default::default()
            },
            SearchHit {
                url: "https://arxiv.org/abs/2403.01234".into(),
                ..Default::default()
            },
            SearchHit {
                url: "https://doi.org/10.48550/arXiv.2403.01234".into(),
                ..Default::default()
            },
        ];
        let ranked = reconcile(&[p], &HashSet::new(), 10);
        assert_eq!(ranked.len(), 3);
        let ids: HashSet<_> = ranked.iter().filter_map(|r| r.work_id.as_deref()).collect();
        assert_eq!(
            ids,
            HashSet::from([
                "doi:10.1000/first",
                "doi:10.1000/second",
                "arxiv:2403.01234"
            ])
        );
    }
}
