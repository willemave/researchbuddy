//! Reddit thread and subreddit ingestion via public Reddit JSON endpoints.

use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::config::Settings;
use crate::providers::media::CustomContent;

const REDDIT_DOMAINS: &[&str] = &["reddit.com", "www.reddit.com", "old.reddit.com"];

pub fn is_reddit_url(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|host| REDDIT_DOMAINS.contains(&host.as_str()))
}

pub async fn fetch_reddit_content(
    raw_url: &str,
    client: &reqwest::Client,
    settings: &Settings,
) -> Option<CustomContent> {
    if !is_reddit_url(raw_url) {
        return None;
    }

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

    let html = format!("<pre>{markdown}</pre>");
    Some(CustomContent {
        html,
        markdown,
        source: "reddit",
        usage: None,
        model_name: None,
    })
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
