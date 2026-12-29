//! Reddit search and thread ingestion via OAuth API, `reddit-cli`, or public JSON fallback.

use std::collections::HashSet;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use serde_json::Value;
use tokio::process::Command;
use tracing::debug;
use url::Url;

use crate::config::Settings;
use crate::providers::media::CustomContent;
use crate::providers::search::{SearchAttempt, SearchHit, SearchPage, SearchUsage};

const REDDIT_DOMAINS: &[&str] = &["reddit.com", "www.reddit.com", "old.reddit.com"];
const REDDIT_CLI_TIMEOUT_SECS: u64 = 25;

pub fn is_reddit_url(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|host| REDDIT_DOMAINS.contains(&host.as_str()))
}

pub fn has_reddit_oauth(settings: &Settings) -> bool {
    settings
        .reddit_client_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        && settings
            .reddit_client_secret
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

pub fn reddit_search_available(settings: &Settings) -> bool {
    if !settings.reddit_search_enabled {
        return false;
    }
    has_reddit_oauth(settings) || which::which("reddit-cli").is_ok()
}

/// Search Reddit across up to `queries` and return `SearchPage`s ready for `retrieval::reconcile`.
pub async fn search_reddit_pages(
    queries: &[String],
    per_query_limit: usize,
    client: &reqwest::Client,
    settings: &Settings,
) -> Vec<SearchAttempt> {
    if !settings.reddit_search_enabled || queries.is_empty() || per_query_limit == 0 {
        return Vec::new();
    }

    let limit = per_query_limit.clamp(1, 25);
    let mut cleaned_queries: Vec<(String, Option<String>)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for raw in queries {
        if let Some((q, sub)) = sanitize_reddit_query(raw) {
            let key = format!(
                "{}|{}",
                sub.as_deref().unwrap_or("").to_ascii_lowercase(),
                q.to_ascii_lowercase()
            );
            if seen_keys.insert(key) {
                cleaned_queries.push((q, sub));
            }
        }
    }
    if cleaned_queries.is_empty() {
        return Vec::new();
    }

    let oauth_token = if has_reddit_oauth(settings) {
        fetch_oauth_token(client, settings).await
    } else {
        None
    };
    let cli_bin = which::which("reddit-cli").ok();

    let mut attempts = Vec::new();
    for (query, sub) in cleaned_queries {
        let started = Instant::now();
        let mut page = None;
        if let Some(ref token) = oauth_token {
            page = search_via_oauth(client, token, &query, sub.as_deref(), limit, settings).await;
        }
        if page.is_none() {
            if let Some(ref bin) = cli_bin {
                page = search_via_cli(bin, &query, sub.as_deref(), limit).await;
            }
        }
        attempts.push(SearchAttempt {
            provider: "reddit",
            result: page.ok_or_else(|| anyhow!("Reddit OAuth and reddit-cli searches failed")),
            query,
            latency_ms: started.elapsed().as_millis() as u64,
        });
    }
    attempts
}

pub async fn fetch_reddit_content(
    raw_url: &str,
    client: &reqwest::Client,
    settings: &Settings,
) -> Option<CustomContent> {
    if !is_reddit_url(raw_url) {
        return None;
    }

    // 1. Authenticated OAuth JSON when configured.
    if has_reddit_oauth(settings) {
        if let Some(token) = fetch_oauth_token(client, settings).await {
            if let Some(md) = fetch_via_oauth(raw_url, client, &token, settings).await {
                return Some(CustomContent {
                    html: format!("<pre>{md}</pre>"),
                    markdown: md,
                    source: "reddit",
                    usage: None,
                    model_name: None,
                });
            }
        }
    }

    // 2. Local `reddit-cli` for thread URLs (uses configured Reddit OAuth app).
    if is_reddit_thread_url(raw_url) {
        if let Ok(bin) = which::which("reddit-cli") {
            if let Some(md) = fetch_thread_via_cli(&bin, raw_url, settings).await {
                return Some(CustomContent {
                    html: format!("<pre>{md}</pre>"),
                    markdown: md,
                    source: "reddit",
                    usage: None,
                    model_name: None,
                });
            }
        }
    }

    // 3. Public Reddit JSON fallback.
    let json_url = build_reddit_json_url(raw_url)?;
    let resp = client
        .get(&json_url)
        .timeout(Duration::from_secs(20))
        .header(reqwest::header::USER_AGENT, &settings.reddit_user_agent)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let payload: Value = resp.json().await.ok()?;

    let markdown = if payload.is_array() {
        parse_submission_json(raw_url, &payload, settings)?
    } else if payload.is_object() {
        parse_subreddit_json(raw_url, &payload, settings)?
    } else {
        return None;
    };

    Some(CustomContent {
        html: format!("<pre>{markdown}</pre>"),
        markdown,
        source: "reddit",
        usage: None,
        model_name: None,
    })
}

async fn fetch_oauth_token(client: &reqwest::Client, settings: &Settings) -> Option<String> {
    let client_id = settings.reddit_client_id.as_deref()?.trim();
    let client_secret = settings.reddit_client_secret.as_deref()?.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return None;
    }
    let resp = client
        .post("https://www.reddit.com/api/v1/access_token")
        .timeout(Duration::from_secs(15))
        .header(reqwest::header::USER_AGENT, &settings.reddit_user_agent)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .basic_auth(client_id, Some(client_secret))
        .body("grant_type=client_credentials")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    body.get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

async fn search_via_oauth(
    client: &reqwest::Client,
    token: &str,
    query: &str,
    subreddit: Option<&str>,
    limit: usize,
    settings: &Settings,
) -> Option<SearchPage> {
    let base = match subreddit {
        Some(sub) => format!("https://oauth.reddit.com/r/{sub}/search.json"),
        None => "https://oauth.reddit.com/search.json".to_string(),
    };
    let mut url = Url::parse(&base).ok()?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", query);
        pairs.append_pair("sort", "relevance");
        pairs.append_pair("t", "all");
        pairs.append_pair("limit", &limit.to_string());
        pairs.append_pair("raw_json", "1");
        if subreddit.is_some() {
            pairs.append_pair("restrict_sr", "1");
        }
    }
    let resp = client
        .get(url.as_str())
        .timeout(Duration::from_secs(20))
        .header(reqwest::header::USER_AGENT, &settings.reddit_user_agent)
        .bearer_auth(token)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        debug!("Reddit OAuth search failed with HTTP {}", resp.status());
        return None;
    }
    let payload: Value = resp.json().await.ok()?;
    Some(parse_reddit_oauth_search_json(
        query, subreddit, &payload, limit,
    ))
}

async fn fetch_via_oauth(
    raw_url: &str,
    client: &reqwest::Client,
    token: &str,
    settings: &Settings,
) -> Option<String> {
    let mut parsed = Url::parse(raw_url).ok()?;
    let path = parsed.path().trim_end_matches('/').to_string();
    let json_path = if path.ends_with(".json") {
        path
    } else {
        format!("{path}.json")
    };
    parsed.set_host(Some("oauth.reddit.com")).ok()?;
    parsed.set_path(&json_path);
    parsed.set_query(Some("raw_json=1&sort=top"));

    let resp = client
        .get(parsed.as_str())
        .timeout(Duration::from_secs(20))
        .header(reqwest::header::USER_AGENT, &settings.reddit_user_agent)
        .bearer_auth(token)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let payload: Value = resp.json().await.ok()?;
    if payload.is_array() {
        parse_submission_json(raw_url, &payload, settings)
    } else if payload.is_object() {
        parse_subreddit_json(raw_url, &payload, settings)
    } else {
        None
    }
}

async fn search_via_cli(
    bin: &std::path::Path,
    query: &str,
    subreddit: Option<&str>,
    limit: usize,
) -> Option<SearchPage> {
    let mut args = vec![
        "search".to_string(),
        query.to_string(),
        "--sort".to_string(),
        "relevance".to_string(),
        "--time".to_string(),
        "all".to_string(),
        "--max".to_string(),
        limit.to_string(),
        "--json".to_string(),
    ];
    if let Some(sub) = subreddit {
        args.push("--sub".to_string());
        args.push(sub.to_string());
    }
    let output = tokio::time::timeout(
        Duration::from_secs(REDDIT_CLI_TIMEOUT_SECS),
        Command::new(bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let payload: Value = serde_json::from_slice(&output.stdout).ok()?;
    Some(parse_reddit_cli_search_json(
        query, subreddit, &payload, limit,
    ))
}

async fn fetch_thread_via_cli(
    bin: &std::path::Path,
    raw_url: &str,
    settings: &Settings,
) -> Option<String> {
    let limit = settings.reddit_comment_limit.clamp(5, 50);
    let output = tokio::time::timeout(
        Duration::from_secs(REDDIT_CLI_TIMEOUT_SECS),
        Command::new(bin)
            .args([
                "thread",
                raw_url,
                "--comments",
                &limit.to_string(),
                "--depth",
                "2",
                "--json",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let payload: Value = serde_json::from_slice(&output.stdout).ok()?;
    parse_reddit_cli_thread_json(raw_url, &payload, settings)
}

/// Sanitize a planner query for Reddit's Lucene search parser.
///
/// Extracts `r/<subreddit>` or `site:reddit.com/r/<subreddit>` when present, drops ungrouped
/// `OR` clauses that break Reddit search precedence, and trims generic forum boilerplate.
pub fn sanitize_reddit_query(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut subreddit: Option<String> = None;
    for token in trimmed.split_whitespace() {
        let stripped =
            token.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';'));
        let lower = stripped.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("site:reddit.com/r/") {
            let sub = rest.split('/').next().unwrap_or("").trim();
            if is_valid_subreddit(sub) {
                subreddit = Some(
                    stripped["site:reddit.com/r/".len()..]
                        .split('/')
                        .next()
                        .unwrap_or(sub)
                        .to_string(),
                );
            }
        } else if let Some(rest) = lower.strip_prefix("site:www.reddit.com/r/") {
            let sub = rest.split('/').next().unwrap_or("").trim();
            if is_valid_subreddit(sub) {
                subreddit = Some(
                    stripped["site:www.reddit.com/r/".len()..]
                        .split('/')
                        .next()
                        .unwrap_or(sub)
                        .to_string(),
                );
            }
        } else if let Some(rest) = stripped
            .strip_prefix("r/")
            .or_else(|| stripped.strip_prefix("/r/"))
        {
            let sub = rest.split('/').next().unwrap_or("").trim();
            if is_valid_subreddit(sub) && subreddit.is_none() {
                subreddit = Some(sub.to_string());
            }
        }
    }

    // Split on uppercase/standalone ` OR ` and take the primary clause so Reddit's
    // ungrouped OR precedence does not match unrelated global posts.
    let primary_clause = split_or_primary(trimmed);

    const NOISE: &[&str] = &[
        "reddit",
        "subreddit",
        "forum",
        "forums",
        "discussion",
        "discussions",
        "blog",
        "blogs",
        "and",
        "or",
        "the",
        "for",
        "in",
        "of",
        "to",
        "near",
    ];

    let sub_lower = subreddit.as_deref().map(str::to_ascii_lowercase);
    let mut kept: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw_tok in primary_clause.split_whitespace() {
        let cleaned = raw_tok
            .trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';' | ':' | '?'));
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if lower.starts_with("site:") || lower.starts_with("r/") || lower.starts_with("/r/") {
            continue;
        }
        if NOISE.contains(&lower.as_str()) {
            continue;
        }
        if sub_lower.as_deref() == Some(lower.as_str()) {
            continue;
        }
        if sub_lower.is_some() && lower == "county" {
            continue;
        }
        if seen.insert(lower) {
            kept.push(cleaned.to_string());
            if kept.len() >= 6 {
                break;
            }
        }
    }

    if kept.is_empty() {
        return None;
    }
    Some((kept.join(" "), subreddit))
}

fn split_or_primary(input: &str) -> String {
    let mut words = Vec::new();
    for tok in input.split_whitespace() {
        if tok.eq_ignore_ascii_case("OR") && !words.is_empty() {
            break;
        }
        words.push(tok);
    }
    words.join(" ")
}

fn is_valid_subreddit(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_reddit_thread_url(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .is_some_and(|u| u.path().contains("/comments/"))
}

pub fn parse_reddit_cli_search_json(
    query: &str,
    subreddit: Option<&str>,
    payload: &Value,
    requested: usize,
) -> SearchPage {
    let mut hits = Vec::new();
    if let Some(items) = payload.as_array() {
        for item in items {
            let Some(url) = item
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| is_reddit_url(u))
            else {
                continue;
            };
            let comments = item
                .get("num_comments")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let selftext = item
                .get("selftext")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if comments == 0 && selftext.is_empty() {
                continue;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let sub = item.get("subreddit").and_then(Value::as_str).unwrap_or("");
            let published_date = item
                .get("created_utc")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let snippet = build_reddit_snippet(sub, comments, selftext);
            hits.push(SearchHit {
                url: url.to_string(),
                title,
                rank: Some(hits.len() + 1),
                snippet,
                markdown: None,
                html: None,
                author: None,
                published_date,
            });
        }
    }

    let label = match subreddit {
        Some(sub) => format!("r/{sub}: {query}"),
        None => query.to_string(),
    };
    let returned_results = hits.len();
    SearchPage {
        provider: "reddit".to_string(),
        query: label,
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

pub fn parse_reddit_oauth_search_json(
    query: &str,
    subreddit: Option<&str>,
    payload: &Value,
    requested: usize,
) -> SearchPage {
    let mut hits = Vec::new();
    if let Some(children) = payload.pointer("/data/children").and_then(Value::as_array) {
        for child in children {
            let Some(data) = child.get("data") else {
                continue;
            };
            let Some(permalink) = data
                .get("permalink")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
            else {
                continue;
            };
            let comments = data
                .get("num_comments")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let selftext = data
                .get("selftext")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if comments == 0 && selftext.is_empty() {
                continue;
            }
            let url = format!("https://www.reddit.com{permalink}");
            let title = data
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let sub = data.get("subreddit").and_then(Value::as_str).unwrap_or("");
            let snippet = build_reddit_snippet(sub, comments, selftext);
            hits.push(SearchHit {
                url,
                title,
                rank: Some(hits.len() + 1),
                snippet,
                markdown: None,
                html: None,
                author: None,
                published_date: None,
            });
        }
    }

    let label = match subreddit {
        Some(sub) => format!("r/{sub}: {query}"),
        None => query.to_string(),
    };
    let returned_results = hits.len();
    SearchPage {
        provider: "reddit".to_string(),
        query: label,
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

fn build_reddit_snippet(subreddit: &str, comments: u64, selftext: &str) -> Option<String> {
    let mut parts = Vec::new();
    if !subreddit.is_empty() {
        parts.push(format!("r/{subreddit}"));
    }
    parts.push(format!("{comments} comments"));
    if !selftext.is_empty() {
        let excerpt: String = selftext.chars().take(280).collect();
        parts.push(excerpt);
    }
    Some(parts.join(" — "))
}

pub fn parse_reddit_cli_thread_json(
    raw_url: &str,
    payload: &Value,
    settings: &Settings,
) -> Option<String> {
    let post = payload.get("post")?;
    let title = post
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Reddit Thread");
    let subreddit = post.get("subreddit").and_then(Value::as_str).unwrap_or("");
    let score = post
        .get("score")
        .and_then(Value::as_i64)
        .map(|s| s.to_string())
        .unwrap_or_else(|| "0".to_string());
    let created = post
        .get("created_utc")
        .and_then(Value::as_str)
        .unwrap_or("");
    let selftext = post
        .get("selftext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut lines = vec![format!("# {title}"), format!("URL: {raw_url}")];
    if !subreddit.is_empty() {
        let mut meta = format!("Subreddit: r/{subreddit} | Score: {score}");
        if !created.is_empty() {
            meta.push_str(&format!(" | Posted: {created}"));
        }
        lines.push(meta);
    }
    lines.push(String::new());
    if let Some(body) = selftext {
        lines.push(body.to_string());
        lines.push(String::new());
    }
    lines.push("## Top Comments".to_string());

    if let Some(comments) = payload.get("comments").and_then(Value::as_array) {
        let mut count = 0;
        for c in comments {
            if count >= settings.reddit_comment_limit {
                break;
            }
            let Some(body) = c
                .get("body")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let author = c.get("author").and_then(Value::as_str).unwrap_or("unknown");
            let c_score = c
                .get("score")
                .and_then(Value::as_i64)
                .map(|s| s.to_string())
                .unwrap_or_else(|| "n/a".to_string());
            let depth = c.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize;
            let indent = "  ".repeat(depth.min(3));
            let clipped: String = if settings.reddit_comment_max_chars > 0 {
                body.chars()
                    .take(settings.reddit_comment_max_chars)
                    .collect()
            } else {
                body.to_string()
            };
            lines.push(format!(
                "{indent}- **{author}** (score: {c_score}): {clipped}"
            ));
            count += 1;
        }
    }

    Some(lines.join("\n").trim().to_string())
}

fn build_reddit_json_url(raw_url: &str) -> Option<String> {
    let mut parsed = Url::parse(raw_url).ok()?;
    let path = parsed.path().trim_end_matches('/').to_string();
    let new_path = if path.ends_with(".json") {
        path
    } else {
        format!("{path}.json")
    };
    parsed.set_path(&new_path);
    parsed.set_query(Some("raw_json=1&sort=top"));
    Some(parsed.to_string())
}

fn parse_submission_json(url: &str, payload: &Value, settings: &Settings) -> Option<String> {
    let arr = payload.as_array()?;
    let post = arr.first()?.pointer("/data/children/0/data")?;
    let title = post
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Reddit Thread");
    let selftext = post
        .get("selftext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut lines = vec![format!("# {title}"), format!("URL: {url}"), String::new()];
    if let Some(body) = selftext {
        lines.push(body.to_string());
        lines.push(String::new());
    }
    lines.push("## Top Comments".to_string());

    if let Some(children) = arr
        .get(1)
        .and_then(|v| v.pointer("/data/children"))
        .and_then(Value::as_array)
    {
        let mut count = 0;
        for child in children {
            if count >= settings.reddit_comment_limit {
                break;
            }
            let Some(data) = child.get("data") else {
                continue;
            };
            let Some(body) = data
                .get("body")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let author = data
                .get("author")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let score = data
                .get("score")
                .and_then(Value::as_i64)
                .map(|s| s.to_string())
                .unwrap_or_else(|| "n/a".to_string());
            let clipped: String = if settings.reddit_comment_max_chars > 0 {
                body.chars()
                    .take(settings.reddit_comment_max_chars)
                    .collect()
            } else {
                body.to_string()
            };
            lines.push(format!("- **{author}** (score: {score}): {clipped}"));
            count += 1;
        }
    }

    Some(lines.join("\n").trim().to_string())
}

fn parse_subreddit_json(url: &str, payload: &Value, settings: &Settings) -> Option<String> {
    let children = payload.pointer("/data/children")?.as_array()?;
    if children.is_empty() {
        return None;
    }
    let subreddit_name = extract_subreddit_name(url).unwrap_or_else(|| "reddit".to_string());
    let mut lines = vec![
        format!("# r/{subreddit_name}"),
        format!("URL: {url}"),
        String::new(),
        "## Top Posts".to_string(),
    ];

    for child in children.iter().take(settings.reddit_post_limit) {
        let Some(data) = child.get("data") else {
            continue;
        };
        let title = data
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled");
        let permalink = data.get("permalink").and_then(Value::as_str).unwrap_or("");
        let post_url = format!("https://www.reddit.com{permalink}");
        let score = data
            .get("score")
            .and_then(Value::as_i64)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "n/a".to_string());
        let comments = data
            .get("num_comments")
            .and_then(Value::as_i64)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "n/a".to_string());
        lines.push(format!(
            "- **{title}** (score: {score}, comments: {comments}) {post_url}"
        ));
        if let Some(selftext) = data
            .get("selftext")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clipped: String = if settings.reddit_comment_max_chars > 0 {
                selftext
                    .chars()
                    .take(settings.reddit_comment_max_chars)
                    .collect()
            } else {
                selftext.to_string()
            };
            lines.push(format!("  {clipped}"));
        }
    }

    Some(lines.join("\n").trim().to_string())
}

fn extract_subreddit_name(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let parts: Vec<&str> = parsed.path().split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 && parts[0] == "r" {
        return Some(parts[1].to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn sanitize_reddit_query_extracts_subreddit_and_drops_or_noise() {
        let (q, sub) =
            sanitize_reddit_query("site:reddit.com/r/Marin optometrist OR ophthalmologist")
                .unwrap();
        assert_eq!(sub.as_deref(), Some("Marin"));
        assert_eq!(q, "optometrist");

        let (q2, sub2) =
            sanitize_reddit_query("Marin County optometrist recommendations reddit forum").unwrap();
        assert_eq!(sub2, None);
        assert_eq!(q2, "Marin County optometrist recommendations");
    }

    #[test]
    fn parses_reddit_cli_search_and_thread_json() {
        let search_json = json!([
            {
                "id": "1az1bhi",
                "subreddit": "Marin",
                "title": "Optometry recommendations in San Rafael?",
                "url": "https://www.reddit.com/r/Marin/comments/1az1bhi/optometry_recommendations_in_san_rafael/",
                "num_comments": 7,
                "selftext": ""
            },
            {
                "id": "empty1",
                "subreddit": "Marin",
                "title": "No comments spam",
                "url": "https://www.reddit.com/r/Marin/comments/empty1/spam/",
                "num_comments": 0,
                "selftext": ""
            }
        ]);
        let page = parse_reddit_cli_search_json("optometrist", Some("Marin"), &search_json, 5);
        assert_eq!(page.provider, "reddit");
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.hits[0].rank, Some(1));

        let thread_json = json!({
            "post": {
                "title": "Optometry recommendations in San Rafael?",
                "subreddit": "Marin",
                "score": 2,
                "created_utc": "2024-02-24 18:18",
                "selftext": "Looking for an optometrist."
            },
            "comments": [
                {"author": "steelybean", "body": "Marin Optometric at 4th and Grand.", "depth": 0, "score": 7},
                {"author": "otishank", "body": "Same.", "depth": 1, "score": 2}
            ]
        });
        let settings = Settings::from_env_map(&HashMap::new());
        let md = parse_reddit_cli_thread_json(
            "https://www.reddit.com/r/Marin/comments/1az1bhi/optometry_recommendations_in_san_rafael/",
            &thread_json,
            &settings,
        )
        .unwrap();
        assert!(md.contains("Subreddit: r/Marin"));
        assert!(md.contains("Marin Optometric at 4th and Grand."));
        assert!(md.contains("  - **otishank**"));
    }
}
