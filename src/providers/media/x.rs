//! X (Twitter) search through the paid v2 API. Every request is checked against a hard cap on
//! posts and users first, because X bills for each one it returns.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tracing::info;
use url::Url;

use crate::domain::{XLaneSize, XQuery};
use crate::providers::search::{SearchAttempt, SearchPage, SearchUsage};
use crate::text::clip_chars;

const API: &str = "https://api.x.com/2";
pub const USD_PER_POST: f64 = 0.005;
pub const USD_PER_USER: f64 = 0.010;
const POST_FIELDS: &str = "created_at,author_id,conversation_id,public_metrics,note_tweet";
const MAX_POSTS_PER_AUTHOR: usize = 2;
const MIN_REPLIES_FOR_THREAD: u64 = 3;
/// X accepts 512 characters, and the filters need some of them.
const MAX_QUERY_CHARS: usize = 300;
const RECENT_SEARCH_DAYS: i64 = 7;
/// Without a start, archive search covers only the last 30 days. This is X's first day.
const ARCHIVE_START: &str = "2006-03-21T00:00:00Z";
/// X allows one archive search per second.
const ARCHIVE_INTERVAL: Duration = Duration::from_millis(1_100);

/// What one run may request. X serves at least 10 posts per search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XPlan {
    pub queries: usize,
    pub posts_per_query: usize,
    pub authors: usize,
    pub threads: usize,
    pub replies_per_thread: usize,
}

impl XPlan {
    pub const SMALL: Self = Self {
        queries: 2,
        posts_per_query: 10,
        authors: 5,
        threads: 0,
        replies_per_thread: 0,
    };
    const MEDIUM: Self = Self {
        queries: 4,
        posts_per_query: 15,
        authors: 10,
        ..Self::SMALL
    };
    const LARGE: Self = Self {
        queries: 6,
        posts_per_query: 20,
        authors: 20,
        threads: 2,
        replies_per_thread: 20,
    };

    /// `None` when the lane is off.
    pub fn for_size(size: XLaneSize) -> Option<Self> {
        match size {
            XLaneSize::Off => None,
            XLaneSize::Small => Some(Self::SMALL),
            XLaneSize::Medium => Some(Self::MEDIUM),
            XLaneSize::Large => Some(Self::LARGE),
        }
    }

    fn max_posts(&self) -> usize {
        self.queries * self.posts_per_query + self.threads * self.replies_per_thread
    }

    pub fn max_usd(&self) -> f64 {
        self.max_posts() as f64 * USD_PER_POST + self.authors as f64 * USD_PER_USER
    }
}

/// What is left of the cap. Amounts are taken before a request and never returned, because a
/// request whose answer was lost may still be billed.
struct Allowance {
    posts: usize,
    users: usize,
}

impl Allowance {
    fn take_posts(&mut self, wanted: usize) -> bool {
        let allowed = wanted <= self.posts;
        self.posts -= if allowed { wanted } else { 0 };
        allowed
    }

    fn take_users(&mut self, wanted: usize) -> bool {
        let allowed = wanted <= self.users;
        self.users -= if allowed { wanted } else { 0 };
        allowed
    }
}

#[derive(Debug, Clone)]
struct Post {
    id: String,
    author_id: String,
    conversation_id: String,
    text: String,
    created_at: Option<String>,
    likes: u64,
    reposts: u64,
    replies: u64,
    query: String,
    /// Position in X's relevance order.
    rank: usize,
}

impl Post {
    fn parse(item: &Value, query: &str, rank: usize) -> Option<Self> {
        let string = |value: &Value| value.as_str().map(str::to_owned);
        let count = |field: &str| item["public_metrics"][field].as_u64().unwrap_or(0);
        Some(Self {
            id: string(&item["id"])?,
            author_id: string(&item["author_id"])?,
            conversation_id: string(&item["conversation_id"]).unwrap_or_default(),
            // Long posts carry their full text separately.
            text: string(&item["note_tweet"]["text"]).or_else(|| string(&item["text"]))?,
            created_at: string(&item["created_at"]),
            likes: count("like_count"),
            reposts: count("retweet_count") + count("quote_count"),
            replies: count("reply_count"),
            query: query.to_string(),
            rank,
        })
    }

    /// Engagement on a log scale, so one viral post does not bury the relevant ones.
    fn score(&self) -> f64 {
        let engagement = self.likes + 2 * self.reposts + 2 * self.replies;
        ((1 + engagement) as f64).ln() - 0.2 * self.rank as f64
    }
}

struct Author {
    username: String,
    name: String,
    bio: String,
    followers: u64,
    /// X verifies the account as a government or business organisation.
    official: bool,
}

/// One kept post, ready to store as a source page.
#[derive(Debug, Clone)]
pub struct XSource {
    pub url: String,
    pub title: String,
    pub markdown: String,
    pub published_date: Option<String>,
    pub query: String,
}

pub struct XSearchAttempt {
    pub attempt: SearchAttempt,
    /// Usage for a failed attempt (`Some(0.0)` for unbilled 4xx, `None` for 5xx/lost responses).
    pub failed_usage: Option<SearchUsage>,
}

pub struct XResults {
    pub attempts: Vec<XSearchAttempt>,
    pub author_lookup: Option<SearchUsage>,
    pub sources: Vec<XSource>,
}

struct XError {
    status: Option<u16>,
    message: String,
}

impl XError {
    /// X refused the request for a reason that holds for every later request too:
    /// a bad token, no credit, no access or the rate limit.
    fn is_final(&self) -> bool {
        matches!(self.status, Some(401 | 402 | 403 | 429))
    }

    /// Archive search is unavailable on this plan, so fall back to recent search.
    fn is_archive_refusal(&self) -> bool {
        matches!(self.status, Some(403 | 404))
    }

    /// Client-side refusal before X returned billable items (4xx).
    fn is_unbilled_client_error(&self) -> bool {
        matches!(self.status, Some(400..=499))
    }
}

pub struct XClient {
    http: reqwest::Client,
    token: String,
    base_url: String,
}

impl XClient {
    pub fn new(http: reqwest::Client, token: String) -> Self {
        Self {
            http,
            token,
            base_url: API.to_string(),
        }
    }

    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    async fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value, XError> {
        let lost = |err: reqwest::Error| XError {
            status: None,
            message: err.to_string(),
        };
        let url =
            Url::parse_with_params(&format!("{}{path}", self.base_url), params).map_err(|err| {
                XError {
                    status: None,
                    message: err.to_string(),
                }
            })?;
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(lost)?;
        let status = response.status();
        let body = response.text().await.map_err(lost)?;
        if !status.is_success() {
            return Err(XError {
                status: Some(status.as_u16()),
                message: format!("HTTP {}: {}", status.as_u16(), clip_chars(&body, 200)),
            });
        }
        serde_json::from_str(&body).map_err(|err| XError {
            status: None,
            message: format!("unreadable response: {err}"),
        })
    }

    async fn search(
        &self,
        query: &str,
        max: usize,
        archive: bool,
    ) -> Result<(Vec<Post>, usize), XError> {
        let max_results = max.to_string();
        // No `expansions=author_id`: X bills every author it returns. Authors of the posts that
        // are kept are looked up once at the end.
        let mut params = vec![
            ("query", query),
            ("max_results", max_results.as_str()),
            ("sort_order", "relevancy"),
            ("tweet.fields", POST_FIELDS),
        ];
        let path = if archive { "all" } else { "recent" };
        if archive {
            params.push(("start_time", ARCHIVE_START));
        }
        let body = self.get(&format!("/tweets/search/{path}"), &params).await?;
        let items = body["data"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let raw_count = items.len();
        let posts = items
            .iter()
            .enumerate()
            .filter_map(|(rank, item)| Post::parse(item, query, rank))
            .collect();
        Ok((posts, raw_count))
    }

    async fn authors(&self, ids: &[&str]) -> Result<(HashMap<String, Author>, usize), XError> {
        let params = [
            ("ids", &*ids.join(",")),
            (
                "user.fields",
                "username,name,description,public_metrics,verified_type",
            ),
        ];
        let body = self.get("/users", &params).await?;
        let items = body["data"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let raw_count = items.len();
        let authors = items
            .iter()
            .filter_map(|item| {
                let string = |field: &str| item[field].as_str().unwrap_or_default().to_string();
                let author = Author {
                    username: item["username"].as_str()?.to_string(),
                    name: string("name"),
                    bio: string("description"),
                    followers: item["public_metrics"]["followers_count"]
                        .as_u64()
                        .unwrap_or(0),
                    official: matches!(
                        item["verified_type"].as_str(),
                        Some("government" | "business")
                    ),
                };
                Some((item["id"].as_str()?.to_string(), author))
            })
            .collect();
        Ok((authors, raw_count))
    }

    /// Search, keep the best posts, read the busiest threads, then look up the kept authors.
    pub async fn collect(&self, plan: XPlan, queries: &[XQuery]) -> XResults {
        let mut lane = Lane {
            client: self,
            left: Allowance {
                posts: plan.max_posts(),
                users: plan.authors,
            },
            archive_refused: false,
            last_archive_search: None,
            stopped: false,
            attempts: Vec::new(),
        };
        let mut posts = Vec::new();
        for planned in queries.iter().take(plan.queries) {
            if let Some(terms) = plain_terms(&planned.query) {
                let query = format!("({terms}) -is:retweet lang:en");
                let found = lane.search(&query, plan.posts_per_query, planned.archive);
                posts.extend(found.await);
            }
        }
        let kept = select_posts(posts, plan.authors);

        let mut threads: HashMap<String, Vec<Post>> = HashMap::new();
        let mut seen_conversations: HashSet<&str> = HashSet::new();
        let mut busiest: Vec<&Post> = kept
            .iter()
            .filter(|p| p.replies >= MIN_REPLIES_FOR_THREAD && !p.conversation_id.is_empty())
            .collect();
        busiest.sort_by_key(|p| std::cmp::Reverse(p.replies));
        for post in busiest {
            if threads.len() >= plan.threads {
                break;
            }
            if !seen_conversations.insert(post.conversation_id.as_str()) {
                continue;
            }
            let query = format!(
                "conversation_id:{} -is:retweet lang:en",
                post.conversation_id
            );
            let mut conversation = lane
                .search(&query, plan.replies_per_thread, is_older_than_recent(post))
                .await;
            conversation.retain(|entry| !is_promotional(&entry.text));
            threads.insert(post.conversation_id.clone(), conversation);
        }

        let mut ids: Vec<&str> = kept.iter().map(|p| p.author_id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut authors = HashMap::new();
        let mut author_lookup = None;
        // Tried even after a rate limit, which X counts separately for searches and lookups.
        if !ids.is_empty() && lane.left.take_users(ids.len()) {
            match self.authors(&ids).await {
                Ok((found, raw_count)) => {
                    author_lookup = Some(billed(ids.len(), raw_count, USD_PER_USER));
                    authors = found;
                }
                Err(err) => {
                    info!("X author lookup failed: {}", err.message);
                    author_lookup = Some(failed_usage(ids.len(), &err));
                }
            }
        }
        XResults {
            attempts: lane.attempts,
            author_lookup,
            sources: kept
                .iter()
                .map(|post| {
                    to_source(
                        post,
                        authors.get(&post.author_id),
                        threads.get(&post.conversation_id),
                    )
                })
                .collect(),
        }
    }
}

struct Lane<'a> {
    client: &'a XClient,
    left: Allowance,
    archive_refused: bool,
    last_archive_search: Option<Instant>,
    stopped: bool,
    attempts: Vec<XSearchAttempt>,
}

impl Lane<'_> {
    async fn search(&mut self, query: &str, max: usize, archive: bool) -> Vec<Post> {
        if self.stopped || !self.left.take_posts(max) {
            return Vec::new();
        }
        if archive && !self.archive_refused {
            if let Some(last) = self.last_archive_search {
                tokio::time::sleep(ARCHIVE_INTERVAL.saturating_sub(last.elapsed())).await;
            }
            self.last_archive_search = Some(Instant::now());
            let started = Instant::now();
            let archive_res = self.client.search(query, max, true).await;
            let latency_ms = started.elapsed().as_millis() as u64;
            if archive_res.as_ref().is_err_and(XError::is_archive_refusal) {
                self.archive_refused = true;
                // Record the archive refusal separately without latching `stopped` for fallback.
                self.record_outcome(query, max, archive_res, latency_ms, false);
            } else {
                return self.record_outcome(query, max, archive_res, latency_ms, true);
            }
        }
        let started = Instant::now();
        let result = self.client.search(query, max, false).await;
        let latency_ms = started.elapsed().as_millis() as u64;
        self.record_outcome(query, max, result, latency_ms, true)
    }

    fn record_outcome(
        &mut self,
        query: &str,
        max: usize,
        result: Result<(Vec<Post>, usize), XError>,
        latency_ms: u64,
        stop_on_final: bool,
    ) -> Vec<Post> {
        self.stopped |= stop_on_final && result.as_ref().is_err_and(XError::is_final);
        let (posts, attempt_result, failed_usage) = match result {
            Ok((posts, raw_count)) => {
                let page = SearchPage {
                    provider: "x".into(),
                    query: query.to_string(),
                    hits: Vec::new(),
                    usage: billed(max, raw_count, USD_PER_POST),
                };
                (posts, Ok(page), None)
            }
            Err(err) => {
                let usage = failed_usage(max, &err);
                (Vec::new(), Err(anyhow!("{}", err.message)), Some(usage))
            }
        };
        self.attempts.push(XSearchAttempt {
            attempt: SearchAttempt {
                provider: "x",
                query: query.to_string(),
                result: attempt_result,
                latency_ms,
            },
            failed_usage,
        });
        posts
    }
}

fn failed_usage(requested: usize, err: &XError) -> SearchUsage {
    SearchUsage {
        requested_results: requested,
        returned_results: 0,
        // 4xx client rejections return no billable items; 5xx/transport errors have unknown billing.
        estimated_usd: err.is_unbilled_client_error().then_some(0.0),
        ..Default::default()
    }
}

fn billed(requested: usize, returned: usize, usd_each: f64) -> SearchUsage {
    SearchUsage {
        requested_results: requested,
        returned_results: returned,
        estimated_usd: Some(returned as f64 * usd_each),
        ..Default::default()
    }
}

/// The planner's words without operators, which could widen the search or break the filters.
fn plain_terms(raw: &str) -> Option<String> {
    let mut terms: Vec<&str> = Vec::new();
    let mut chars = 0;
    for word in raw.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"')) {
        let word = word.trim_start_matches('-');
        chars += word.chars().count() + 1;
        if chars > MAX_QUERY_CHARS {
            break;
        }
        if !word.is_empty() && !word.contains(':') && !matches!(word, "OR" | "AND") {
            terms.push(word);
        }
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

fn is_older_than_recent(post: &Post) -> bool {
    post.created_at
        .as_deref()
        .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
        .is_some_and(|date| (Utc::now() - date.to_utc()).num_days() >= RECENT_SEARCH_DAYS)
}

/// The best posts of at most `max_authors` people, without spam and copies.
fn select_posts(mut posts: Vec<Post>, max_authors: usize) -> Vec<Post> {
    posts.sort_by(|a, b| b.score().total_cmp(&a.score()));
    let mut per_author: HashMap<String, usize> = HashMap::new();
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for post in posts {
        if is_promotional(&post.text) {
            continue;
        }
        let count = per_author.get(&post.author_id).copied().unwrap_or(0);
        if (count == 0 && per_author.len() >= max_authors) || count >= MAX_POSTS_PER_AUTHOR {
            continue;
        }
        if !seen.insert(copy_key(&post.text)) {
            continue;
        }
        per_author.insert(post.author_id.clone(), count + 1);
        kept.push(post);
    }
    kept
}

fn words_without_links(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .filter(|w| !w.starts_with("http") && !w.starts_with('@'))
}

/// Copied posts often differ only in the link, the mention or the ending.
fn copy_key(text: &str) -> String {
    const KEY_WORDS: usize = 12;
    let words: Vec<String> = words_without_links(text)
        .take(KEY_WORDS)
        .map(str::to_lowercase)
        .collect();
    words.join(" ")
}

/// Adverts, giveaways and posts with almost no text.
fn is_promotional(text: &str) -> bool {
    const MIN_WORDS: usize = 5;
    const MAX_TAGS: usize = 3;
    const MARKERS: &[&str] = &[
        "giveaway",
        "claim your airdrop",
        "promo code",
        "discount code",
        "use my code",
        "link in bio",
        "affiliate link",
        "sign up now",
        "limited time offer",
        "dm me for",
    ];
    let lowered = text.to_lowercase();
    let tags = text
        .split_whitespace()
        .filter(|w| w.len() > 1 && (w.starts_with('#') || w.starts_with('$')))
        .filter(|w| !w[1..].starts_with(|c: char| c.is_ascii_digit()))
        .count();
    tags > MAX_TAGS
        || words_without_links(text).count() < MIN_WORDS
        || MARKERS.iter().any(|marker| lowered.contains(marker))
}

fn to_source(post: &Post, author: Option<&Author>, replies: Option<&Vec<Post>>) -> XSource {
    // `i` works for any post when the lookup failed.
    let username = author.map_or("i", |a| a.username.as_str());
    let url = format!("https://x.com/{username}/status/{}", post.id);
    let title = match author {
        Some(author) => format!("{} (@{}) on X", author.name, author.username),
        None => "Post on X".to_string(),
    };
    let mut lines = vec![
        format!("# {title}"),
        format!(
            "Posted {} | {} likes | {} reposts | {} replies",
            post.created_at.as_deref().unwrap_or("(no date)"),
            post.likes,
            post.reposts,
            post.replies
        ),
    ];
    let mut evidence = "opinion or firsthand report";
    if let Some(author) = author {
        if author.official {
            evidence = "statement by the organisation about itself";
        }
        let kind = if author.official {
            "official organisation account"
        } else {
            "individual or unverified account"
        };
        let bio = author.bio.split_whitespace().collect::<Vec<_>>().join(" ");
        lines.push(format!(
            "Author: {kind}, {} followers. {bio}",
            author.followers
        ));
    }
    lines.extend([
        format!("Kind of evidence: {evidence}"),
        String::new(),
        post.text.clone(),
    ]);
    let context_posts: Vec<&Post> = replies
        .into_iter()
        .flatten()
        .filter(|entry| entry.id != post.id)
        .collect();
    if !context_posts.is_empty() {
        lines.extend([String::new(), "## Conversation Context".to_string()]);
        lines.extend(context_posts.iter().map(|entry| {
            let text = entry.text.split_whitespace().collect::<Vec<_>>().join(" ");
            let label = if entry.author_id == post.author_id {
                format!("Follow-up by same author (post {})", entry.id)
            } else {
                format!(
                    "Conversation post by account {} (post {})",
                    entry.author_id, entry.id
                )
            };
            format!("- {label}: {text} ({} likes)", entry.likes)
        }));
    }
    XSource {
        url,
        title,
        markdown: lines.join("\n"),
        published_date: post.created_at.clone(),
        query: post.query.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_adverts_but_not_posts_that_share_a_word_with_them() {
        for advert in [
            "Huge giveaway today, follow and repost to win",
            "Best keyboard ever, affiliate link below for all of you",
            "one two three four five #a #b #c #d",
            "Too short https://a.test/",
        ] {
            assert!(is_promotional(advert), "{advert}");
        }
        for useful in [
            "I use Codex daily and it fixed our flaky tests",
            "We use code review bots on every pull request",
            "AirDrop fails between my Mac and phone since the update",
            "The affiliated lab published different benchmark numbers last week",
        ] {
            assert!(!is_promotional(useful), "{useful}");
        }
    }

    #[test]
    fn over_cap_author_does_not_block_eligible_author_with_matching_prefix() {
        let make = |id: &str, author: &str, text: &str, likes: u64| Post {
            id: id.into(),
            author_id: author.into(),
            conversation_id: id.into(),
            text: text.into(),
            created_at: None,
            likes,
            reposts: 0,
            replies: 0,
            query: "q".into(),
            rank: 0,
        };
        let shared = "We measured failover latency across three regions during peak traffic today";
        let posts = vec![
            make(
                "1",
                "a1",
                "First distinct report about regional database failover latency",
                100,
            ),
            make(
                "2",
                "a1",
                "Second distinct report about regional database failover behavior",
                90,
            ),
            // Third post by a1 exceeds MAX_POSTS_PER_AUTHOR and must not poison dedup for a2.
            make("3", "a1", shared, 80),
            make("4", "a2", shared, 70),
        ];
        let kept = select_posts(posts, 5);
        let ids: Vec<&str> = kept.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "4"]);
    }
}
