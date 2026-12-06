//! End-to-end integration tests for ResearchBuddy CLI and workflow orchestration.

use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use assert_cmd::Command;
use async_trait::async_trait;
use predicates::prelude::*;
use serde_json::json;
use tokio::sync::Semaphore;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use researchbuddy::config::Settings;
use researchbuddy::constants::FOLLOWUP_MEMORY_FILENAME;
use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest, RunStatus};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::{
    answer_followup_question, load_followup_memory, run_review, NoopReporter, ReviewDeps,
};
use researchbuddy::providers::browser::{build_http_client, BrowserFetcher};
use researchbuddy::providers::search::{SearchBackend, SearchProvider};
use researchbuddy::storage::Storage;

struct MockLlmRunner {
    prompts_seen: Mutex<Vec<String>>,
}

impl MockLlmRunner {
    fn new() -> Self {
        Self {
            prompts_seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl LlmRunner for MockLlmRunner {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        self.prompts_seen.lock().unwrap().push(req.prompt.clone());
        let message = if req.prompt.contains("Design research lanes") {
            json!({
                "lanes": [
                    {
                        "name": "Acoustic Testing",
                        "goal": "Measure decibel output and real apartment noise",
                        "seed_queries": [
                            {"query": "Bosch 800 decibel measurement", "rationale": "Measured noise"},
                            {"query": "Bosch 800 apartment quiet review", "rationale": "Owner reports"}
                        ],
                        "url_budget": 4
                    },
                    {
                        "name": "Reliability & Drying",
                        "goal": "Evaluate CrystalDry and long-term failures",
                        "seed_queries": [
                            {"query": "Bosch 800 CrystalDry long term reliability", "rationale": "Durability"},
                            {"query": "Bosch 800 dishwasher complaints failures", "rationale": "Caveats"}
                        ],
                        "url_budget": 4
                    },
                    {
                        "name": "Miele Comparison",
                        "goal": "Compare against Miele G7000 series",
                        "seed_queries": [
                            {"query": "Bosch 800 vs Miele G7000 comparison", "rationale": "Head to head"},
                            {"query": "Miele G7000 warranty repair cost", "rationale": "Service cost"}
                        ],
                        "url_budget": 4
                    }
                ]
            })
            .to_string()
        } else if req.prompt.contains("Generate 2-4 new queries") {
            json!({
                "queries": [
                    {"query": "Bosch 800 rack layout tall plates complaint", "rationale": "Gap check"}
                ]
            })
            .to_string()
        } else if req
            .prompt
            .contains("distilled source cards for a single lane")
            || req.prompt.contains("multiple child summaries")
        {
            json!({
                "summary": "Bosch 800 runs at 42 dB and dries plastic well with CrystalDry; lower rack tine spacing is a recurring caveat.",
                "key_findings": [
                    "Measured at 42 dB in apartment testing.",
                    "CrystalDry zeolite drying handles plastics effectively."
                ],
                "sources": [
                    {"url": "https://appliances.test/bosch-800", "title": "Bosch 800 Review", "notes": "Measured 42 dB"}
                ],
                "gaps": ["Long-term zeolite component repair pricing beyond 5 years"]
            })
            .to_string()
        } else if req.prompt.contains("compact research summary material") {
            json!({
                "summary": "Bosch 800 is the standout quiet apartment dishwasher at 42 dB with strong plastic drying.",
                "key_findings": [
                    "Measured at 42 dB during wash cycles.",
                    "CrystalDry outperforms condensation drying on plastics.",
                    "Lower rack tine geometry can frustrate wide bowls."
                ],
                "recommendation": "Choose Bosch 800 for quiet apartments unless you prioritize Miele rack flexibility.",
                "sources": [
                    {"url": "https://appliances.test/bosch-800", "title": "Bosch 800 Review", "notes": "Acoustic measurements"}
                ],
                "gaps": ["Limited 10-year reliability data on newer revisions"]
            })
            .to_string()
        } else {
            "Based on the saved synthesis, the main caveat is tight lower rack tine spacing for wide bowls (https://appliances.test/bosch-800).".to_string()
        };

        Ok(LlmResponse {
            message,
            usage: LlmUsage {
                input_tokens: 120,
                output_tokens: 60,
                requests: 1,
                cached_input_tokens: 0,
            },
            thread_id: Some("mock-thread".into()),
        })
    }
}

struct NoopBrowser;

#[async_trait]
impl BrowserFetcher for NoopBrowser {
    async fn fetch_html(&self, _url: &str, _timeout_ms: u64, _headful: bool) -> Result<String> {
        anyhow::bail!("browser disabled in unit test")
    }
    async fn close(&self) {}
}

#[test]
fn cli_help_list_doctor_and_skills_dry_run_work() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("rb_home");

    Command::cargo_bin("researchbuddy")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("start"))
        .stdout(predicate::str::contains("followup"))
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("watch"))
        .stdout(predicate::str::contains("doctor"))
        .stdout(predicate::str::contains("list"));

    Command::cargo_bin("researchbuddy")
        .unwrap()
        .env("RESEARCHBUDDY_HOME", &home_dir)
        .args(["list", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[]"));

    Command::cargo_bin("researchbuddy")
        .unwrap()
        .env("RESEARCHBUDDY_HOME", &home_dir)
        .arg("status")
        .assert()
        .failure()
        .stdout(predicate::str::contains("No current run"));

    let tap_out = tmp.path().join("tap-repo");
    Command::cargo_bin("researchbuddy")
        .unwrap()
        .args([
            "tap",
            "export",
            "--output-dir",
            tap_out.to_str().unwrap(),
            "--github-owner",
            "example",
            "--source-repo",
            "researchbuddy",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Formula/researchbuddy.rb"));
    assert!(tap_out.join("Formula/researchbuddy.rb").exists());
}

#[tokio::test]
async fn full_review_workflow_and_followup_work_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env_map = HashMap::new();
    env_map.insert(
        "RESEARCHBUDDY_HOME".into(),
        tmp.path().to_string_lossy().to_string(),
    );
    env_map.insert("EXA_API_KEY".into(), "test-key".into());
    env_map.insert("YOUTUBE_MAX_VIDEOS".into(), "0".into());
    env_map.insert("PODCAST_MAX_EPISODES".into(), "0".into());
    env_map.insert("REFINEMENT_ROUNDS".into(), "1".into());
    let settings = Settings::from_env_map(&env_map);

    let storage = Storage::new(settings.database_path.clone());
    let llm = Arc::new(MockLlmRunner::new());
    let http_client = build_http_client().unwrap();

    // Mount real loopback HTTP servers for both Exa search and a static HTML target page
    // so this test exercises the entire search -> reconcile -> crawl -> extract -> refine -> synthesize -> followup flow offline.
    let html_server = MockServer::start().await;
    let html_url = format!("{}/bosch-800-static", html_server.uri());
    Mock::given(method("GET"))
        .and(path("/bosch-800-static"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/html; charset=utf-8")
                .set_body_string(
                    "<html><head><title>Bosch 800 Static Review</title></head><body><article>\
                     <h1>Bosch 800 Static Review</h1>\
                     <p>Independent apartment testing measured the Bosch 800 at 42 dB over 120 daily wash cycles with CrystalDry zeolite drying.</p>\
                     <p>However, the lower rack tines are a recurring complaint for wide bowls and deep pasta plates.</p>\
                     </article></body></html>",
                ),
        )
        .mount(&html_server)
        .await;

    let exa_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "costDollars": { "total": 0.007 },
            "results": [
                {
                    "url": "https://appliances.test/bosch-800",
                    "title": "Bosch 800 Review",
                    "text": "Measured at 42 dB during apartment tests. CrystalDry dries plastics reliably. However, lower rack tines feel narrow for wide bowls."
                },
                {
                    "url": html_url,
                    "title": "Bosch 800 Static Review"
                }
            ]
        })))
        .mount(&exa_server)
        .await;

    let search_provider = Arc::new(
        SearchProvider::new(
            http_client.clone(),
            SearchBackend::Exa {
                search_type: "auto".into(),
                user_location: "US".into(),
                highlight_characters: None,
            },
            "test-key".into(),
        )
        .with_endpoint(exa_server.uri()),
    );

    let deps = ReviewDeps {
        settings: settings.clone(),
        storage: storage.clone(),
        llm: llm.clone(),
        search_provider,
        search_semaphore: Arc::new(Semaphore::new(4)),
        http_client,
        browser: Arc::new(NoopBrowser),
        reporter: Arc::new(NoopReporter),
    };

    // Exercise full pipeline through lane planning, synthesis, DB status, and follow-up persistence.
    let request = ReviewRunRequest {
        prompt: "best quiet dishwasher for apartment review".into(),
        max_urls: 6,
        max_agents: 3,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::ProductReview),
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: None,
    };

    let result = run_review(&request, &deps, None, true).await.unwrap();
    assert!(result.synthesis_markdown.contains("Bosch 800"));
    assert!(result.synthesis_markdown.contains("## Key Findings"));
    assert!(result.synthesis_markdown.contains("## Bottom Line"));

    let run_record = storage.fetch_run(&result.run_id).unwrap().unwrap();
    assert_eq!(run_record.status, RunStatus::Completed);
    assert!(
        result.stats.fetched >= 2,
        "expected both provider-text and static-HTML URLs fetched, got {:?}",
        result.stats
    );
    assert!(run_record.output_dir.join("synthesis.md").exists());
    assert!(run_record
        .output_dir
        .join(FOLLOWUP_MEMORY_FILENAME)
        .exists());

    // Verify readable run dir naming format
    let dir_name = run_record
        .output_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(dir_name.contains("best-quiet-dishwasher-for-apartment-review"));

    // Verify zero-recrawl follow-up loading, discovery provenance preservation, and answering
    let synthesis_md = fs::read_to_string(run_record.output_dir.join("synthesis.md")).unwrap();
    let memory = load_followup_memory(
        &storage,
        &result.run_id,
        &run_record.output_dir,
        &run_record.prompt,
        &synthesis_md,
        &settings,
    )
    .unwrap();
    assert!(!memory.source_cards.is_empty());
    assert!(
        memory
            .source_cards
            .iter()
            .any(|c| !c.discoveries.is_empty()),
        "expected discovery provenance preserved on persisted source cards"
    );
    let answer = answer_followup_question(
        &memory,
        "What are the rack caveats?",
        &settings,
        llm.as_ref(),
        None,
    )
    .await
    .unwrap();
    assert!(answer.contains("lower rack"));
}

#[test]
fn config_loads_openclaw_secretref_and_hermes_env_in_priority_order() {
    use researchbuddy::config::load_agent_search_env;
    use researchbuddy::domain::SearchProviderName;

    let tmp = tempfile::tempdir().unwrap();
    let openclaw_dir = tmp.path().join(".openclaw");
    fs::create_dir_all(&openclaw_dir).unwrap();
    fs::write(
        openclaw_dir.join("openclaw.json"),
        serde_json::to_string(&json!({
            "tools": {
                "web": {
                    "search": {
                        "provider": "exa",
                        "exa": {
                            "apiKey": "secretref-env:CUSTOM_EXA_TOKEN",
                            "type": "lite"
                        }
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut env = HashMap::from([("CUSTOM_EXA_TOKEN".into(), "exa-secret-123".into())]);
    load_agent_search_env(tmp.path(), &mut env);

    let settings = Settings::from_env_map(&env);
    assert_eq!(
        settings.effective_search_provider(),
        SearchProviderName::Exa
    );
    assert_eq!(settings.search_provider_api_key(None), "exa-secret-123");
    assert_eq!(settings.exa_search_type, "lite");
}

#[test]
fn doctor_repair_marks_stale_in_progress_runs_failed() {
    use chrono::Utc;
    use researchbuddy::cli::doctor::repair_stale_runs;
    use researchbuddy::domain::{RunRecord, RunRuntimeRecord};

    let tmp = tempfile::tempdir().unwrap();
    let storage = Storage::new(tmp.path().join("state.db"));
    storage.init_db().unwrap();

    let now = Utc::now();
    storage
        .create_run(&RunRecord {
            run_id: "stale-1".into(),
            prompt: "stale run".into(),
            created_at: now,
            status: RunStatus::InProgress,
            max_urls: 10,
            max_agents: 2,
            headful: false,
            output_dir: tmp.path().join("stale-1"),
        })
        .unwrap();
    storage
        .upsert_run_runtime(&RunRuntimeRecord {
            run_id: "stale-1".into(),
            pid: Some(999_999), // nonexistent PID
            log_path: None,
            started_at: now,
            updated_at: now,
            finished_at: None,
            exit_code: None,
        })
        .unwrap();

    let repaired = repair_stale_runs(&storage);
    assert_eq!(repaired, 1);
    let updated = storage.fetch_run("stale-1").unwrap().unwrap();
    assert_eq!(updated.status, RunStatus::Failed);
}
