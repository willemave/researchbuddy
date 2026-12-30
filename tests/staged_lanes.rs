//! Offline checks of dependent lanes: search in stages, and plan each stage from the last one.

use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::run_review;

mod support;
use support::{offline_deps, offline_settings};

/// Plans one dependent lane and answers each refinement from a list.
struct StagedLane {
    refinements: Mutex<Vec<Value>>,
    refiner_prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl LlmRunner for StagedLane {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        let query = |text: &str| json!({"query": text, "rationale": "r", "purpose": "general"});
        let message = if req.prompt.contains("Design research lanes") {
            json!({"lanes": [{
                "name": "Failures", "goal": "Find pump failures", "url_budget": 10,
                "execution_mode": "dependent",
                "seed_queries": [
                    query("quiet dishwasher models"),
                    query("dishwasher pump recall"),
                    query("unused third seed")
                ]
            }]})
        } else if req.prompt.contains("new queries for this lane") {
            self.refiner_prompts.lock().unwrap().push(req.prompt);
            self.refinements.lock().unwrap().remove(0)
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

/// Run one dependent lane. Returns its telemetry and the refiner prompts.
async fn run_staged(refinements: Vec<Value>) -> (Vec<Value>, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let exa = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().unwrap();
            let query = body["query"].as_str().unwrap();
            let slug = query.replace(|c: char| !c.is_alphanumeric(), "-");
            let results: Vec<Value> = (0..10)
                .map(|i| {
                    // Each page alone is longer than a whole refinement prompt may be.
                    let text = format!("Page {i} on {slug} reports a pump failure. ").repeat(500);
                    json!({"url": format!("https://{slug}-{i}.test/"), "title": "T", "text": text})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({ "results": results }))
        })
        .mount(&exa)
        .await;
    let llm = Arc::new(StagedLane {
        refinements: Mutex::new(refinements),
        refiner_prompts: Mutex::default(),
    });
    let deps = offline_deps(&settings, llm.clone(), &exa);
    let request = ReviewRunRequest {
        prompt: "quiet dishwasher".into(),
        max_urls: 10,
        max_agents: 1,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::General),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: Some("run".into()),
    };
    run_review(&request, &deps, None, true).await.unwrap();
    let log = settings.storage_path.join("run/retrieval_telemetry.jsonl");
    let events = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let prompts = llm.refiner_prompts.lock().unwrap().clone();
    (events, prompts)
}

fn refinement(status: &str, queries: &[&str]) -> Value {
    let queries: Vec<Value> = queries
        .iter()
        .map(|q| json!({"query": q, "rationale": "r", "purpose": "counterexample"}))
        .collect();
    json!({
        "status": status,
        "entities": ["Zephyr pump"],
        "unresolved_claims": ["The Zephyr pump fails in year two"],
        "queries": queries
    })
}

#[tokio::test]
async fn a_dependent_lane_reads_each_stage_before_it_plans_the_next() {
    let (events, prompts) = run_staged(vec![
        refinement(
            "continue",
            &["Dishwasher  pump recall", "Zephyr pump failure", "too many"],
        ),
        refinement("continue", &["Zephyr pump replacement cost"]),
    ])
    .await;

    let rounds: Vec<(u64, u64)> = events
        .iter()
        .filter(|e| e["event"] == "lane_round")
        .map(|e| {
            let count = |field: &str| e[field].as_u64().unwrap();
            (count("request_count"), count("selected_count"))
        })
        .collect();
    assert_eq!(rounds, [(2, 4), (1, 3), (1, 3)]);

    // A stage's searches start only after every page of the earlier stages was read.
    let order: Vec<u64> = events
        .iter()
        .filter(|e| e["event"] == "search" || e["event"] == "page_read")
        .map(|e| e["round"].as_u64().unwrap())
        .collect();
    assert!(order.is_sorted(), "{order:?}");
    let sent: Vec<&str> = events
        .iter()
        .filter(|e| e["event"] == "search")
        .map(|e| e["query"].as_str().unwrap())
        .collect();
    // The repeated query was dropped, and the stage's one search went to the next suggestion.
    assert_eq!(
        sent[2..],
        ["Zephyr pump failure", "Zephyr pump replacement cost"]
    );

    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].contains("- quiet dishwasher models\n- dishwasher pump recall"));
    assert!(prompts[0].contains("URL: https://quiet-dishwasher-models-0.test/"));
    assert!(!prompts[0].contains("Zephyr"));
    assert!(prompts[1].contains("- Zephyr pump failure"));
    assert!(prompts[1].contains("- The Zephyr pump fails in year two"));
    for prompt in &prompts {
        assert!(prompt.chars().count() < 20_000);
    }
}

#[tokio::test]
async fn a_dependent_lane_stops_when_its_goal_is_answered() {
    let (events, prompts) = run_staged(vec![refinement("adequate_support", &["one more"])]).await;
    assert_eq!(prompts.len(), 1);
    let done = events.iter().find(|e| e["event"] == "lane_done").unwrap();
    assert_eq!(done["stop_reason"], "adequate_support");
    assert_eq!(done["usable_evidence"], 4);
    assert_eq!(events.iter().filter(|e| e["event"] == "search").count(), 2);
}

#[tokio::test]
async fn a_dependent_lane_stops_when_a_middle_stage_yields_no_new_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);
    let exa = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().unwrap();
            let query = body["query"].as_str().unwrap();
            if query.contains("Zephyr") {
                return ResponseTemplate::new(200).set_body_json(json!({ "results": [] }));
            }
            let slug = query.replace(|c: char| !c.is_alphanumeric(), "-");
            let results: Vec<Value> = (0..4)
                .map(|i| {
                    let text = format!("Page {i} on {slug} reports a pump failure. ").repeat(40);
                    json!({"url": format!("https://{slug}-{i}.test/"), "title": "T", "text": text})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({ "results": results }))
        })
        .mount(&exa)
        .await;
    let llm = Arc::new(StagedLane {
        refinements: Mutex::new(vec![
            refinement("continue", &["Zephyr pump failure"]),
            refinement("continue", &["Should never run"]),
        ]),
        refiner_prompts: Mutex::default(),
    });
    let deps = offline_deps(&settings, llm.clone(), &exa);
    let request = ReviewRunRequest {
        prompt: "quiet dishwasher".into(),
        max_urls: 10,
        max_agents: 1,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::General),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: Some("run".into()),
    };
    run_review(&request, &deps, None, true).await.unwrap();

    let log = settings.storage_path.join("run/retrieval_telemetry.jsonl");
    let events: Vec<Value> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let done = events.iter().find(|e| e["event"] == "lane_done").unwrap();
    assert_eq!(done["stop_reason"], "no_readable_evidence");
    // Only the first refinement ran; stage 3 was skipped instead of re-planning from stale stage-1 pages.
    assert_eq!(llm.refiner_prompts.lock().unwrap().len(), 1);
}
