//! Offline checks of the X lane: spending caps, author lookup, fallbacks and provenance.

use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest, XLaneSize, XQuery};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::run_review;
use researchbuddy::providers::media::x::{XClient, XPlan, XResults};

mod support;
use support::{offline_deps, offline_settings};

const RECENT: &str = "/tweets/search/recent";
const ARCHIVE: &str = "/tweets/search/all";

fn recent_timestamp() -> String {
    (Utc::now() - Duration::days(1)).to_rfc3339()
}

/// `count` distinct posts, one per author. Post n has n replies.
fn posts(request: &Request) -> ResponseTemplate {
    let param = |name: &str| {
        let pair = request.url.query_pairs().find(|(key, _)| key == name);
        pair.map(|(_, value)| value.into_owned()).unwrap()
    };
    let query = param("query");
    let count: usize = param("max_results").parse().unwrap();
    let salt = query.bytes().map(usize::from).sum::<usize>() * 100;
    let created_at = recent_timestamp();
    let data: Vec<Value> = (0..count)
        .map(|i| {
            let id = (salt + i).to_string();
            json!({
                "id": id, "author_id": format!("9{id}"), "conversation_id": id,
                "text": format!("Take {id}: we ran this database in production for years"),
                "created_at": created_at,
                "public_metrics": {"like_count": 10, "retweet_count": 1, "quote_count": 0, "reply_count": i}
            })
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

fn users(request: &Request) -> ResponseTemplate {
    let (_, ids) = request.url.query_pairs().find(|(k, _)| k == "ids").unwrap();
    let data: Vec<Value> = ids
        .split(',')
        .map(|id| {
            json!({
                "id": id, "username": format!("user{id}"), "name": "Dana", "description": "Runs databases",
                "verified_type": "business", "public_metrics": {"followers_count": 1200}
            })
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

/// An X server that answers every search and lookup.
async fn x_server() -> MockServer {
    let server = MockServer::start().await;
    for (route, answer) in [
        (RECENT, posts as fn(&Request) -> _),
        (ARCHIVE, posts),
        ("/users", users),
    ] {
        Mock::given(path(route))
            .respond_with(answer)
            .mount(&server)
            .await;
    }
    server
}

fn client(server: &MockServer) -> XClient {
    XClient::new(reqwest::Client::new(), "token".into()).with_base_url(server.uri())
}

async fn collect(server: &MockServer, size: XLaneSize, archive: bool) -> XResults {
    let queries: Vec<XQuery> = (0..8)
        .map(|i| XQuery {
            query: format!("(database failover{i} OR from:someone)"),
            archive,
        })
        .collect();
    client(server)
        .collect(XPlan::for_size(size).unwrap(), &queries)
        .await
}

async fn paths(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    requests.iter().map(|r| r.url.path().to_string()).collect()
}

#[tokio::test]
async fn each_size_stays_under_its_price() {
    for (size, searches, authors, max_usd) in [
        (XLaneSize::Small, 2, 5, 0.15),
        (XLaneSize::Medium, 4, 10, 0.40),
        (XLaneSize::Large, 8, 20, 1.00),
    ] {
        let server = x_server().await;
        let results = collect(&server, size, false).await;
        let requests = server.received_requests().await.unwrap();
        let sent: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path() == RECENT || r.url.path() == ARCHIVE)
            .collect();
        assert_eq!(sent.len(), searches, "{size:?}");
        assert_eq!(requests.len(), searches + 1);
        // Asking for the authors with each search would bill all of them.
        assert!(sent.iter().all(|r| !r.url.as_str().contains("expansions")));
        assert!(sent
            .iter()
            .all(|r| r.url.as_str().contains("-is%3Aretweet+lang%3Aen")));
        assert!(!sent[0].url.as_str().contains("someone"));
        let total_requested_posts: usize = sent
            .iter()
            .map(|r| {
                r.url
                    .query_pairs()
                    .find(|(k, _)| k == "max_results")
                    .unwrap()
                    .1
                    .parse::<usize>()
                    .unwrap()
            })
            .sum();
        let user_req = requests.iter().find(|r| r.url.path() == "/users").unwrap();
        let user_ids_count = user_req
            .url
            .query_pairs()
            .find(|(k, _)| k == "ids")
            .unwrap()
            .1
            .split(',')
            .count();
        assert_eq!(user_ids_count, authors);

        let looked_up = results.author_lookup.as_ref().unwrap();
        assert_eq!(looked_up.returned_results, authors);
        let spent: f64 = results
            .attempts
            .iter()
            .map(|a| {
                a.attempt
                    .result
                    .as_ref()
                    .unwrap()
                    .usage
                    .estimated_usd
                    .unwrap()
            })
            .chain(looked_up.estimated_usd)
            .sum();
        assert!((spent - max_usd).abs() < 1e-9, "{size:?} spent {spent}");
        assert!(
            (total_requested_posts as f64 * 0.005 + user_ids_count as f64 * 0.010 - max_usd).abs()
                < 1e-9
        );
    }
}

#[tokio::test]
async fn large_adds_the_replies_of_the_busiest_posts() {
    let server = x_server().await;
    let results = collect(&server, XLaneSize::Large, false).await;
    let threads = results
        .sources
        .iter()
        .filter(|s| s.markdown.contains("## Conversation Context"));
    assert_eq!(threads.count(), 2);
}

#[tokio::test]
async fn conversation_context_labels_authors_dedups_threads_and_picks_endpoint_by_age() {
    let server = MockServer::start().await;
    let recent_ts = recent_timestamp();
    let old_ts = (Utc::now() - Duration::days(30)).to_rfc3339();
    let recent_ts_clone = recent_ts.clone();
    let old_ts_clone = old_ts.clone();

    let answer = move |request: &Request| {
        let query = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "query")
            .unwrap()
            .1
            .into_owned();
        if query.contains("conversation_id:conv_recent") {
            return ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {
                        "id": "p_recent_1", "author_id": "auth_1", "conversation_id": "conv_recent",
                        "text": "Original post already kept in the search results today",
                        "created_at": recent_ts_clone,
                        "public_metrics": {"like_count": 20, "retweet_count": 0, "quote_count": 0, "reply_count": 6}
                    },
                    {
                        "id": "p_recent_followup", "author_id": "auth_1", "conversation_id": "conv_recent",
                        "text": "Same author follow-up with latency benchmarks from production",
                        "created_at": recent_ts_clone,
                        "public_metrics": {"like_count": 8, "retweet_count": 0, "quote_count": 0, "reply_count": 0}
                    },
                    {
                        "id": "p_recent_other", "author_id": "auth_99", "conversation_id": "conv_recent",
                        "text": "Different account confirming the failover behavior in staging",
                        "created_at": recent_ts_clone,
                        "public_metrics": {"like_count": 4, "retweet_count": 0, "quote_count": 0, "reply_count": 0}
                    }
                ]
            }));
        }
        if query.contains("conversation_id:conv_old") {
            return ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {
                        "id": "p_old_other", "author_id": "auth_77", "conversation_id": "conv_old",
                        "text": "Historical thread note from another engineer last month",
                        "created_at": old_ts_clone,
                        "public_metrics": {"like_count": 5, "retweet_count": 0, "quote_count": 0, "reply_count": 0}
                    }
                ]
            }));
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "p_recent_1", "author_id": "auth_1", "conversation_id": "conv_recent",
                    "text": "Primary recent post discussing failover behavior in detail",
                    "created_at": recent_ts_clone,
                    "public_metrics": {"like_count": 20, "retweet_count": 1, "quote_count": 0, "reply_count": 6}
                },
                {
                    "id": "p_recent_2", "author_id": "auth_2", "conversation_id": "conv_recent",
                    "text": "Second kept post sharing the exact same recent conversation",
                    "created_at": recent_ts_clone,
                    "public_metrics": {"like_count": 15, "retweet_count": 0, "quote_count": 0, "reply_count": 5}
                },
                {
                    "id": "p_old", "author_id": "auth_3", "conversation_id": "conv_old",
                    "text": "Older post from a month ago about failover recovery",
                    "created_at": old_ts_clone,
                    "public_metrics": {"like_count": 12, "retweet_count": 0, "quote_count": 0, "reply_count": 4}
                }
            ]
        }))
    };

    for route in [RECENT, ARCHIVE] {
        Mock::given(path(route))
            .respond_with(answer.clone())
            .mount(&server)
            .await;
    }
    Mock::given(path("/users"))
        .respond_with(users)
        .mount(&server)
        .await;

    let plan = XPlan {
        queries: 1,
        posts_per_query: 10,
        authors: 5,
        threads: 2,
        replies_per_thread: 10,
    };
    let queries = [XQuery {
        query: "database failover".into(),
        archive: false,
    }];
    let results = client(&server).collect(plan, &queries).await;

    let requests = server.received_requests().await.unwrap();
    let thread_reqs: Vec<(&str, String)> = requests
        .iter()
        .filter(|r| r.url.path() == RECENT || r.url.path() == ARCHIVE)
        .filter_map(|r| {
            let q = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "query")?
                .1
                .into_owned();
            q.contains("conversation_id:").then_some((r.url.path(), q))
        })
        .collect();
    // Shared conversation_id is fetched once (recent -> /recent, old -> /all).
    assert_eq!(thread_reqs.len(), 2, "{thread_reqs:?}");
    assert!(thread_reqs
        .iter()
        .any(|(p, q)| *p == RECENT && q.contains("conversation_id:conv_recent")));
    assert!(thread_reqs
        .iter()
        .any(|(p, q)| *p == ARCHIVE && q.contains("conversation_id:conv_old")));

    // Author lookup only fetches the 3 kept post authors, never conversation-only authors.
    let user_req = requests.iter().find(|r| r.url.path() == "/users").unwrap();
    let ids = user_req
        .url
        .query_pairs()
        .find(|(k, _)| k == "ids")
        .unwrap()
        .1;
    assert_eq!(ids.split(',').count(), 3, "{ids}");

    let primary = results
        .sources
        .iter()
        .find(|s| s.url.ends_with("/p_recent_1"))
        .unwrap();
    assert!(primary.markdown.contains("## Conversation Context"));
    assert!(primary
        .markdown
        .contains("Follow-up by same author (post p_recent_followup)"));
    assert!(primary
        .markdown
        .contains("Conversation post by account auth_99 (post p_recent_other)"));
    assert!(!primary.markdown.contains("Reply from another account"));
}

#[tokio::test]
async fn archive_searches_fall_back_and_refusals_stop_the_lane() {
    let no_archive = MockServer::start().await;
    for (route, answer) in [(RECENT, posts as fn(&Request) -> _), ("/users", users)] {
        Mock::given(path(route))
            .respond_with(answer)
            .mount(&no_archive)
            .await;
    }
    Mock::given(path(ARCHIVE))
        .respond_with(ResponseTemplate::new(403))
        .mount(&no_archive)
        .await;
    let results = collect(&no_archive, XLaneSize::Small, true).await;
    assert_eq!(
        paths(&no_archive).await,
        [ARCHIVE, RECENT, RECENT, "/users"]
    );
    // Archive 403 refusal is recorded separately ($0) alongside the two recent fallbacks.
    assert_eq!(results.attempts.len(), 3);
    assert!(results.attempts[0].attempt.result.is_err());
    assert_eq!(
        results.attempts[0]
            .failed_usage
            .as_ref()
            .unwrap()
            .estimated_usd,
        Some(0.0)
    );
    assert_eq!(results.sources.len(), 5);

    // After an archive 403 fallback, a subsequent 429/402 on recent must still latch `stopped`.
    let fallback_then_limited = MockServer::start().await;
    Mock::given(path(ARCHIVE))
        .respond_with(ResponseTemplate::new(403))
        .mount(&fallback_then_limited)
        .await;
    Mock::given(path(RECENT))
        .respond_with(ResponseTemplate::new(429))
        .mount(&fallback_then_limited)
        .await;
    let limited_after_fallback = collect(&fallback_then_limited, XLaneSize::Medium, true).await;
    assert_eq!(paths(&fallback_then_limited).await, [ARCHIVE, RECENT]);
    assert_eq!(
        limited_after_fallback.attempts[1]
            .failed_usage
            .as_ref()
            .unwrap()
            .estimated_usd,
        Some(0.0)
    );

    // A rate limit on searches must not cost the kept posts their authors.
    let limited = MockServer::start().await;
    Mock::given(path(ARCHIVE))
        .and(query_param("start_time", "2006-03-21T00:00:00Z"))
        .respond_with(posts)
        .up_to_n_times(1)
        .mount(&limited)
        .await;
    Mock::given(path(ARCHIVE))
        .respond_with(ResponseTemplate::new(429))
        .mount(&limited)
        .await;
    Mock::given(path("/users"))
        .respond_with(users)
        .mount(&limited)
        .await;
    let started = std::time::Instant::now();
    let results = collect(&limited, XLaneSize::Medium, true).await;
    assert_eq!(paths(&limited).await, [ARCHIVE, ARCHIVE, "/users"]);
    assert!(started.elapsed().as_secs_f64() >= 1.0);
    assert!(!results.sources.is_empty());
    assert!(results.sources.iter().all(|s| s.url.contains("/user9")));

    let no_credit = MockServer::start().await;
    Mock::given(path(RECENT))
        .respond_with(ResponseTemplate::new(402))
        .mount(&no_credit)
        .await;
    let results = collect(&no_credit, XLaneSize::Medium, false).await;
    assert_eq!(paths(&no_credit).await.len(), 1);
    assert!(results.attempts[0].attempt.result.is_err() && results.sources.is_empty());
    assert_eq!(
        results.attempts[0]
            .failed_usage
            .as_ref()
            .unwrap()
            .estimated_usd,
        Some(0.0)
    );

    // A lost answer may still be billed, so its posts stay counted, each query is sent once
    // without replay, and failed usages are recorded with unknown cost.
    let broken = MockServer::start().await;
    Mock::given(path(RECENT))
        .respond_with(ResponseTemplate::new(500))
        .mount(&broken)
        .await;
    let lost = collect(&broken, XLaneSize::Small, false).await;
    let sent_reqs = broken.received_requests().await.unwrap();
    assert_eq!(sent_reqs.len(), 2);
    let sent_queries: std::collections::HashSet<String> = sent_reqs
        .iter()
        .map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "query")
                .unwrap()
                .1
                .into_owned()
        })
        .collect();
    assert_eq!(sent_queries.len(), 2, "lost queries must not replay");
    assert_eq!(lost.attempts.len(), 2);
    assert!(lost
        .attempts
        .iter()
        .all(|a| a.failed_usage.as_ref().unwrap().estimated_usd.is_none()));
}

#[tokio::test]
async fn x_usage_bills_raw_returned_counts_and_records_failed_author_lookups() {
    let server = MockServer::start().await;
    let created_at = recent_timestamp();
    Mock::given(path(RECENT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "1", "author_id": "a1", "conversation_id": "1",
                    "text": "Valid post about database failover behavior in production",
                    "created_at": created_at,
                    "public_metrics": {"like_count": 5, "retweet_count": 0, "quote_count": 0, "reply_count": 0}
                },
                // Malformed item missing text is still counted in raw X response billing.
                {"id": "2", "author_id": "a2"}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/users"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let plan = XPlan {
        queries: 1,
        posts_per_query: 10,
        authors: 5,
        threads: 0,
        replies_per_thread: 0,
    };
    let results = client(&server)
        .collect(
            plan,
            &[XQuery {
                query: "database failover".into(),
                archive: false,
            }],
        )
        .await;
    let page = results.attempts[0].attempt.result.as_ref().unwrap();
    assert_eq!(page.usage.returned_results, 2);
    assert!((page.usage.estimated_usd.unwrap() - 0.010).abs() < 1e-9);
    // Failed 500 author lookup is retained with unknown billing (estimated_usd: None).
    let lookup = results.author_lookup.as_ref().unwrap();
    assert_eq!(lookup.requested_results, 1);
    assert_eq!(lookup.returned_results, 0);
    assert_eq!(lookup.estimated_usd, None);
}

/// Plans one web lane and two X searches, and keeps the prompts.
struct Planner(Mutex<Vec<String>>);

#[async_trait]
impl LlmRunner for Planner {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        self.0.lock().unwrap().push(req.prompt.clone());
        let message = if req.prompt.contains("Design research lanes") {
            json!({
                "lanes": [{
                    "name": "Docs", "goal": "Read docs", "url_budget": 1,
                    "seed_queries": [{"query": "database failover", "rationale": "r"}]
                }],
                "x_queries": [
                    {"query": "database failover", "archive": false},
                    {"query": "database outage", "archive": false}
                ]
            })
        } else {
            json!({
                "summary": "s", "claims": [], "conflicts": [], "sources": [],
                "executive_summary": "e", "sections": [], "conflicts_and_caveats": [],
                "recommendation": "r", "gaps": []
            })
        };
        Ok(LlmResponse {
            message: message.to_string(),
            usage: LlmUsage::default(),
            thread_id: None,
        })
    }
}

/// Run one review. Returns the prompts sent to the model and the stored source cards.
async fn review(
    x: &MockServer,
    web_text: &str,
    mode: ResearchMode,
    size: Option<XLaneSize>,
) -> Result<(Vec<String>, Vec<Value>)> {
    let tmp = tempfile::tempdir().unwrap();
    // An empty value counts as unset, so the domain decides.
    let settings = offline_settings(tmp.path(), &[("X_LANE_SIZE", "")]);
    let exa = MockServer::start().await;
    let results = match web_text {
        "" => json!([]),
        text => json!([{"url": "https://docs.test/", "text": text.repeat(20)}]),
    };
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": results })))
        .mount(&exa)
        .await;
    let llm = Arc::new(Planner(Mutex::default()));
    let mut deps = offline_deps(&settings, llm.clone(), &exa);
    deps.x_client = Some(client(x));
    let request = ReviewRunRequest {
        prompt: "database failover".into(),
        max_urls: 1,
        max_agents: 1,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(mode),
        x_lane: size,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: Some("run".into()),
    };
    run_review(&request, &deps, None, true).await?;
    let memory = settings.storage_path.join("run/followup_memory.json");
    let memory: Value = serde_json::from_str(&fs::read_to_string(memory).unwrap()).unwrap();
    let prompts = llm.0.lock().unwrap().clone();
    Ok((prompts, memory["source_cards"].as_array().unwrap().clone()))
}

#[tokio::test]
async fn posts_become_attributed_sources_when_the_domain_or_flag_turns_x_on() {
    let text = "Failover takes 30 seconds. ";
    let server = x_server().await;
    let (prompts, cards) = review(&server, text, ResearchMode::Tech, None)
        .await
        .unwrap();
    assert!(prompts[0].contains("write 2 x_queries"));
    let posts: Vec<_> = cards.iter().filter(|c| c["source_kind"] == "x").collect();
    assert_eq!((posts.len(), cards.len()), (5, 6));
    let synthesis = prompts
        .iter()
        .find(|p| p.contains("Lane: X Posts"))
        .unwrap();
    for part in [
        "Type: x",
        "official organisation account",
        "statement by the organisation about itself",
    ] {
        assert!(synthesis.contains(part), "{part}");
    }

    for (mode, size) in [
        (ResearchMode::General, None),
        (ResearchMode::Tech, Some(XLaneSize::Off)),
    ] {
        let server = x_server().await;
        let (prompts, _) = review(&server, text, mode, size).await.unwrap();
        assert!(paths(&server).await.is_empty());
        assert!(!prompts[0].contains("x_queries"));
    }
}

#[tokio::test]
async fn posts_alone_do_not_support_a_report() {
    let server = x_server().await;
    let result = review(&server, "", ResearchMode::Tech, None).await;
    assert!(result.unwrap_err().to_string().contains("no evidence"));
}

#[tokio::test]
async fn sole_x_url_from_web_lane_does_not_bypass_non_x_evidence_guard() {
    let run_with_web_results = |web_results: Value| async move {
        let tmp = tempfile::tempdir().unwrap();
        let settings = offline_settings(tmp.path(), &[("X_LANE_SIZE", "")]);
        let exa = MockServer::start().await;
        Mock::given(path("/search"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "results": web_results })),
            )
            .mount(&exa)
            .await;
        let x = x_server().await;
        let llm = Arc::new(Planner(Mutex::default()));
        let mut deps = offline_deps(&settings, llm, &exa);
        deps.x_client = Some(client(&x));
        let request = ReviewRunRequest {
            prompt: "database failover".into(),
            max_urls: 2,
            max_agents: 1,
            headful: false,
            navigation_timeout_ms: 5000,
            output_dir: settings.storage_path.clone(),
            research_mode: Some(ResearchMode::Tech),
            x_lane: None,
            planner_model: None,
            sub_agent_model: None,
            run_dir_name: Some("run".into()),
        };
        run_review(&request, &deps, None, true).await
    };

    let x_only = json!([{
        "url": "https://x.com/someone/status/42",
        "text": "Failover takes 30 seconds in our cluster. ".repeat(20)
    }]);
    let err = run_with_web_results(x_only).await.unwrap_err();
    assert!(err.to_string().contains("no evidence"), "{err}");

    let mixed = json!([
        {
            "url": "https://x.com/someone/status/42",
            "text": "Failover takes 30 seconds in our cluster. ".repeat(20)
        },
        {
            "url": "https://docs.test/failover",
            "text": "Official failover benchmark guide. ".repeat(20)
        }
    ]);
    assert!(run_with_web_results(mixed).await.is_ok());
}
