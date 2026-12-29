//! Offline checks of how a run reads pages, replaces failed ones and reuses searches.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::run_review;
use researchbuddy::providers::browser::{BrowserFetcher, FetchedHtml};

mod support;
use support::{offline_deps, offline_settings};

/// Plans the given lanes and returns a minimal valid synthesis for every other prompt.
struct PlannedLanes(Value);

#[async_trait]
impl LlmRunner for PlannedLanes {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        let message = if req.prompt.contains("Design research lanes") {
            json!({ "lanes": self.0 })
        } else {
            // Fields of both the lane and the final schema.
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

fn article(subject: &str) -> String {
    let text = format!("{subject} ran for a hundred cycles and stayed near 42 dB in every room. ");
    format!(
        "<html><head><title>{subject}</title></head><body><article><h1>{subject}</h1><p>{}</p></article></body></html>",
        text.repeat(12)
    )
}

fn lane(name: &str, url_budget: usize) -> Value {
    json!({
        "name": name, "goal": "Measure noise", "url_budget": url_budget,
        "seed_queries": [{"query": "dishwasher decibel test", "rationale": "Measured noise"}]
    })
}

fn request(output_dir: &Path, max_urls: usize) -> ReviewRunRequest {
    ReviewRunRequest {
        prompt: "quiet dishwasher".into(),
        max_urls,
        max_agents: 2,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: output_dir.to_path_buf(),
        research_mode: Some(ResearchMode::General),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: Some("run".into()),
    }
}

async fn mount(server: &MockServer, route: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(response)
        .mount(server)
        .await;
}

fn html(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/html")
}

fn telemetry(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("retrieval_telemetry.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn page_read<'a>(events: &'a [Value], url: &str) -> &'a Value {
    events
        .iter()
        .find(|e| e["event"] == "page_read" && e["url"] == url)
        .unwrap_or_else(|| panic!("no page_read for {url}: {events:#?}"))
}

#[tokio::test]
async fn blocked_pages_use_provider_text_and_dead_pages_are_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let site = MockServer::start().await;
    mount(&site, "/blocked", ResponseTemplate::new(403)).await;
    let challenge = "<html><head><title>Just a moment...</title></head><body>Verify you are human</body></html>";
    mount(&site, "/challenge", html(challenge.into())).await;
    mount(&site, "/spare", html(article("Spare model"))).await;
    mount(&site, "/unused", html(article("Unused model"))).await;
    let url = |route: &str| format!("{}{route}", site.uri());

    let results = ["/blocked", "/challenge", "/spare", "/unused"]
        .map(|route| json!({"url": url(route), "title": route}));
    let exa = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "costDollars": {"total": 0.007},
            "results": results
        })))
        .expect(1)
        .mount(&exa)
        .await;
    Mock::given(path("/contents"))
        .and(body_partial_json(json!({"urls": [url("/blocked")]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "costDollars": {"total": 0.001},
            "results": [{"text": "Provider copy: the Bosch 800 measured 42 dB. ".repeat(10)}]
        })))
        .mount(&exa)
        .await;
    Mock::given(path("/contents"))
        .and(body_partial_json(json!({"urls": [url("/challenge")]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .mount(&exa)
        .await;

    let llm = Arc::new(PlannedLanes(json!([lane("Noise", 2)])));
    let deps = offline_deps(&settings, llm, &exa);
    let request = request(&settings.storage_path, 2);
    let result = run_review(&request, &deps, None, true).await.unwrap();
    assert_eq!((result.stats.fetched, result.stats.failed), (2, 1));

    let run_dir = settings.storage_path.join("run");
    let events = telemetry(&run_dir);
    let blocked = page_read(&events, &url("/blocked"));
    assert_eq!(blocked["reader"], "provider_contents");
    let challenge = page_read(&events, &url("/challenge"));
    assert_eq!(challenge["usable_evidence"], false);
    assert!(challenge["failed_readers"][0]
        .as_str()
        .unwrap()
        .contains("bot check"));
    let spare = page_read(&events, &url("/spare"));
    assert_eq!(spare["selection_reason"], "backfill");
    assert_eq!(spare["reader"], "static_http");
    assert!(!events.iter().any(|e| e["url"] == url("/unused")));

    let stored: Vec<String> = fs::read_dir(run_dir.join("markdown"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(stored.len(), 2);
    assert!(!stored
        .iter()
        .any(|text| text.contains("Verify you are human")));
}

/// Blocks the hidden browser and serves the page to a visible one.
struct VisibleOnlyBrowser {
    hidden_page: FetchedHtml,
    visits: Mutex<Vec<bool>>,
}

#[async_trait]
impl BrowserFetcher for VisibleOnlyBrowser {
    async fn fetch_html(&self, url: &str, _timeout_ms: u64, headful: bool) -> Result<FetchedHtml> {
        self.visits.lock().unwrap().push(headful);
        if headful {
            return Ok(FetchedHtml {
                html: article("Visible model"),
                status_code: Some(200),
                final_url: url.to_string(),
            });
        }
        Ok(self.hidden_page.clone())
    }
    async fn close(&self) {}
}

/// Browser visits (true for visible) and pages read, for one URL that only a browser can open.
async fn visits_when_hidden_gets(status: u16, html: &str, headful: bool) -> (Vec<bool>, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let site = MockServer::start().await;
    let exa = MockServer::start().await;
    let hit = json!({"url": format!("{}/page", site.uri()), "title": "Page"});
    let other = json!({"url": "https://other.test/", "text": "Other source text. ".repeat(30)});
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [hit, other]})))
        .mount(&exa)
        .await;
    let browser = Arc::new(VisibleOnlyBrowser {
        hidden_page: FetchedHtml {
            html: html.to_string(),
            status_code: Some(status),
            final_url: site.uri(),
        },
        visits: Mutex::default(),
    });
    let llm = Arc::new(PlannedLanes(json!([lane("Noise", 2)])));
    let mut deps = offline_deps(&settings, llm, &exa);
    deps.browser = browser.clone();
    let mut request = request(&settings.storage_path, 2);
    request.headful = headful;
    let result = run_review(&request, &deps, None, true).await.unwrap();
    let visits = browser.visits.lock().unwrap().clone();
    (visits, result.stats.fetched)
}

#[tokio::test]
async fn a_blocked_hidden_browser_is_retried_in_a_visible_window_when_allowed() {
    let check = "<title>Just a moment...</title><body>Verify you are human</body>";
    let (forbidden, challenged, not_allowed, missing) = tokio::join!(
        visits_when_hidden_gets(403, "<p>No</p>", true),
        visits_when_hidden_gets(200, check, true),
        visits_when_hidden_gets(403, "<p>No</p>", false),
        visits_when_hidden_gets(404, "<p>Gone</p>", true),
    );
    assert_eq!(forbidden, (vec![false, true], 2));
    assert_eq!(challenged, (vec![false, true], 2));
    assert_eq!(not_allowed, (vec![false], 1));
    assert_eq!(missing, (vec![false], 1));
}

#[tokio::test]
async fn identical_searches_are_sent_once_and_credited_to_both_lanes() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let exa = MockServer::start().await;
    let text = "The Bosch 800 measured 42 dB in an apartment. ".repeat(10);
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                {"url": "https://a.test/1", "text": text},
                {"url": "https://b.test/2", "text": text}
            ]
        })))
        .expect(1)
        .mount(&exa)
        .await;

    let llm = Arc::new(PlannedLanes(json!([lane("Noise", 1), lane("Owners", 1)])));
    let deps = offline_deps(&settings, llm, &exa);
    let request = request(&settings.storage_path, 2);
    let result = run_review(&request, &deps, None, true).await.unwrap();
    assert_eq!(result.stats.fetched, 2);

    let run_dir = settings.storage_path.join("run");
    let outcomes: Vec<Value> = telemetry(&run_dir)
        .into_iter()
        .filter(|e| e["event"] == "search")
        .map(|e| e["outcome"].clone())
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.contains(&json!("hits")) && outcomes.contains(&json!("reused")));

    let memory: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("followup_memory.json")).unwrap())
            .unwrap();
    for card in memory["source_cards"].as_array().unwrap() {
        let mut lanes: Vec<&str> = card["discoveries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["lane"].as_str().unwrap())
            .collect();
        lanes.sort_unstable();
        assert_eq!(lanes, ["Noise", "Owners"]);
    }
}

#[tokio::test]
async fn an_unreadable_version_of_a_paper_is_replaced_by_another_version() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let site = MockServer::start().await;
    let url = |route: &str| format!("{}{route}", site.uri());
    // The full text would be the better version, but it is gone.
    mount(&site, "/doi/full/10.1234/abc", ResponseTemplate::new(404)).await;
    mount(&site, "/doi/10.1234/abc", html(article("Noise paper"))).await;
    mount(&site, "/other", html(article("Other page"))).await;
    let results = ["/doi/10.1234/abc", "/doi/full/10.1234/abc", "/other"]
        .map(|route| json!({"url": url(route), "title": route}));
    let exa = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": results })))
        .mount(&exa)
        .await;

    let llm = Arc::new(PlannedLanes(json!([lane("Noise", 2)])));
    let deps = offline_deps(&settings, llm, &exa);
    let request = request(&settings.storage_path, 2);
    let result = run_review(&request, &deps, None, true).await.unwrap();
    assert_eq!((result.stats.fetched, result.stats.failed), (2, 1));

    let run_dir = settings.storage_path.join("run");
    let events = telemetry(&run_dir);
    let full = page_read(&events, &url("/doi/full/10.1234/abc"));
    assert_eq!(full["usable_evidence"], false);
    let landing = page_read(&events, &url("/doi/10.1234/abc"));
    assert_eq!(landing["selection_reason"], "alternate_version");
    let memory: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("followup_memory.json")).unwrap())
            .unwrap();
    let cards = memory["source_cards"].as_array().unwrap();
    let paper = cards
        .iter()
        .find(|c| c["work_id"] == "doi:10.1234/abc")
        .unwrap();
    assert_eq!(paper["url"], url("/doi/10.1234/abc"));
    assert_eq!(paper["discoveries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn bot_check_search_snippet_is_rejected_and_replaced_by_backfill() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let site = MockServer::start().await;
    mount(&site, "/blocked", ResponseTemplate::new(403)).await;
    mount(&site, "/spare", html(article("Spare model"))).await;
    let url = |route: &str| format!("{}{route}", site.uri());

    let exa = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                {
                    "url": url("/blocked"),
                    "title": "Blocked",
                    "highlights": ["Please verify you are human to continue."]
                },
                {"url": url("/spare"), "title": "Spare"}
            ]
        })))
        .mount(&exa)
        .await;
    Mock::given(path("/contents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .mount(&exa)
        .await;

    let llm = Arc::new(PlannedLanes(json!([lane("Noise", 1)])));
    let deps = offline_deps(&settings, llm, &exa);
    let req = request(&settings.storage_path, 1);
    let result = run_review(&req, &deps, None, true).await.unwrap();
    assert_eq!((result.stats.fetched, result.stats.failed), (1, 1));

    let run_dir = settings.storage_path.join("run");
    let events = telemetry(&run_dir);
    let blocked = page_read(&events, &url("/blocked"));
    assert_eq!(blocked["usable_evidence"], false);
    assert!(blocked["failed_readers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f
            .as_str()
            .unwrap_or_default()
            .contains("search excerpt: bot check")));
    let spare = page_read(&events, &url("/spare"));
    assert_eq!(spare["selection_reason"], "backfill");
    assert_eq!(spare["reader"], "static_http");

    let stored: Vec<String> = fs::read_dir(run_dir.join("markdown"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(stored.len(), 1);
    assert!(!stored[0].contains("verify you are human"));
}

#[tokio::test]
async fn sole_blocked_page_with_bot_check_snippet_withholds_synthesis() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let site = MockServer::start().await;
    mount(&site, "/blocked", ResponseTemplate::new(403)).await;
    let blocked_url = format!("{}/blocked", site.uri());

    let exa = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [{
                "url": blocked_url,
                "title": "Blocked",
                "highlights": ["Verify you are human"]
            }]
        })))
        .mount(&exa)
        .await;
    Mock::given(path("/contents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .mount(&exa)
        .await;

    let llm = Arc::new(PlannedLanes(json!([lane("Noise", 1)])));
    let deps = offline_deps(&settings, llm, &exa);
    let req = request(&settings.storage_path, 1);
    let err = run_review(&req, &deps, None, true).await.unwrap_err();
    assert!(err.to_string().contains("no evidence"), "{err}");
    assert!(!settings.storage_path.join("run/synthesis.md").exists());
}
