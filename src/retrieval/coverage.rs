//! Prefer results that serve a kind of evidence the lane does not have yet.

use std::collections::HashSet;

use super::RankedHit;
use crate::domain::{QueryPurpose, SearchQuery};

/// Enough to lift a result past every other single match on its page of ten (1/70 against 1/61),
/// but never past one that two queries agree on (2/70).
const UNMET_PURPOSE_BONUS: f64 = 1.25;

/// A planned query and the text sent for it, which may carry a suffix.
pub struct SentQuery<'a> {
    pub sent: &'a str,
    pub planned: &'a SearchQuery,
}

pub struct CoveredHit {
    pub ranked: RankedHit,
    /// Specific purposes this result is relevant to. `General` is never listed.
    pub purposes: Vec<QueryPurpose>,
    /// Purpose-query pairs so the lane can re-verify relevance against the text actually read.
    pub(crate) purpose_queries: Vec<(QueryPurpose, String)>,
}

/// Reorder results greedily. A purpose counts as met once a chosen result serves it.
pub fn rank_by_coverage(
    ranked: Vec<RankedHit>,
    queries: &[SentQuery<'_>],
    met: &HashSet<QueryPurpose>,
) -> Vec<CoveredHit> {
    let mut met = met.clone();
    let mut remaining: Vec<CoveredHit> = ranked
        .into_iter()
        .map(|ranked| {
            let purpose_queries = purposes_served(&ranked, queries);
            let purposes = purpose_queries.iter().map(|(p, _)| *p).collect();
            CoveredHit {
                purposes,
                purpose_queries,
                ranked,
            }
        })
        .collect();
    let mut ordered = Vec::with_capacity(remaining.len());
    while remaining
        .iter()
        .any(|hit| hit.purposes.iter().any(|p| !met.contains(p)))
    {
        let score = |hit: &CoveredHit| {
            let adds_purpose = hit.purposes.iter().any(|p| !met.contains(p));
            hit.ranked.priority
                * if adds_purpose {
                    UNMET_PURPOSE_BONUS
                } else {
                    1.0
                }
        };
        // `max_by` keeps the last of equals, so go backwards to keep the earliest.
        let best = (0..remaining.len())
            .rev()
            .max_by(|&a, &b| score(&remaining[a]).total_cmp(&score(&remaining[b])))
            .expect("remaining is not empty");
        let hit = remaining.remove(best);
        met.extend(&hit.purposes);
        ordered.push(hit);
    }
    ordered.append(&mut remaining);
    ordered
}

fn purposes_served(hit: &RankedHit, queries: &[SentQuery<'_>]) -> Vec<(QueryPurpose, String)> {
    let mut purposes: Vec<(QueryPurpose, String)> = Vec::new();
    for query in queries {
        let purpose = query.planned.purpose;
        let found = hit
            .discoveries
            .iter()
            .any(|d| d.query == query.sent || d.query == query.planned.query.trim());
        if purpose != QueryPurpose::General
            && !purposes.iter().any(|(p, _)| *p == purpose)
            && found
            && is_relevant(hit, &query.planned.query)
        {
            purposes.push((purpose, query.planned.query.clone()));
        }
    }
    purposes
}

/// The result must name every year and model number of the query, and a third of its other words.
fn is_relevant(hit: &RankedHit, query: &str) -> bool {
    const TEXT_CHARS: usize = 4000;
    let hit = &hit.hit;
    let text: String = [&hit.title, &hit.published_date, &hit.snippet, &hit.markdown]
        .into_iter()
        .flatten()
        .flat_map(|part| part.chars().take(TEXT_CHARS).chain([' ']))
        .collect();
    is_text_relevant(&text, query)
}

/// Whether `text` provides positive evidence for `query` (all model/year tokens and enough terms).
pub fn is_text_relevant(text: &str, query: &str) -> bool {
    let found = terms(text);
    let all_query_terms = terms(query);
    let (exact, mut words): (Vec<_>, Vec<_>) = all_query_terms
        .iter()
        .filter(|t| t.len() > 3 || t.contains(|c: char| c.is_ascii_digit()))
        .cloned()
        .partition(|t| t.contains(|c: char| c.is_ascii_digit()));
    // Short all-acronym queries (e.g. "AI GPU") still require matching their terms.
    if exact.is_empty() && words.is_empty() {
        words = all_query_terms
            .into_iter()
            .filter(|t| t.len() >= 2)
            .collect();
    }
    if exact.is_empty() && words.is_empty() {
        return false;
    }
    let shared = words.iter().filter(|w| found.contains(*w)).count();
    exact.iter().all(|t| found.contains(t))
        && (words.is_empty() || (shared >= 1 && shared * 3 >= words.len()))
}

/// Lowercase words with regular plurals cut. Hyphens are closed up (`WH-1000XM5` is `wh1000xm5`),
/// except between digits, so dates and ranges keep their years. Alphanumeric model codes keep
/// trailing `s` (e.g. `A7S` stays `a7s`, distinct from `a7`).
fn terms(text: &str) -> HashSet<String> {
    let mut joined = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '-' {
            joined.extend(c.to_lowercase());
        } else if joined.ends_with(|p: char| p.is_ascii_digit())
            && chars.peek().is_some_and(char::is_ascii_digit)
        {
            joined.push(' ');
        }
    }
    joined
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let keep_suffix = w.contains(|c: char| c.is_ascii_digit())
                || w.len() <= 3
                || w.ends_with("ss")
                || w.ends_with("us")
                || w.ends_with("is");
            if keep_suffix {
                w.to_string()
            } else {
                w.strip_suffix('s').unwrap_or(w).to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::search::{SearchHit, SearchPage, SearchUsage};
    use crate::retrieval::reconcile;

    fn page(query: &str, hits: &[(&str, &str)]) -> SearchPage {
        SearchPage {
            provider: "exa".into(),
            query: query.into(),
            hits: hits
                .iter()
                .map(|(url, title)| SearchHit {
                    url: (*url).into(),
                    title: Some((*title).into()),
                    ..Default::default()
                })
                .collect(),
            usage: SearchUsage::default(),
        }
    }

    #[test]
    fn dates_and_ranges_keep_their_years() {
        let found = terms("Sony WH-1000XM5, 2026-12-01, tested 2024-2025");
        for term in ["wh1000xm5", "2026", "2024", "2025"] {
            assert!(found.contains(term), "{term}");
        }
    }

    #[test]
    fn an_unmet_purpose_goes_first_only_when_the_result_matches_the_query() {
        let general = SearchQuery {
            query: "quiet dishwasher".into(),
            rationale: String::new(),
            purpose: QueryPurpose::General,
        };
        let counter = SearchQuery {
            query: "Bosch 800 dishwasher 2025 failures".into(),
            rationale: String::new(),
            purpose: QueryPurpose::Counterexample,
        };
        let pages = [
            page(
                &general.query,
                &[("https://a.test/", "Guide"), ("https://b.test/", "Top ten")],
            ),
            page(
                &counter.query,
                &[
                    ("https://old.test/", "Bosch 800 dishwasher failures in 2019"),
                    ("https://new.test/", "Bosch 800 dishwasher failure, 2025"),
                ],
            ),
        ];
        let queries = [&general, &counter].map(|planned| SentQuery {
            sent: &planned.query,
            planned,
        });
        let order = |met: &[QueryPurpose]| -> Vec<String> {
            let ranked = reconcile(&pages, &HashSet::new(), usize::MAX);
            rank_by_coverage(ranked, &queries, &met.iter().copied().collect())
                .into_iter()
                .map(|hit| hit.ranked.hit.url)
                .collect()
        };
        assert_eq!(order(&[])[0], "https://new.test/");
        // Once the lane has read a counterexample, plain rank decides again.
        assert_eq!(
            order(&[QueryPurpose::Counterexample]),
            [
                "https://a.test/",
                "https://old.test/",
                "https://b.test/",
                "https://new.test/"
            ]
        );
    }

    #[test]
    fn short_acronym_queries_and_model_suffixes_require_exact_positive_evidence() {
        assert!(!is_text_relevant("Garden tomato care guide", "AI GPU"));
        assert!(is_text_relevant("Benchmarking AI GPU memory", "AI GPU"));
        assert!(!is_text_relevant(
            "Sony A7 full-frame review",
            "Sony A7S review"
        ));
        assert!(is_text_relevant(
            "Sony A7S low-light review",
            "Sony A7S review"
        ));
        assert!(!is_text_relevant("Anything here", "a b"));
    }
}
