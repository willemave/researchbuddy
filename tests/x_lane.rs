//! Offline checks of the X lane: spending caps, author lookup, fallbacks and provenance.

use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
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

/// `count` distinct posts, one per author. Post n has n replies.
fn posts(request: &Request) -> ResponseTemplate {
    let param = |name: &str| {
        let pair = request.url.query_pairs().find(|(key, _)| key == name);
        pair.map(|(_, value)| value.into_owned()).unwrap()
    };
    let query = param("query");
    let count: usize = param("max_results").parse().unwrap();
    let salt = query.bytes().map(usize::from).sum::<usize>() * 100;
    let data: Vec<Value> = (0..count)
        .map(|i| {
            let id = (salt + i).to_string();
            json!({
                "id": id, "author_id": format!("9{id}"), "conversation_id": id,
                "text": format!("Take {id}: we ran this database in production for years"),
                "created_at": "2026-12-28T10:00:00.000Z",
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
        let sent: Vec<_> = requests.iter().filter(|r| r.url.path() == RECENT).collect();
        assert_eq!(sent.len(), searches, "{size:?}");
        assert_eq!(requests.len(), searches + 1);
        // Asking for the authors with each search would bill all of them.
        assert!(sent.iter().all(|r| !r.url.as_str().contains("expansions")));
        assert!(sent
            .iter()
            .all(|r| r.url.as_str().contains("-is%3Aretweet+lang%3Aen")));
        assert!(!sent[0].url.as_str().contains("someone"));

        let looked_up = results.author_lookup.as_ref().unwrap();
        assert_eq!(looked_up.returned_results, authors);
        let spent: f64 = results
            .attempts
            .iter()
            .map(|a| a.result.as_ref().unwrap().usage.estimated_usd.unwrap())
            .chain(looked_up.estimated_usd)
            .sum();
        assert!((spent - max_usd).abs() < 1e-9, "{size:?} spent {spent}");
    }
}

#[tokio::test]
async fn large_adds_the_replies_of_the_busiest_posts() {
    let server = x_server().await;
    let results = collect(&server, XLaneSize::Large, false).await;
    let threads = results
        .sources
        .iter()
        .filter(|s| s.markdown.contains("## Replies"));
    assert_eq!(threads.count(), 2);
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
    assert_eq!(results.sources.len(), 5);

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
    assert!(results.attempts[0].result.is_err() && results.sources.is_empty());

    // A lost answer may still be billed, so its posts stay counted and nothing is sent twice.
    let broken = MockServer::start().await;
    Mock::given(path(RECENT))
        .respond_with(ResponseTemplate::new(500))
        .mount(&broken)
        .await;
    collect(&broken, XLaneSize::Small, false).await;
    assert_eq!(paths(&broken).await.len(), 2);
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
