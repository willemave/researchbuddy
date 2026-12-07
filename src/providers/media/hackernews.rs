//! Hacker News search and discussion ingestion via the free Algolia HN API.

use std::collections::HashSet;
use std::time::Duration;

use scraper::Html;
use serde_json::Value;
use tracing::debug;
use url::Url;

use crate::config::Settings;
use crate::providers::media::CustomContent;
use crate::providers::search::{SearchHit, SearchPage, SearchUsage};

const HN_SEARCH_ENDPOINT: &str = "https://hn.algolia.com/api/v1/search";
const HN_ITEM_ENDPOINT: &str = "https://hn.algolia.com/api/v1/items";
const HN_COMMENT_LIMIT: usize = 20;
const HN_COMMENT_MAX_CHARS: usize = 600;

pub fn is_hn_url(raw_url: &str) -> bool {
    extract_hn_item_id(raw_url).is_some()
}

pub fn extract_hn_item_id(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "news.ycombinator.com" {
        return None;
    }
    if parsed.path().trim_end_matches('/') != "/item" {
        return None;
    }
    parsed.query_pairs().find_map(|(k, v)| {
        if k == "id" && !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
            Some(v.into_owned())
        } else {
            None
        }
    })
}

/// Search Hacker News stories via Algolia HN API and return `SearchPage`s for RRF reconciliation.
pub async fn search_hn_pages(
    queries: &[String],
    per_query_limit: usize,
    client: &reqwest::Client,
    settings: &Settings,
) -> Vec<SearchPage> {
    if !settings.hn_search_enabled || queries.is_empty() || per_query_limit == 0 {
        return Vec::new();
    }

    let limit = per_query_limit.clamp(1, 20);
    let mut cleaned: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in queries {
        if let Some(q) = sanitize_hn_query(raw) {
            if seen.insert(q.to_ascii_lowercase()) {
                cleaned.push(q);
            }
        }
    }

    let mut pages = Vec::new();
    for query in cleaned {
        let Ok(mut url) = Url::parse(HN_SEARCH_ENDPOINT) else {
            continue;
        };
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("query", &query);
            pairs.append_pair("tags", "story");
            pairs.append_pair("hitsPerPage", &limit.to_string());
        }
        let resp = match client
            .get(url.as_str())
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                debug!("HN Algolia search failed with HTTP {}", r.status());
                continue;
            }
            Err(err) => {
                debug!("HN Algolia search error: {err}");
                continue;
            }
        };
        if let Ok(payload) = resp.json::<Value>().await {
            let page = parse_hn_search_json(&query, &payload, limit);
            if !page.hits.is_empty() {
                pages.push(page);
            }
        }
    }
    pages
}

/// Fetch a Hacker News story and its top nested discussion comments via Algolia HN items API.
pub async fn fetch_hn_content(raw_url: &str, client: &reqwest::Client) -> Option<CustomContent> {
    let item_id = extract_hn_item_id(raw_url)?;
    let api_url = format!("{HN_ITEM_ENDPOINT}/{item_id}");
    let resp = client
        .get(&api_url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let payload: Value = resp.json().await.ok()?;
    let markdown = parse_hn_item_json(raw_url, &payload)?;
    Some(CustomContent {
        html: format!("<pre>{markdown}</pre>"),
        markdown,
        source: "hackernews",
        usage: None,
        model_name: None,
    })
}

pub fn sanitize_hn_query(raw: &str) -> Option<String> {
    let primary: Vec<&str> = raw
        .split_whitespace()
        .take_while(|tok| !tok.eq_ignore_ascii_case("OR"))
        .collect();
    const NOISE: &[&str] = &[
        "hacker",
        "news",
        "hn",
        "ycombinator",
        "reddit",
        "forum",
        "discussion",
        "blog",
    ];
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    for tok in primary {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';'));
        let lower = cleaned.to_ascii_lowercase();
        if cleaned.is_empty() || lower.starts_with("site:") || NOISE.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower) {
            kept.push(cleaned.to_string());
            if kept.len() >= 6 {
                break;
            }
        }
    }
    (!kept.is_empty()).then(|| kept.join(" "))
}

pub fn parse_hn_search_json(query: &str, payload: &Value, requested: usize) -> SearchPage {
    let mut hits = Vec::new();
    if let Some(items) = payload.get("hits").and_then(Value::as_array) {
        for item in items {
            let Some(id) = item
                .get("objectID")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            else {
                continue;
            };
            let num_comments = item
                .get("num_comments")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let points = item.get("points").and_then(Value::as_u64).unwrap_or(0);
            if num_comments < 2 && points < 10 {
                continue;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let published_date = item
                .get("created_at")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let story_url = item
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut snippet = format!("Hacker News: {points} points, {num_comments} comments");
            if let Some(u) = story_url {
                snippet.push_str(&format!(" — {u}"));
            }
            hits.push(SearchHit {
                url: format!("https://news.ycombinator.com/item?id={id}"),
                title,
                rank: Some(hits.len() + 1),
                snippet: Some(snippet),
                markdown: None,
                html: None,
                published_date,
            });
        }
    }
    let returned_results = hits.len();
    SearchPage {
        provider: "hackernews".to_string(),
        query: query.to_string(),
        hits,
        usage: SearchUsage {
            requested_results: requested,
            returned_results,
            reported_usd: Some(0.0),
            estimated_usd: Some(0.0),
            reported_credits: None,
            estimated_credits: None,
        },
    }
}

pub fn parse_hn_item_json(raw_url: &str, payload: &Value) -> Option<String> {
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Hacker News Discussion");
    let points = payload.get("points").and_then(Value::as_i64).unwrap_or(0);
    let author = payload
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let created = payload
        .get("created_at")
        .and_then(Value::as_str)
        .unwrap_or("");
    let story_url = payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let story_text = payload
        .get("text")
        .and_then(Value::as_str)
        .map(strip_hn_html)
        .filter(|s| !s.is_empty());

    let mut lines = vec![
        format!("# {title}"),
        format!("URL: {raw_url}"),
        format!("Author: {author} | Points: {points} | Created: {created}"),
    ];
    if let Some(linked) = story_url {
        lines.push(format!("Linked URL: {linked}"));
    }
    lines.push(String::new());
    if let Some(body) = story_text {
        lines.push(body);
        lines.push(String::new());
    }
    lines.push("## Top Comments".to_string());

    let mut remaining = HN_COMMENT_LIMIT;
    if let Some(children) = payload.get("children").and_then(Value::as_array) {
        collect_hn_comments(children, 0, &mut remaining, &mut lines);
    }
    Some(lines.join("\n").trim().to_string())
}

fn collect_hn_comments(
    children: &[Value],
    depth: usize,
    remaining: &mut usize,
    lines: &mut Vec<String>,
) {
    if depth > 2 || *remaining == 0 {
        return;
    }
    for child in children {
        if *remaining == 0 {
            break;
        }
        let Some(raw_html) = child.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = strip_hn_html(raw_html);
        if text.is_empty() {
            continue;
        }
        let author = child
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let clipped: String = text.chars().take(HN_COMMENT_MAX_CHARS).collect();
        let indent = "  ".repeat(depth);
        lines.push(format!("{indent}- **{author}**: {clipped}"));
        *remaining -= 1;

        if let Some(nested) = child.get("children").and_then(Value::as_array) {
            collect_hn_comments(nested, depth + 1, remaining, lines);
        }
    }
}

fn strip_hn_html(raw_html: &str) -> String {
    let frag = Html::parse_fragment(raw_html);
    frag.root_element()
        .text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_hn_item_id_strictly() {
        assert_eq!(
            extract_hn_item_id("https://news.ycombinator.com/item?id=42000123").as_deref(),
            Some("42000123")
        );
        assert_eq!(extract_hn_item_id("https://example.com/item?id=123"), None);
    }

    #[test]
    fn parses_hn_search_and_item_tree() {
        let search = json!({
            "hits": [
                {
                    "objectID": "42000123",
                    "title": "Show HN: Rust SQLite vector index",
                    "url": "https://github.com/example/sqlite-vec",
                    "points": 210,
                    "num_comments": 64,
                    "created_at": "2026-05-01T12:00:00Z"
                },
                {
                    "objectID": "999",
                    "title": "Zero traction post",
                    "points": 1,
                    "num_comments": 0
                }
            ]
        });
        let page = parse_hn_search_json("rust sqlite vector", &search, 5);
        assert_eq!(page.provider, "hackernews");
        assert_eq!(page.hits.len(), 1);
        assert_eq!(
            page.hits[0].url,
            "https://news.ycombinator.com/item?id=42000123"
        );

        let item = json!({
            "title": "Show HN: Rust SQLite vector index",
            "author": "alice",
            "points": 210,
            "created_at": "2026-05-01T12:00:00Z",
            "url": "https://github.com/example/sqlite-vec",
            "children": [
                {
                    "author": "bob",
                    "text": "<p>Benchmarks look solid &amp; fast.</p>",
                    "children": [
                        {"author": "carol", "text": "<p>Agreed on latency.</p>", "children": []}
                    ]
                }
            ]
        });
        let md =
            parse_hn_item_json("https://news.ycombinator.com/item?id=42000123", &item).unwrap();
        assert!(md.contains("Benchmarks look solid & fast."));
        assert!(md.contains("  - **carol**: Agreed on latency."));
    }
}
