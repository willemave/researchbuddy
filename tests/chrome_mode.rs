//! Offline check of a whole run that searches in the browser, with a fake search window.

use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::{run_review, SearchLimiter};
use researchbuddy::providers::browser::FetchedHtml;
use researchbuddy::providers::search::{ChromeSearch, SearchProvider, SearchWindow};

mod support;
use support::{offline_deps, offline_settings};

/// Four lanes with three seed queries each: more than the budget of five.
struct FourLanes;

#[async_trait]
impl LlmRunner for FourLanes {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        let lanes = [
            "noise tests",
            "repair costs",
            "drying power",
            "warranty terms",
        ]
        .map(|topic| {
            let queries: Vec<Value> = ["first", "second", "third"]
                .iter()
                .map(|n| json!({"query": format!("{topic} {n}"), "rationale": "r"}))
                .collect();
            json!({"name": topic, "goal": topic, "url_budget": 2, "seed_queries": queries})
        });
        let message = if req.prompt.contains("Design research lanes") {
            json!({ "lanes": lanes })
        } else {
            json!({
                "summary": "s", "claims": [], "conflicts": [], "sources": [],
                "executive_summary": "e", "sections": [], "conflicts_and_caveats": [],
                "recommendation": "r", "gaps": ["g"]
            })
        };
        Ok(LlmResponse {
            message: message.to_string(),
            usage: LlmUsage::default(),
            thread_id: None,
        })
    }
}

/// Shows one result for the first two searches, then a human check that nobody clears.
struct FakeGoogle {
    site: String,
    opened: Mutex<Vec<String>>,
}

#[async_trait]
impl SearchWindow for FakeGoogle {
    async fn open(&self, url: &str) -> Result<()> {
        self.opened.lock().unwrap().push(url.to_string());
        Ok(())
    }
    async fn current(&self) -> Result<FetchedHtml> {
        let count = self.opened.lock().unwrap().len();
        let (path, html) = if count <= 2 {
            let link = format!("{}/page{count}", self.site);
            (
                "search",
                format!("<div><a href='{link}'><h3>Result</h3></a> Text</div>"),
            )
        } else {
            ("sorry/index", "<p>Check</p>".to_string())
        };
        Ok(FetchedHtml {
            html,
            status_code: None,
            final_url: format!("https://www.google.com/{path}"),
        })
    }
    async fn bring_to_front(&self) -> Result<()> {
        Ok(())
    }
    async fn close(&self) {}
}

#[tokio::test]
async fn an_uncleared_check_ends_searching_but_keeps_what_was_found() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(
        tmp.path(),
        &[
            ("CHROME_SEARCH_QUERY_BUDGET", "5"),
            ("SYNTHESIS_GAP_CLOSURE_ENABLED", "true"),
        ],
    );
    let site = MockServer::start().await;
    let text = "The dishwasher stayed near 42 dB through every cycle. ".repeat(12);
    let body = format!("<html><body><article><p>{text}</p></article></body></html>");
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/html"))
        .mount(&site)
        .await;
    // A request here means that the run fell back to an API.
    let exa = MockServer::start().await;

    let window = Arc::new(FakeGoogle {
        site: site.uri(),
        opened: Mutex::default(),
    });
    let search =
        ChromeSearch::new(window.clone()).with_human_check_timeout(std::time::Duration::ZERO);
    let mut deps = offline_deps(&settings, Arc::new(FourLanes), &exa);
    deps.search_provider = Arc::new(SearchProvider::Chrome(Arc::new(search)));
    deps.search_limiter = Arc::new(SearchLimiter::new(1, 0.0));
    let request = ReviewRunRequest {
        prompt: "quiet dishwasher".into(),
        max_urls: 8,
        max_agents: 4,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::General),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: Some("run".into()),
    };
    let result = run_review(&request, &deps, None, true).await.unwrap();

    assert_eq!(result.stats.fetched, 2);
    let report = &result.synthesis_markdown;
    assert!(report.starts_with("> **Partial run.**"), "{report}");
    assert!(report.contains("> **Browser-mode report.**"));

    // The check stopped every later search, and no seed query got an OR suffix.
    let opened = window.opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 3);
    assert!(opened.iter().all(|url| !url.contains("+OR+")), "{opened:?}");
    let log = settings.storage_path.join("run/retrieval_telemetry.jsonl");
    let searches = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "search")
        .count();
    assert_eq!(searches, 5);
    assert!(exa.received_requests().await.unwrap().is_empty());
}
