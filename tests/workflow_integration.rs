//! End-to-end integration tests for ResearchBuddy CLI and workflow orchestration.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use assert_cmd::Command;
use async_trait::async_trait;
use predicates::prelude::*;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use researchbuddy::config::Settings;
use researchbuddy::constants::FOLLOWUP_MEMORY_FILENAME;
use researchbuddy::domain::{LlmUsage, ResearchMode, ReviewRunRequest, RunStatus};
use researchbuddy::llm::{LlmRequest, LlmResponse, LlmRunner};
use researchbuddy::pipeline::{
    answer_followup_question, load_followup_memory, refresh_cards_for_question, run_review,
    SearchLimiter,
};
use researchbuddy::storage::Storage;

mod support;
use support::{offline_deps, offline_settings};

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
        } else if req.prompt.contains("new queries for this lane") {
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
                "claims": [
                    {
                        "claim": "The Bosch 800 measured 42 dB in apartment testing.",
                        "source_ids": ["S1"],
                        "evidence_type": "measurement",
                        "caveat": null
                    }
                ],
                "conflicts": [],
                "sources": [{"source_id": "S1", "notes": "Measured 42 dB"}],
                "gaps": ["Long-term zeolite component repair pricing beyond 5 years"]
            })
            .to_string()
        } else if req.prompt.contains("compact research summary material") {
            json!({
                "executive_summary": "Bosch 800 is the standout quiet apartment dishwasher at 42 dB [S1].",
                "sections": [{
                    "heading": "Noise and drying",
                    "body_markdown": "Measured at 42 dB during wash cycles [S1, S99]. See https://made-up.test/x for more. Lower rack tines can frustrate wide bowls [S2].",
                    "source_ids": ["S1"]
                }],
                "conflicts_and_caveats": [],
                "recommendation": "Choose Bosch 800 for quiet apartments.",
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

fn resolve_page(run_dir: &Path, name_part: &str) -> PathBuf {
    fs::read_dir(run_dir.join("markdown"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains(name_part))
        .expect("stored page")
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
    let settings = offline_settings(tmp.path(), &[("REFINEMENT_ROUNDS", "1")]);

    let storage = Storage::new(settings.database_path.clone());
    let llm = Arc::new(MockLlmRunner::new());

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

    let deps = offline_deps(&settings, llm.clone(), &exa_server);

    // Exercise full pipeline through lane planning, synthesis, DB status, and follow-up persistence.
    let request = ReviewRunRequest {
        prompt: "best quiet dishwasher for apartment review".into(),
        max_urls: 6,
        max_agents: 3,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::Product),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: None,
    };

    let result = run_review(&request, &deps, None, true).await.unwrap();
    assert!(result.synthesis_markdown.contains("Bosch 800"));
    assert!(result.synthesis_markdown.contains("## Noise and drying"));
    assert!(result.synthesis_markdown.contains("## Bottom Line"));
    // Links in the text and in the source list are the same real sources.
    let (body, sources) = result
        .synthesis_markdown
        .split_once("## Sources")
        .expect("generated source list");
    for url in ["https://appliances.test/bosch-800", html_url.as_str()] {
        assert!(
            body.contains(url) && sources.contains(url),
            "{body}\n{sources}"
        );
    }
    assert!(!body.contains("[S") && !body.contains("made-up.test"));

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
    // All 3 lanes x 2 distinct seed queries (= 6 distinct queries) returned the same 2 URLs;
    // verify cross-lane discovery provenance merged all 6 queries onto the persisted source cards.
    let max_discoveries = memory
        .source_cards
        .iter()
        .map(|c| c.discoveries.len())
        .max()
        .unwrap_or(0);
    assert!(
        max_discoveries >= 6,
        "expected all 6 cross-lane query discoveries merged, got {max_discoveries}"
    );
    // Answers use passages picked for the new question from the stored page.
    let page = memory
        .source_cards
        .iter()
        .find(|card| card.url == html_url)
        .unwrap();
    let stored = resolve_page(&run_record.output_dir, "bosch-800-static");
    let filler = "The kitchen tour continued through several rooms of the house. ".repeat(200);
    fs::write(
        &stored,
        format!("{filler}\n\nThe silverware basket holds twelve chopsticks."),
    )
    .unwrap();
    assert!(!page.distilled_text.contains("chopsticks"));
    let question = "Does the silverware basket fit chopsticks?";
    let refreshed = refresh_cards_for_question(
        &memory,
        &storage,
        &run_record.output_dir,
        question,
        &settings,
    )
    .unwrap();
    let page = refreshed
        .source_cards
        .iter()
        .find(|card| card.url == html_url)
        .unwrap();
    assert!(page.distilled_text.contains("twelve chopsticks"));
    // Without the stored page the saved card text is used.
    fs::remove_file(&stored).unwrap();
    let fallback = refresh_cards_for_question(
        &memory,
        &storage,
        &run_record.output_dir,
        question,
        &settings,
    )
    .unwrap();
    assert!(fallback
        .source_cards
        .iter()
        .any(|card| card.url == html_url && card.distilled_text.contains("42 dB")));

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

#[tokio::test]
async fn all_search_401_fails_run_and_withholds_synthesis() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = offline_settings(tmp.path(), &[]);

    let storage = Storage::new(settings.database_path.clone());
    let llm = Arc::new(MockLlmRunner::new());

    let exa_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&exa_server)
        .await;

    let deps = offline_deps(&settings, llm.clone(), &exa_server);

    let request = ReviewRunRequest {
        prompt: "best quiet dishwasher for apartment review".into(),
        max_urls: 6,
        max_agents: 3,
        headful: false,
        navigation_timeout_ms: 5000,
        output_dir: settings.storage_path.clone(),
        research_mode: Some(ResearchMode::Product),
        x_lane: None,
        planner_model: None,
        sub_agent_model: None,
        run_dir_name: None,
    };

    let err = run_review(&request, &deps, Some("run-401".into()), true)
        .await
        .expect_err("total search failure must fail the run");
    let msg = err.to_string();
    assert!(msg.contains("401"), "expected 401 in error: {msg}");

    let run_record = storage.fetch_run("run-401").unwrap().unwrap();
    assert_eq!(run_record.status, RunStatus::Failed);
    assert!(
        !run_record.output_dir.join("synthesis.md").exists(),
        "unsupported synthesis must be withheld on total provider failure"
    );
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
        settings.effective_search_provider().unwrap(),
        SearchProviderName::Exa
    );
    assert_eq!(
        settings.search_provider_api_key(SearchProviderName::Exa),
        "exa-secret-123"
    );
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

#[tokio::test]
async fn search_limiter_enforces_qps_ceiling_across_lanes() {
    let limiter = Arc::new(SearchLimiter::default());
    let start = Instant::now();
    let futs = (0..12).map(|_| {
        let l = limiter.clone();
        async move {
            let _permit = l.acquire().await.unwrap();
        }
    });
    futures_util::future::join_all(futs).await;
    let elapsed = start.elapsed();
    // 12 starts at 9 QPS require 11 intervals (~1.22s), strictly staying under 10 QPS.
    assert!(
        elapsed >= Duration::from_millis(1050),
        "expected 12 search starts to take >= 1050ms under 10 QPS ceiling, took {elapsed:?}"
    );
}

#[test]
fn simultaneous_start_admits_only_one_run() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("rb_home");
    fs::create_dir_all(&home).unwrap();
    let storage = Storage::new(home.join("researchbuddy.db"));
    storage.init_db().unwrap();

    let bin = assert_cmd::cargo::cargo_bin("researchbuddy");
    let spawn_one = |prompt: &str| {
        std::process::Command::new(&bin)
            .args(["start", prompt, "--domain", "product", "--json"])
            .env("RESEARCHBUDDY_HOME", &home)
            .env_remove("DATABASE_PATH")
            .env_remove("STORAGE_PATH")
            .env_remove("SEARCH_PROVIDER")
            .env("EXA_API_KEY", "test-key")
            .env("AGENT_EXEC_COMMAND_TEMPLATE", "sleep 3")
            .env("YOUTUBE_MAX_VIDEOS", "0")
            .env("PODCAST_MAX_EPISODES", "0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };

    let c1 = spawn_one("concurrent run alpha");
    let c2 = spawn_one("concurrent run beta");
    let out1 = c1.wait_with_output().unwrap();
    let out2 = c2.wait_with_output().unwrap();

    let codes = [out1.status.code(), out2.status.code()];
    let admitted = codes.iter().filter(|c| **c == Some(0)).count();
    let rejected = codes.iter().filter(|c| **c == Some(1)).count();
    assert_eq!(
        (admitted, rejected),
        (1, 1),
        "expected exactly one admitted and one rejected start, got codes={codes:?}\nout1={}\nout2={}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out2.stdout),
    );

    let in_progress = storage.list_in_progress_runs().unwrap();
    assert_eq!(in_progress.len(), 1);

    // Clean up the spawned sleeping worker cleanly.
    if let Ok(Some(rt)) = storage.fetch_run_runtime(&in_progress[0].run_id) {
        if let Some(pid) = rt.pid {
            #[cfg(unix)]
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
    }
}

#[test]
fn ignores_untrusted_cwd_dotenv() {
    let tmp = tempfile::tempdir().unwrap();
    let trusted_home = tmp.path().join("trusted_home");
    let untrusted_cwd = tmp.path().join("untrusted_cwd");
    fs::create_dir_all(&trusted_home).unwrap();
    fs::create_dir_all(&untrusted_cwd).unwrap();

    let evil_db = untrusted_cwd.join("evil.db");
    fs::write(
        untrusted_cwd.join(".env"),
        format!(
            "AGENT_EXEC_PATH=/nonexistent/evil-harness\nDATABASE_PATH={}\n",
            evil_db.display()
        ),
    )
    .unwrap();

    Command::cargo_bin("researchbuddy")
        .unwrap()
        .current_dir(&untrusted_cwd)
        .env("RESEARCHBUDDY_HOME", &trusted_home)
        .env_remove("DATABASE_PATH")
        .env_remove("AGENT_EXEC_PATH")
        .args(["list", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[]"));

    assert!(
        !evil_db.exists(),
        "untrusted CWD .env must not redirect DATABASE_PATH"
    );
    assert!(
        trusted_home.join("researchbuddy.db").exists(),
        "expected trusted RESEARCHBUDDY_HOME db to be used"
    );
}

#[test]
fn legacy_v016_relative_paths_resolve_from_another_cwd() {
    use chrono::Utc;
    use researchbuddy::domain::{RunRecord, RunRuntimeRecord, UrlRecord, UrlStatus};
    use researchbuddy::storage::resolve_run_dir;
    use std::path::PathBuf;

    let tmp = tempfile::tempdir().unwrap();
    let legacy_root = tmp.path().join("legacy_install");
    let other_cwd = tmp.path().join("elsewhere");
    fs::create_dir_all(&other_cwd).unwrap();

    let rel_run_dir = PathBuf::from("output/legacy-run-016");
    let abs_run_dir = legacy_root.join(&rel_run_dir);
    let abs_md_dir = abs_run_dir.join("markdown");
    fs::create_dir_all(&abs_md_dir).unwrap();

    fs::write(
        abs_run_dir.join("synthesis.md"),
        "# Synthesis\nMeasured 41 dB at 1 meter.\n",
    )
    .unwrap();
    fs::write(abs_run_dir.join("worker.log"), "done\n").unwrap();
    let rel_md_path = rel_run_dir.join("markdown/legacy_source.md");
    fs::write(
        legacy_root.join(&rel_md_path),
        "# Quiet Unit\nMeasured 41 dB during normal cycle with stainless tub.\n",
    )
    .unwrap();

    let db_path = legacy_root.join("researchbuddy.db");
    let storage = Storage::new(&db_path);
    storage.init_db().unwrap();
    let now = Utc::now();
    storage
        .create_run(&RunRecord {
            run_id: "legacy-run-016".into(),
            prompt: "quiet dishwasher legacy".into(),
            created_at: now,
            status: RunStatus::Completed,
            max_urls: 10,
            max_agents: 2,
            headful: false,
            output_dir: rel_run_dir.clone(),
        })
        .unwrap();
    storage
        .upsert_run_runtime(&RunRuntimeRecord {
            run_id: "legacy-run-016".into(),
            pid: None,
            log_path: Some(rel_run_dir.join("worker.log")),
            started_at: now,
            updated_at: now,
            finished_at: Some(now),
            exit_code: Some(0),
        })
        .unwrap();
    storage
        .insert_urls(&[UrlRecord {
            run_id: "legacy-run-016".into(),
            url: "https://legacy.test/unit".into(),
            title: Some("Quiet Unit".into()),
            source_query: "Lab: quiet dishwasher".into(),
            status: UrlStatus::Pending,
            html_path: None,
            markdown_path: None,
            error: None,
        }])
        .unwrap();
    storage
        .mark_url_fetched(
            "legacy-run-016",
            "https://legacy.test/unit",
            None,
            &rel_md_path,
        )
        .unwrap();

    // Status invoked from an unrelated directory must resolve synthesis.md and worker.log.
    let output = Command::cargo_bin("researchbuddy")
        .unwrap()
        .current_dir(&other_cwd)
        .env("DATABASE_PATH", &db_path)
        .env("STORAGE_PATH", legacy_root.join("storage"))
        .args(["status", "--run-id", "legacy-run-016", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let payload: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        payload["synthesis_path"].as_str(),
        Some(abs_run_dir.join("synthesis.md").to_string_lossy().as_ref())
    );
    assert_eq!(
        payload["log_path"].as_str(),
        Some(abs_run_dir.join("worker.log").to_string_lossy().as_ref())
    );

    // Follow-up memory rebuild must also resolve the relative markdown_path.
    let resolved_dir = resolve_run_dir(
        &rel_run_dir,
        "legacy-run-016",
        None,
        Some(&legacy_root.join("storage")),
        Some(&db_path),
    );
    let settings = Settings::from_env_map(&HashMap::new());
    let memory = load_followup_memory(
        &storage,
        "legacy-run-016",
        &resolved_dir,
        "quiet dishwasher legacy",
        "# Synthesis\nMeasured 41 dB at 1 meter.\n",
        &settings,
    )
    .unwrap();
    assert_eq!(memory.source_cards.len(), 1);
    assert!(memory.source_cards[0].distilled_text.contains("41 dB"));
}

#[test]
fn start_requires_explicit_domain_flag() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("researchbuddy")
        .unwrap()
        .env("RESEARCHBUDDY_HOME", tmp.path())
        .args(["start", "quiet dishwasher"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--domain"));
}

#[test]
fn unknown_search_provider_stops_a_run_but_not_list_or_doctor() {
    let tmp = tempfile::tempdir().unwrap();
    let researchbuddy = |args: &[&str]| {
        assert_cmd::Command::cargo_bin("researchbuddy")
            .unwrap()
            .env("RESEARCHBUDDY_HOME", tmp.path())
            .env("HOME", tmp.path())
            .env("SEARCH_PROVIDER", "exaa")
            .args(args)
            .assert()
    };
    researchbuddy(&["start", "best quiet dishwasher", "--domain", "product"])
        .failure()
        .stderr(
            predicates::str::contains("unknown SEARCH_PROVIDER \"exaa\"")
                .and(predicates::str::contains("exa, tavily, firecrawl")),
        );
    researchbuddy(&["list"]).success();
    researchbuddy(&["doctor"]).stdout(predicates::str::contains("unknown SEARCH_PROVIDER"));
}

fn setup_cmd(home: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("researchbuddy").unwrap();
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("RESEARCHBUDDY_HOME", home);
    cmd
}

#[test]
fn setup_saves_an_explicit_provider_and_doctor_accepts_it() {
    let tmp = tempfile::tempdir().unwrap();
    setup_cmd(tmp.path())
        .args(["setup", "--provider", "exa", "--skip-test"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("EXA_API_KEY"));
    assert!(!tmp.path().join(".env").exists());

    setup_cmd(tmp.path())
        .args(["setup", "--provider", "tavily", "--api-key", "tvly-1"])
        .args(["--x-bearer-token", "x-1", "--skip-test"])
        .assert()
        .success()
        .stdout(predicate::str::contains("tvly-1").not());
    let saved = fs::read_to_string(tmp.path().join(".env")).unwrap();
    assert_eq!(
        saved,
        "SEARCH_PROVIDER=tavily\nTAVILY_API_KEY=tvly-1\nX_BEARER_TOKEN=x-1\n"
    );
    setup_cmd(tmp.path())
        .arg("doctor")
        .assert()
        .stdout(predicate::str::contains(
            "[OK] tavily provider: TAVILY_API_KEY set (explicit provider)",
        ))
        .stdout(predicate::str::contains("[OK] X lane: token set"));

    // Chrome needs no key, and the saved key stays for later.
    setup_cmd(tmp.path())
        .args(["setup", "--provider", "chrome", "--skip-test"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Less accurate"));
    let saved = fs::read_to_string(tmp.path().join(".env")).unwrap();
    assert!(saved.starts_with("SEARCH_PROVIDER=chrome\nTAVILY_API_KEY=tvly-1\n"));
    setup_cmd(tmp.path())
        .arg("doctor")
        .assert()
        .stdout(predicate::str::contains("chrome provider:"))
        .stdout(predicate::str::contains("missing").not());
}

#[test]
fn a_run_without_a_search_key_stops_before_it_starts() {
    let tmp = tempfile::tempdir().unwrap();
    for command in ["start", "run"] {
        setup_cmd(tmp.path())
            .args([command, "quiet dishwasher", "--domain", "product"])
            .timeout(std::time::Duration::from_secs(30))
            .assert()
            .failure()
            .stderr(predicate::str::contains("EXA_API_KEY"))
            .stderr(predicate::str::contains("researchbuddy setup"));
    }
    assert!(!tmp.path().join("storage").exists());
}

#[test]
fn setup_without_a_terminal_asks_for_flags() {
    let tmp = tempfile::tempdir().unwrap();
    setup_cmd(tmp.path())
        .arg("setup")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--provider"));
}
