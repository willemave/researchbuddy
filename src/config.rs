//! Application settings with layered env, .env, Hermes, and OpenClaw discovery.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Result};
use serde_json::Value;

use crate::constants::{default_data_dir, expand_tilde, APP_NAME, APP_VERSION};
use crate::domain::{SearchProviderName, XLaneSize};

/// What an environment variable with a fixed set of values says. A typo is kept so commands
/// that need the value can report it, while `status`, `list` and `doctor` still work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvChoice<T> {
    Unset,
    Explicit(T),
    Unknown(String),
}

impl<T> EnvChoice<T> {
    fn read(env: &HashMap<String, String>, key: &str, parse: fn(&str) -> Option<T>) -> Self {
        match get_str(env, key) {
            None => Self::Unset,
            Some(raw) => parse(&raw).map_or(Self::Unknown(raw), Self::Explicit),
        }
    }
}

pub type SearchProviderSetting = EnvChoice<SearchProviderName>;

#[derive(Debug, Clone)]
pub struct Settings {
    pub app_name: String,
    pub app_version: String,

    // Storage
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub storage_path: PathBuf,

    // Search providers & retrieval
    pub search_provider: SearchProviderSetting,
    pub search_num_results: usize,
    pub search_min_results_per_query: usize,
    pub search_query_budget: usize,
    pub search_query_budget_per_lane: usize,
    /// Replaces `search_query_budget` when Chrome does the searching.
    pub chrome_search_query_budget: usize,
    pub initial_search_queries_per_lane: usize,
    pub semantic_dedupe_enabled: bool,
    pub semantic_query_similarity_threshold: f64,
    pub semantic_lane_similarity_threshold: f64,
    pub semantic_card_mmr_lambda: f64,

    pub exa_api_key: String,
    pub exa_search_type: String,
    pub exa_user_location: String,
    pub exa_max_characters: usize,
    pub exa_contents_mode: String,

    pub tavily_api_key: String,
    pub tavily_search_depth: String,
    pub tavily_topic: String,
    pub tavily_auto_parameters: bool,
    pub tavily_max_results: usize,

    pub firecrawl_api_key: String,
    pub firecrawl_country: String,
    pub firecrawl_location: Option<String>,

    // LLM harness
    pub default_model: String,
    pub planner_model: String,
    pub refiner_model: String,
    pub synthesizer_model: String,
    pub agent_timeout_seconds: u64,
    pub agent_exec_path: String,
    pub agent_exec_candidates: Vec<String>,
    pub agent_exec_command_template: String,
    pub agent_exec_sandbox: String,
    pub agent_exec_sandbox_explicit: bool,
    pub agent_exec_model_reasoning_effort: String,
    pub agent_exec_model_reasoning_effort_explicit: bool,
    pub agent_exec_extra_args: Vec<String>,
    pub codex_exec_path: Option<String>,
    pub codex_exec_sandbox: Option<String>,
    pub codex_exec_model_reasoning_effort: Option<String>,
    pub codex_exec_extra_args: Option<Vec<String>>,

    // Logging
    pub log_level: String,

    // Crawling & budgets
    pub max_urls: usize,
    pub max_agents: usize,
    pub headful: bool,
    pub navigation_timeout_ms: u64,
    pub crawl_concurrency_per_lane: usize,
    pub seed_query_budget_ratio: f64,
    pub refinement_rounds: usize,

    // X
    pub x_lane_size: EnvChoice<XLaneSize>,
    pub x_bearer_token: String,

    // Reddit & Hacker News
    pub reddit_search_enabled: bool,
    pub hn_search_enabled: bool,
    pub reddit_client_id: Option<String>,
    pub reddit_client_secret: Option<String>,
    pub reddit_user_agent: String,
    pub reddit_post_limit: usize,
    pub reddit_comment_limit: usize,
    pub reddit_comment_max_chars: usize,

    // PDF
    pub pdf_model_name: String,
    pub pdf_max_bytes: usize,
    pub pdf_input_max_chars: usize,
    pub pdf_summary_max_chars: usize,

    // Query shaping
    pub query_shaping_enabled: bool,
    pub query_shaping_suffix: String,

    // YouTube + Whisper
    pub youtube_max_videos: usize,
    pub whisper_model: String,
    pub youtube_summarize_transcripts: bool,
    pub youtube_summary_model: String,
    pub youtube_summary_concurrency: usize,
    pub youtube_transcript_max_chars: usize,
    pub youtube_ingest_timeout_seconds: u64,

    // Podcasts + Whisper
    pub podcast_max_episodes: usize,
    pub podcast_summarize_transcripts: bool,
    pub podcast_summary_model: String,
    pub podcast_summary_concurrency: usize,
    pub podcast_transcript_max_chars: usize,
    pub podcast_ingest_timeout_seconds: u64,

    // Markdown & synthesis token budgets
    pub evidence_max_chars: usize,
    pub synthesis_merge_target_tokens: usize,
    pub synthesis_merge_hard_max_tokens: usize,
    pub synthesis_merge_max_children: usize,
    pub synthesis_merge_max_sources: usize,
    pub synthesis_final_target_tokens: usize,
    pub synthesis_final_hard_max_tokens: usize,
    pub synthesis_final_max_sources: usize,
    /// Mark report statements that a fast model finds unsupported by their cited passages.
    pub synthesis_verify_citations: bool,
    /// Search once more for the gaps left after lane synthesis.
    pub synthesis_gap_closure_enabled: bool,
}

impl Settings {
    pub fn load() -> Self {
        let env_map = build_layered_env(dirs::home_dir().as_deref());
        Self::from_env_map(&env_map)
    }

    pub fn from_env_map(env: &HashMap<String, String>) -> Self {
        let data_dir = env
            .get("RESEARCHBUDDY_HOME")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(expand_tilde)
            .unwrap_or_else(default_data_dir);

        let database_path = get_str(env, "DATABASE_PATH")
            .map(|s| expand_tilde(&s))
            .unwrap_or_else(|| data_dir.join("researchbuddy.db"));
        let storage_path = get_str(env, "STORAGE_PATH")
            .map(|s| expand_tilde(&s))
            .unwrap_or_else(|| data_dir.join("storage"));

        let search_provider =
            SearchProviderSetting::read(env, "SEARCH_PROVIDER", SearchProviderName::parse);

        let exa_api_key = get_str(env, "EXA_API_KEY").unwrap_or_default();
        let tavily_api_key = get_str(env, "TAVILY_API_KEY").unwrap_or_default();
        let firecrawl_api_key = get_str(env, "FIRECRAWL_API_KEY").unwrap_or_default();

        // Empty default_model defers model selection to the installed local harness
        // (codex / claude / amp) unless explicitly configured by env or CLI flags.
        let default_model = get_str(env, "DEFAULT_MODEL").unwrap_or_default();

        Self {
            app_name: APP_NAME.to_string(),
            app_version: APP_VERSION.to_string(),
            data_dir,
            database_path,
            storage_path,

            search_provider,
            search_num_results: get_usize(env, "SEARCH_NUM_RESULTS", 10, 1, 100),
            search_min_results_per_query: get_usize(
                env,
                "SEARCH_MIN_RESULTS_PER_QUERY",
                10,
                1,
                100,
            ),
            search_query_budget: get_usize(env, "SEARCH_QUERY_BUDGET", 40, 1, 200),
            search_query_budget_per_lane: get_usize(env, "SEARCH_QUERY_BUDGET_PER_LANE", 5, 1, 20),
            chrome_search_query_budget: get_usize(env, "CHROME_SEARCH_QUERY_BUDGET", 15, 2, 40),
            initial_search_queries_per_lane: get_usize(
                env,
                "INITIAL_SEARCH_QUERIES_PER_LANE",
                3,
                1,
                10,
            ),
            semantic_dedupe_enabled: get_bool(env, "SEMANTIC_DEDUPE_ENABLED", true),
            semantic_query_similarity_threshold: get_f64(
                env,
                "SEMANTIC_QUERY_SIMILARITY_THRESHOLD",
                0.82,
                0.0,
                1.0,
            ),
            semantic_lane_similarity_threshold: get_f64(
                env,
                "SEMANTIC_LANE_SIMILARITY_THRESHOLD",
                0.78,
                0.0,
                1.0,
            ),
            semantic_card_mmr_lambda: get_f64(env, "SEMANTIC_CARD_MMR_LAMBDA", 0.72, 0.0, 1.0),

            exa_api_key,
            exa_search_type: get_str(env, "EXA_SEARCH_TYPE").unwrap_or_else(|| "auto".to_string()),
            exa_user_location: get_str(env, "EXA_USER_LOCATION")
                .unwrap_or_else(|| "US".to_string()),
            exa_max_characters: get_usize(env, "EXA_MAX_CHARACTERS", 4000, 500, 50000),
            exa_contents_mode: get_str(env, "EXA_CONTENTS_MODE")
                .unwrap_or_else(|| "text".to_string()),

            tavily_api_key,
            tavily_search_depth: get_str(env, "TAVILY_SEARCH_DEPTH")
                .unwrap_or_else(|| "basic".to_string()),
            tavily_topic: get_str(env, "TAVILY_TOPIC").unwrap_or_else(|| "general".to_string()),
            tavily_auto_parameters: get_bool(env, "TAVILY_AUTO_PARAMETERS", false),
            tavily_max_results: get_usize(env, "TAVILY_MAX_RESULTS", 20, 1, 20),

            firecrawl_api_key,
            firecrawl_country: get_str(env, "FIRECRAWL_COUNTRY")
                .unwrap_or_else(|| "US".to_string()),
            firecrawl_location: get_str(env, "FIRECRAWL_LOCATION")
                .or_else(|| Some("United States".to_string())),

            planner_model: get_str(env, "PLANNER_MODEL").unwrap_or_else(|| default_model.clone()),
            refiner_model: get_str(env, "REFINER_MODEL").unwrap_or_else(|| default_model.clone()),
            synthesizer_model: get_str(env, "SYNTHESIZER_MODEL")
                .unwrap_or_else(|| default_model.clone()),
            pdf_model_name: get_str(env, "PDF_MODEL_NAME").unwrap_or_else(|| default_model.clone()),
            youtube_summary_model: get_str(env, "YOUTUBE_SUMMARY_MODEL")
                .unwrap_or_else(|| default_model.clone()),
            podcast_summary_model: get_str(env, "PODCAST_SUMMARY_MODEL")
                .unwrap_or_else(|| default_model.clone()),
            default_model,
            agent_timeout_seconds: get_u64(env, "AGENT_TIMEOUT_SECONDS", 120, 10, 1800),
            agent_exec_path: get_str(env, "AGENT_EXEC_PATH").unwrap_or_default(),
            agent_exec_candidates: get_list(env, "AGENT_EXEC_CANDIDATES")
                .unwrap_or_else(|| vec!["codex".into(), "claude".into(), "amp".into()]),
            agent_exec_command_template: get_str(env, "AGENT_EXEC_COMMAND_TEMPLATE")
                .unwrap_or_default(),
            agent_exec_sandbox: get_str(env, "AGENT_EXEC_SANDBOX")
                .unwrap_or_else(|| "read-only".to_string()),
            agent_exec_sandbox_explicit: get_str(env, "AGENT_EXEC_SANDBOX").is_some(),
            agent_exec_model_reasoning_effort: get_str(env, "AGENT_EXEC_MODEL_REASONING_EFFORT")
                .unwrap_or_else(|| "low".to_string()),
            agent_exec_model_reasoning_effort_explicit: get_str(
                env,
                "AGENT_EXEC_MODEL_REASONING_EFFORT",
            )
            .is_some(),
            agent_exec_extra_args: get_list(env, "AGENT_EXEC_EXTRA_ARGS").unwrap_or_default(),
            codex_exec_path: get_str(env, "CODEX_EXEC_PATH"),
            codex_exec_sandbox: get_str(env, "CODEX_EXEC_SANDBOX"),
            codex_exec_model_reasoning_effort: get_str(env, "CODEX_EXEC_MODEL_REASONING_EFFORT"),
            codex_exec_extra_args: get_list(env, "CODEX_EXEC_EXTRA_ARGS"),

            log_level: get_str(env, "LOG_LEVEL").unwrap_or_else(|| "INFO".to_string()),

            max_urls: get_usize(env, "MAX_URLS", 100, 1, 1000),
            max_agents: get_usize(env, "MAX_AGENTS", 10, 1, 25),
            headful: get_bool(env, "HEADFUL", true),
            navigation_timeout_ms: get_u64(env, "NAVIGATION_TIMEOUT_MS", 20000, 1000, 120000),
            crawl_concurrency_per_lane: get_usize(env, "CRAWL_CONCURRENCY_PER_LANE", 6, 1, 20),
            seed_query_budget_ratio: get_f64(env, "SEED_QUERY_BUDGET_RATIO", 0.4, 0.1, 0.9),
            refinement_rounds: get_usize(env, "REFINEMENT_ROUNDS", 3, 1, 6),

            x_lane_size: EnvChoice::read(env, "X_LANE_SIZE", XLaneSize::parse),
            x_bearer_token: resolve_x_token_in_env(env)
                .map(|(_, token)| token)
                .unwrap_or_default(),

            reddit_search_enabled: get_bool(env, "REDDIT_SEARCH_ENABLED", true),
            hn_search_enabled: get_bool(env, "HN_SEARCH_ENABLED", true),
            reddit_client_id: get_str(env, "REDDIT_CLIENT_ID"),
            reddit_client_secret: get_str(env, "REDDIT_CLIENT_SECRET"),
            reddit_user_agent: get_str(env, "REDDIT_USER_AGENT")
                .unwrap_or_else(|| "researchbuddy/0.2".to_string()),
            reddit_post_limit: get_usize(env, "REDDIT_POST_LIMIT", 10, 1, 50),
            reddit_comment_limit: get_usize(env, "REDDIT_COMMENT_LIMIT", 10, 1, 50),
            reddit_comment_max_chars: get_usize(env, "REDDIT_COMMENT_MAX_CHARS", 500, 100, 2000),

            pdf_max_bytes: get_usize(env, "PDF_MAX_BYTES", 20_000_000, 1, 200_000_000),
            pdf_input_max_chars: get_usize(env, "PDF_INPUT_MAX_CHARS", 40_000, 1000, 200_000),
            pdf_summary_max_chars: get_usize(env, "PDF_SUMMARY_MAX_CHARS", 6000, 500, 20000),

            query_shaping_enabled: get_bool(env, "QUERY_SHAPING_ENABLED", true),
            query_shaping_suffix: get_str(env, "QUERY_SHAPING_SUFFIX").unwrap_or_else(|| {
                r#"forum OR reddit OR discussion OR blog OR "hands on""#.to_string()
            }),

            youtube_max_videos: get_usize(env, "YOUTUBE_MAX_VIDEOS", 6, 0, 10),
            whisper_model: get_str(env, "WHISPER_MODEL").unwrap_or_else(|| "base".to_string()),
            youtube_summarize_transcripts: get_bool(env, "YOUTUBE_SUMMARIZE_TRANSCRIPTS", true),
            youtube_summary_concurrency: get_usize(env, "YOUTUBE_SUMMARY_CONCURRENCY", 3, 1, 10),
            youtube_transcript_max_chars: get_usize(
                env,
                "YOUTUBE_TRANSCRIPT_MAX_CHARS",
                2500,
                500,
                20000,
            ),
            youtube_ingest_timeout_seconds: get_u64(
                env,
                "YOUTUBE_INGEST_TIMEOUT_SECONDS",
                45,
                5,
                600,
            ),

            podcast_max_episodes: get_usize(env, "PODCAST_MAX_EPISODES", 4, 0, 10),
            podcast_summarize_transcripts: get_bool(env, "PODCAST_SUMMARIZE_TRANSCRIPTS", true),
            podcast_summary_concurrency: get_usize(env, "PODCAST_SUMMARY_CONCURRENCY", 3, 1, 10),
            podcast_transcript_max_chars: get_usize(
                env,
                "PODCAST_TRANSCRIPT_MAX_CHARS",
                2500,
                500,
                20000,
            ),
            podcast_ingest_timeout_seconds: get_u64(
                env,
                "PODCAST_INGEST_TIMEOUT_SECONDS",
                90,
                5,
                900,
            ),

            evidence_max_chars: get_usize(env, "EVIDENCE_MAX_CHARS", 3600, 200, 20_000),
            synthesis_merge_target_tokens: get_usize(
                env,
                "SYNTHESIS_MERGE_TARGET_TOKENS",
                180_000,
                1000,
                200_000,
            ),
            synthesis_merge_hard_max_tokens: get_usize(
                env,
                "SYNTHESIS_MERGE_HARD_MAX_TOKENS",
                200_000,
                2000,
                250_000,
            ),
            synthesis_merge_max_children: get_usize(env, "SYNTHESIS_MERGE_MAX_CHILDREN", 4, 2, 16),
            synthesis_merge_max_sources: get_usize(env, "SYNTHESIS_MERGE_MAX_SOURCES", 40, 1, 200),
            synthesis_final_target_tokens: get_usize(
                env,
                "SYNTHESIS_FINAL_TARGET_TOKENS",
                180_000,
                2000,
                250_000,
            ),
            synthesis_final_hard_max_tokens: get_usize(
                env,
                "SYNTHESIS_FINAL_HARD_MAX_TOKENS",
                200_000,
                4000,
                400_000,
            ),
            synthesis_final_max_sources: get_usize(env, "SYNTHESIS_FINAL_MAX_SOURCES", 100, 1, 400),
            synthesis_verify_citations: get_bool(env, "SYNTHESIS_VERIFY_CITATIONS", false),
            synthesis_gap_closure_enabled: get_bool(env, "SYNTHESIS_GAP_CLOSURE_ENABLED", false),
        }
    }

    pub fn detect_search_provider_from_keys(&self) -> Option<SearchProviderName> {
        SearchProviderName::WITH_KEY
            .into_iter()
            .find(|provider| !self.search_provider_api_key(*provider).is_empty())
    }

    pub fn effective_search_provider(&self) -> Result<SearchProviderName> {
        match &self.search_provider {
            SearchProviderSetting::Explicit(name) => Ok(*name),
            SearchProviderSetting::Unset => Ok(self
                .detect_search_provider_from_keys()
                .unwrap_or(SearchProviderName::Exa)),
            SearchProviderSetting::Unknown(raw) => bail!(
                "unknown SEARCH_PROVIDER {raw:?}; expected one of: {}",
                SearchProviderName::ALL.map(|p| p.as_str()).join(", ")
            ),
        }
    }

    /// The provider to search with, once its key is set. Without web search a report would rest on
    /// Reddit and Hacker News alone.
    pub fn ready_search_provider(&self) -> Result<SearchProviderName> {
        let provider = self.effective_search_provider()?;
        if let Some(key) = provider.env_key_name() {
            ensure!(
                !self.search_provider_api_key(provider).is_empty(),
                "web search needs {key}, which is not set. Run `researchbuddy setup` to add a key or to choose another provider (Chrome needs no key)"
            );
        }
        Ok(provider)
    }

    /// Size of the X lane: the request's choice, then `X_LANE_SIZE`, then the domain's default.
    pub fn effective_x_lane(
        &self,
        requested: Option<XLaneSize>,
        domain_default: XLaneSize,
    ) -> Result<XLaneSize> {
        match (requested, &self.x_lane_size) {
            (Some(size), _) => Ok(size),
            (None, EnvChoice::Explicit(size)) => Ok(*size),
            (None, EnvChoice::Unset) => Ok(domain_default),
            (None, EnvChoice::Unknown(raw)) => bail!(
                "unknown X_LANE_SIZE {raw:?}; expected one of: {}",
                XLaneSize::ALL.map(|size| size.as_str()).join(", ")
            ),
        }
    }

    pub fn search_provider_api_key(&self, provider: SearchProviderName) -> &str {
        match provider {
            SearchProviderName::Exa => self.exa_api_key.trim(),
            SearchProviderName::Tavily => self.tavily_api_key.trim(),
            SearchProviderName::Firecrawl => self.firecrawl_api_key.trim(),
            SearchProviderName::Chrome => "",
        }
    }

    pub fn set_search_provider_api_key(&mut self, provider: SearchProviderName, key: &str) {
        let slot = match provider {
            SearchProviderName::Exa => &mut self.exa_api_key,
            SearchProviderName::Tavily => &mut self.tavily_api_key,
            SearchProviderName::Firecrawl => &mut self.firecrawl_api_key,
            SearchProviderName::Chrome => return,
        };
        *slot = key.to_string();
    }

    /// Chrome profile for browser searches. It keeps cookies between runs, so Google asks for
    /// fewer human checks.
    pub fn chrome_profile_dir(&self) -> PathBuf {
        self.data_dir.join("chrome-profile")
    }
}

/// Build layered environment map: process env > trusted ResearchBuddy `.env` > Hermes/OpenClaw search config.
///
/// Untrusted `.env` files in the caller's current working directory are never loaded.
pub fn build_layered_env(home_dir: Option<&Path>) -> HashMap<String, String> {
    build_layered_env_from(std::env::vars().collect(), home_dir)
}

/// Same layered resolution starting from an explicit base environment (used in tests).
pub fn build_layered_env_from(
    mut env: HashMap<String, String>,
    home_dir: Option<&Path>,
) -> HashMap<String, String> {
    let home_env = env
        .get("RESEARCHBUDDY_HOME")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(|v| expand_tilde(v).join(".env"))
        .or_else(|| home_dir.map(|h| h.join(".researchbuddy").join(".env")));
    if let Some(path) = home_env {
        load_dotenv_if_exists(&path, &mut env);
    }
    if let Some(home) = home_dir {
        load_dotenv_if_exists(
            &home.join(".config").join("researchbuddy").join(".env"),
            &mut env,
        );
        load_agent_search_env(home, &mut env);
        // x-cli keeps its token here. Nothing else is read from this file.
        load_selected_dotenv(&home.join(".env"), X_TOKEN_KEYS, &mut env);
    }

    env
}

pub fn load_agent_search_env(home_dir: &Path, target_env: &mut HashMap<String, String>) {
    for agent in [".hermes", ".openclaw"] {
        let path = home_dir.join(agent).join(".env");
        load_selected_dotenv(&path, AGENT_SEARCH_KEYS, target_env);
    }
    load_openclaw_config(
        &home_dir.join(".openclaw").join("openclaw.json"),
        target_env,
    );
}

const AGENT_SEARCH_KEYS: &[&str] = &[
    "SEARCH_PROVIDER",
    "EXA_API_KEY",
    "EXA_SEARCH_TYPE",
    "TAVILY_API_KEY",
    "FIRECRAWL_API_KEY",
];

/// A provider named in another agent's config. That config cannot turn on browser searches,
/// because opening Chrome is a choice to make in ResearchBuddy.
fn parse_shared_provider(raw: &str) -> Option<SearchProviderName> {
    SearchProviderName::parse(raw).filter(|p| SearchProviderName::WITH_KEY.contains(p))
}

pub const X_TOKEN_KEYS: &[&str] = &["X_BEARER_TOKEN", "X_APP_BEARER_TOKEN"];

/// Resolve the effective X bearer token within one environment map, preferring `X_BEARER_TOKEN`.
pub fn resolve_x_token_in_env(env: &HashMap<String, String>) -> Option<(&'static str, String)> {
    X_TOKEN_KEYS
        .iter()
        .find_map(|&key| get_str(env, key).map(|val| (key, val)))
}

fn has_x_token(env: &HashMap<String, String>) -> bool {
    resolve_x_token_in_env(env).is_some()
}

fn load_selected_dotenv(path: &Path, keys: &[&str], target_env: &mut HashMap<String, String>) {
    let Ok(iter) = dotenvy::from_path_iter(path) else {
        return;
    };
    let mut layer: HashMap<String, String> = HashMap::new();
    for (key, val) in iter.flatten() {
        if !keys.contains(&key.as_str()) {
            continue;
        }
        let cleaned = val.trim();
        if cleaned.is_empty() {
            continue;
        }
        if key == "SEARCH_PROVIDER" && parse_shared_provider(cleaned).is_none() {
            continue;
        }
        layer.entry(key).or_insert_with(|| cleaned.to_string());
    }
    merge_layer(layer, target_env);
}

fn load_dotenv_if_exists(path: &Path, target_env: &mut HashMap<String, String>) {
    let Ok(iter) = dotenvy::from_path_iter(path) else {
        return;
    };
    // A blank line, as in `.env.example`, must not hide a value from a later file.
    let mut layer: HashMap<String, String> = HashMap::new();
    for (key, val) in iter.flatten().filter(|(_, val)| !val.trim().is_empty()) {
        layer.entry(key).or_insert(val);
    }
    merge_layer(layer, target_env);
}

/// Merge one lower-precedence layer into `target_env`. X token aliases are resolved per layer so a
/// higher layer's alias (`X_APP_BEARER_TOKEN`) is never overridden by a lower layer's canonical
/// `X_BEARER_TOKEN`.
fn merge_layer(layer: HashMap<String, String>, target_env: &mut HashMap<String, String>) {
    let target_has_x = has_x_token(target_env);
    let layer_x = (!target_has_x)
        .then(|| resolve_x_token_in_env(&layer))
        .flatten();
    for (key, val) in layer {
        if X_TOKEN_KEYS.contains(&key.as_str()) {
            continue;
        }
        target_env.entry(key).or_insert(val);
    }
    if let Some((key, val)) = layer_x {
        target_env.entry(key.to_string()).or_insert(val);
    }
}

fn load_openclaw_config(path: &Path, target_env: &mut HashMap<String, String>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
        return;
    };

    let explicit = read_nested(&payload, &["tools", "web", "search", "provider"])
        .and_then(Value::as_str)
        .and_then(parse_shared_provider);

    let order: Vec<SearchProviderName> = match explicit {
        Some(p) => vec![p],
        None => SearchProviderName::WITH_KEY.to_vec(),
    };

    let mut resolved = None;
    for provider in order {
        if let Some(key) = resolve_openclaw_api_key(&payload, provider, target_env) {
            resolved = Some((provider, key));
            break;
        }
    }

    let Some((provider, api_key)) = resolved else {
        return;
    };

    target_env
        .entry("SEARCH_PROVIDER".to_string())
        .or_insert_with(|| provider.as_str().to_string());
    if let Some(name) = provider.env_key_name() {
        target_env
            .entry(name.to_string())
            .or_insert_with(|| api_key.trim().to_string());
    }

    if provider == SearchProviderName::Exa {
        let search_type = read_nested(
            &payload,
            &["plugins", "entries", "exa", "config", "webSearch", "type"],
        )
        .or_else(|| read_nested(&payload, &["tools", "web", "search", "exa", "type"]))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
        if let Some(st) = search_type {
            target_env
                .entry("EXA_SEARCH_TYPE".to_string())
                .or_insert_with(|| st.to_string());
        }
    }
}

fn resolve_openclaw_api_key(
    payload: &Value,
    provider: SearchProviderName,
    target_env: &HashMap<String, String>,
) -> Option<String> {
    let p = provider.as_str();
    let mut paths: Vec<Vec<&str>> = vec![
        vec!["plugins", "entries", p, "config", "webSearch", "apiKey"],
        vec!["tools", "web", "search", p, "apiKey"],
    ];
    if provider == SearchProviderName::Firecrawl {
        paths.push(vec![
            "plugins",
            "entries",
            "firecrawl",
            "config",
            "webFetch",
            "apiKey",
        ]);
        paths.push(vec!["tools", "web", "fetch", "firecrawl", "apiKey"]);
    }
    if read_nested(payload, &["tools", "web", "search", "provider"]).and_then(Value::as_str)
        == Some(p)
    {
        paths.push(vec!["tools", "web", "search", "apiKey"]);
    }

    for path in paths {
        if let Some(val) = read_nested(payload, &path) {
            if let Some(secret) = resolve_secret_value(val, target_env) {
                return Some(secret);
            }
        }
    }
    None
}

fn read_nested<'a>(payload: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = payload;
    for key in path {
        current = current.get(*key)?;
    }
    Some(current)
}

fn resolve_secret_value(value: &Value, target_env: &HashMap<String, String>) -> Option<String> {
    if let Some(raw) = value.as_str() {
        let cleaned = raw.trim();
        if cleaned.is_empty() {
            return None;
        }
        if let Some(env_name) = cleaned.strip_prefix("secretref-env:") {
            return resolve_env_secret(env_name, target_env);
        }
        return Some(cleaned.to_string());
    }
    let obj = value.as_object()?;
    if obj.get("source")?.as_str()? != "env" {
        return None;
    }
    let env_name = obj.get("id")?.as_str()?;
    resolve_env_secret(env_name, target_env)
}

fn resolve_env_secret(env_name: &str, target_env: &HashMap<String, String>) -> Option<String> {
    let key = env_name.trim();
    if key.is_empty() {
        return None;
    }
    target_env
        .get(key)
        .cloned()
        .or_else(|| std::env::var(key).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn get_str(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn get_usize(
    env: &HashMap<String, String>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> usize {
    env.get(key)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

fn get_u64(env: &HashMap<String, String>, key: &str, default: u64, min: u64, max: u64) -> u64 {
    env.get(key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

fn get_f64(env: &HashMap<String, String>, key: &str, default: f64, min: f64, max: f64) -> f64 {
    env.get(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

fn get_bool(env: &HashMap<String, String>, key: &str, default: bool) -> bool {
    match env
        .get(key)
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

fn get_list(env: &HashMap<String, String>, key: &str) -> Option<Vec<String>> {
    let raw = get_str(env, key)?;
    if raw.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&raw) {
            return Some(parsed);
        }
    }
    Some(
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_lane_size_follows_flag_then_env_then_domain() {
        let size = |env: &str, flag| {
            let env = HashMap::from([("X_LANE_SIZE".to_string(), env.to_string())]);
            Settings::from_env_map(&env).effective_x_lane(flag, XLaneSize::Small)
        };
        assert_eq!(size("", None).unwrap(), XLaneSize::Small);
        assert_eq!(size(" Large ", None).unwrap(), XLaneSize::Large);
        assert_eq!(size("large", Some(XLaneSize::Off)).unwrap(), XLaneSize::Off);
        // A typo must not turn into the default, which costs money.
        let error = size("smal", None).unwrap_err().to_string();
        assert!(
            error.contains("smal") && error.contains("medium"),
            "{error}"
        );
    }

    #[test]
    fn another_agents_config_cannot_turn_on_browser_searches() {
        let home = tempfile::tempdir().unwrap();
        let hermes = home.path().join(".hermes");
        fs::create_dir(&hermes).unwrap();
        fs::write(hermes.join(".env"), "SEARCH_PROVIDER=chrome\n").unwrap();
        let openclaw = home.path().join(".openclaw");
        fs::create_dir(&openclaw).unwrap();
        let config = r#"{"tools":{"web":{"search":{"provider":"chrome","apiKey":"k"}}}}"#;
        fs::write(openclaw.join("openclaw.json"), config).unwrap();
        let mut env = HashMap::new();
        load_agent_search_env(home.path(), &mut env);
        assert!(!env.values().any(|value| value == "chrome"), "{env:?}");
    }

    #[test]
    fn a_blank_line_does_not_hide_a_value_from_a_later_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        fs::write(&path, "X_BEARER_TOKEN=\nMAX_URLS=7\n").unwrap();
        let mut env = HashMap::new();
        load_dotenv_if_exists(&path, &mut env);
        fs::write(&path, "X_BEARER_TOKEN=tok\n").unwrap();
        load_selected_dotenv(&path, X_TOKEN_KEYS, &mut env);
        assert_eq!(env["X_BEARER_TOKEN"], "tok");
        assert_eq!(env["MAX_URLS"], "7");
    }

    #[test]
    fn only_the_x_token_is_read_from_the_shared_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        fs::write(&path, "X_APP_BEARER_TOKEN=tok\nEXA_API_KEY=other\n").unwrap();
        let mut env = HashMap::new();
        load_selected_dotenv(&path, X_TOKEN_KEYS, &mut env);
        assert_eq!(env.len(), 1);
        assert_eq!(Settings::from_env_map(&env).x_bearer_token, "tok");
    }

    #[test]
    fn higher_layer_x_token_wins_across_both_alias_directions() {
        let home = tempfile::tempdir().unwrap();
        let rb_dir = home.path().join(".researchbuddy");
        fs::create_dir_all(&rb_dir).unwrap();
        fs::write(home.path().join(".env"), "X_BEARER_TOKEN=from_home\n").unwrap();

        // Process env alias beats lower-layer canonical key.
        let proc_alias = HashMap::from([("X_APP_BEARER_TOKEN".into(), "from_proc_alias".into())]);
        let merged = build_layered_env_from(proc_alias, Some(home.path()));
        assert_eq!(
            Settings::from_env_map(&merged).x_bearer_token,
            "from_proc_alias"
        );

        // Process env canonical key beats lower-layer alias.
        fs::write(
            home.path().join(".env"),
            "X_APP_BEARER_TOKEN=from_home_alias\n",
        )
        .unwrap();
        let proc_canon = HashMap::from([("X_BEARER_TOKEN".into(), "from_proc_canon".into())]);
        let merged = build_layered_env_from(proc_canon, Some(home.path()));
        assert_eq!(
            Settings::from_env_map(&merged).x_bearer_token,
            "from_proc_canon"
        );

        // ResearchBuddy .env alias beats ~/.env canonical key.
        fs::write(rb_dir.join(".env"), "X_APP_BEARER_TOKEN=from_rb_alias\n").unwrap();
        fs::write(home.path().join(".env"), "X_BEARER_TOKEN=from_home_canon\n").unwrap();
        let merged = build_layered_env_from(HashMap::new(), Some(home.path()));
        assert_eq!(
            Settings::from_env_map(&merged).x_bearer_token,
            "from_rb_alias"
        );

        // Within a single file, canonical X_BEARER_TOKEN wins over X_APP_BEARER_TOKEN.
        fs::write(
            rb_dir.join(".env"),
            "X_APP_BEARER_TOKEN=file_alias\nX_BEARER_TOKEN=file_canon\n",
        )
        .unwrap();
        let merged = build_layered_env_from(HashMap::new(), Some(home.path()));
        assert_eq!(Settings::from_env_map(&merged).x_bearer_token, "file_canon");
    }
}
