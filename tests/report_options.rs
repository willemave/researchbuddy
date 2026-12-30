//! Offline checks of the optional synthesis passes, which are off by default.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::run_review;

mod support;
use support::{offline_deps, offline_settings};

#[derive(Default)]
struct ReportLlm {
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl LlmRunner for ReportLlm {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        let prompt = req.prompt;
        let message = if prompt.contains("Design research lanes") {
            json!({"lanes": [{
                "name": "Noise", "goal": "Measure noise", "url_budget": 1,
                "execution_mode": "parallel",
                "seed_queries": [{"query": "dishwasher noise", "rationale": "r", "purpose": "general"}]
            }]})
        } else if prompt.contains("check citations") {
            // Confirm exact numbered statements were passed, including normalized catalog URLs.
            assert!(
                prompt.contains("1. Quiet at 42 dB. [S1]\n2. It never breaks. [S1]"),
                "unexpected citation check statements:\n{prompt}"
            );
            json!({"unsupported": [2]})
        } else if prompt.contains("last searches of a research run") {
            json!({"queries": [{"query": "dishwasher warranty", "rationale": "open gap"}]})
        } else if prompt.contains("distilled source cards") {
            json!({
                "summary": "s", "conflicts": [], "sources": [], "gaps": ["Warranty length"],
                "claims": [
                    {"claim": "Known", "source_ids": ["S1", "S2"], "evidence_type": "measurement", "caveat": null},
                    {"claim": "Invented", "source_ids": ["S77"], "evidence_type": "measurement", "caveat": null}
                ]
            })
        } else {
            let gap_page = if prompt.contains("Source ID: S2") {
                " Two years [S2]."
            } else {
                ""
            };
            json!({
                "executive_summary": "Quiet at 42 dB. [S1] It never breaks. https://a.test/noise",
                "sections": [{"heading": "Detail", "body_markdown": format!("Text.{gap_page}"), "source_ids": []}],
                "conflicts_and_caveats": [], "recommendation": "Buy it.", "gaps": []
            })
        };
        self.prompts.lock().unwrap().push(prompt);
        Ok(LlmResponse {
            message: message.to_string(),
            usage: LlmUsage::default(),
            thread_id: None,
        })
    }
}

async fn report(overrides: &[(&str, &str)]) -> (String, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), overrides);
    let exa = MockServer::start().await;
    for (query, url, text) in [
        (
            "dishwasher noise",
            "https://a.test/noise",
            "Measured 42 dB. ",
        ),
        (
            "dishwasher warranty",
            "https://b.test/warranty",
            "Two year warranty. ",
        ),
    ] {
        let hit: Value = json!({"url": url, "title": query, "text": text.repeat(30)});
        Mock::given(path("/search"))
            .and(body_partial_json(json!({"query": query})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [hit]})))
            .mount(&exa)
            .await;
    }
    let llm = Arc::new(ReportLlm::default());
    let deps = offline_deps(&settings, llm.clone(), &exa);
    let request = ReviewRunRequest {
        prompt: "quiet dishwasher".into(),
        max_urls: 1,
        max_agents: 1,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::General),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: None,
    };
    let result = run_review(&request, &deps, None, true).await.unwrap();
    let prompts = llm.prompts.lock().unwrap().clone();
    (result.synthesis_markdown, prompts)
}

#[tokio::test]
async fn optional_passes_are_off_by_default_and_invented_claims_are_dropped() {
    let (markdown, prompts) = report(&[]).await;
    assert!(!markdown.contains("not confirmed") && !markdown.contains("b.test"));
    // Plan, one lane and the report.
    assert_eq!(prompts.len(), 3);
    let final_prompt = prompts.last().unwrap();
    assert!(final_prompt.contains("Known [S1]") && !final_prompt.contains("Invented"));
    assert!(final_prompt.contains("Source ID: S1"));
}

#[tokio::test]
async fn citation_check_marks_the_unsupported_sentence() {
    let (markdown, _) = report(&[("SYNTHESIS_VERIFY_CITATIONS", "true")]).await;
    let summary = markdown.lines().nth(2).unwrap();
    assert_eq!(summary.matches("citation not confirmed").count(), 1);
    let (before, _) = summary.split_once("*(citation not confirmed)*").unwrap();
    assert!(before.contains("It never breaks"), "{summary}");
}

#[tokio::test]
async fn gap_closure_adds_sources_found_after_the_lanes() {
    let (markdown, _) = report(&[("SYNTHESIS_GAP_CLOSURE_ENABLED", "true")]).await;
    let (body, sources) = markdown.split_once("## Sources").unwrap();
    assert!(
        body.contains("https://b.test/warranty") && sources.contains("https://b.test/warranty")
    );
}
