//! Concurrent multi-lane review workflow orchestration.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use chrono::Utc;
use futures_util::future::join_all;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::Settings;
use crate::constants::{
    FOLLOWUP_MEMORY_FILENAME, PODCAST_TRANSCRIPTS_FILENAME, YOUTUBE_TRANSCRIPTS_FILENAME,
};
use crate::domain::{
    FollowupMemory, LaneResult, LaneSpec, PodcastTranscript, ResearchMode, ReviewRunRequest,
    ReviewRunResult, ReviewRunStats, RunPaths, RunRecord, RunStatus, SearchQuery, SourceCard,
    UrlRecord, UrlStatus, UrlTask, UsageSnapshot, UsageTracker, YouTubeTranscript,
};
use crate::llm::{
    build_lane_synthesis_prompt, build_transcript_summary_prompt, LlmRequest, LlmRunner, ModelTier,
};
use crate::pipeline::planning::plan_lanes;
use crate::pipeline::refinement::refine_lane_queries;
use crate::pipeline::reporter::RunReporter;
use crate::pipeline::synthesis::{
    pack_source_cards, run_hierarchical_synthesis, LaneContextPacket,
};
use crate::providers::browser::{
    build_http_client, fetch_static_html, should_retry_with_browser, BrowserFetcher,
    LazyChromiumFetcher,
};
use crate::providers::media::{
    fetch_custom_content,
    hackernews::search_hn_pages,
    podcast::{select_podcast_episodes, transcribe_podcast_episodes_with_timeout},
    reddit::{reddit_search_available, search_reddit_pages},
    youtube::transcribe_youtube_videos_with_timeout,
};
use crate::providers::search::{SearchPage, SearchProvider};
use crate::retrieval::{canonical_url, expand_queries, reconcile, Discovery};
use crate::storage::{build_run_paths, find_url_artifact, slugify, url_to_filename, Storage};
use crate::text::{
    build_source_card, clip_chars, html_to_markdown, resolve_research_profile, shape_query,
    ResearchProfile,
};

const THIN_MARKDOWN_THRESHOLD_CHARS: usize = 300;

#[derive(Default)]
struct SharedSearchState {
    seen_urls: Mutex<HashSet<String>>,
    discoveries_by_url: Mutex<HashMap<String, Vec<Discovery>>>,
    search_errors: Mutex<Vec<String>>,
    search_successes: AtomicUsize,
}

impl SharedSearchState {
    fn record_error(&self, err: String) {
        self.search_errors
            .lock()
            .expect("search_errors lock poisoned")
            .push(err);
    }

    fn record_success(&self) {
        self.search_successes.fetch_add(1, Ordering::Relaxed);
    }

    fn record_discoveries(&self, pages: &[SearchPage]) {
        let all_ranked = reconcile(pages, &HashSet::new(), usize::MAX);
        let mut ledger = self
            .discoveries_by_url
            .lock()
            .expect("discoveries_by_url lock poisoned");
        for ranked in all_ranked {
            let entry = ledger.entry(ranked.canonical_url).or_default();
            for disc in ranked.discoveries {
                let already_present = entry
                    .iter()
                    .any(|d| d.provider == disc.provider && d.query == disc.query);
                if !already_present {
                    entry.push(disc);
                }
            }
        }
    }

    fn discoveries_for(&self, url: &str) -> Vec<Discovery> {
        let key = canonical_url(url).unwrap_or_else(|| url.to_string());
        self.discoveries_by_url
            .lock()
            .expect("discoveries_by_url lock poisoned")
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }
}

pub struct ReviewDeps {
    pub settings: Settings,
    pub storage: Storage,
    pub llm: Arc<dyn LlmRunner>,
    pub search_provider: Arc<SearchProvider>,
    pub search_limiter: Arc<SearchLimiter>,
    pub http_client: reqwest::Client,
    pub browser: Arc<dyn BrowserFetcher>,
    pub reporter: Arc<dyn RunReporter>,
}

pub const MAX_CONCURRENT_SEARCH_REQUESTS: usize = 6;
/// Pacing target below Exa Starter's 10 QPS limit so OS timer jitter cannot breach 10/s.
pub const DEFAULT_MAX_SEARCH_QPS: f64 = 9.0;

/// Enforces both max concurrent in-flight search calls and a strict QPS ceiling across lanes.
pub struct SearchLimiter {
    semaphore: Arc<Semaphore>,
    min_interval: Duration,
    next_slot: Mutex<Option<Instant>>,
}

impl SearchLimiter {
    pub fn new(max_concurrent: usize, max_qps: f64) -> Self {
        let min_interval = if max_qps > 0.0 && max_qps.is_finite() {
            Duration::from_secs_f64(1.0 / max_qps)
        } else {
            Duration::ZERO
        };
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            min_interval,
            next_slot: Mutex::new(None),
        }
    }

    pub async fn acquire(&self) -> Option<OwnedSemaphorePermit> {
        let permit = self.semaphore.clone().acquire_owned().await.ok()?;
        if !self.min_interval.is_zero() {
            let sleep_until = {
                let mut next = self.next_slot.lock().expect("search_limiter lock poisoned");
                let now = Instant::now();
                let slot = match *next {
                    Some(t) if t > now => t,
                    _ => now,
                };
                *next = Some(slot + self.min_interval);
                slot
            };
            let now = Instant::now();
            if sleep_until > now {
                tokio::time::sleep_until(tokio::time::Instant::from_std(sleep_until)).await;
            }
        }
        Some(permit)
    }
}

impl Default for SearchLimiter {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT_SEARCH_REQUESTS, DEFAULT_MAX_SEARCH_QPS)
    }
}

impl ReviewDeps {
    pub fn from_settings(
        settings: Settings,
        llm: Arc<dyn LlmRunner>,
        reporter: Arc<dyn RunReporter>,
        allow_headful: bool,
    ) -> Result<Self> {
        let http_client = build_http_client()?;
        let search_provider = Arc::new(SearchProvider::from_settings(
            http_client.clone(),
            &settings,
        )?);
        let storage = Storage::new(settings.database_path.clone());
        let browser: Arc<dyn BrowserFetcher> = Arc::new(LazyChromiumFetcher::new(allow_headful));
        Ok(Self {
            settings,
            storage,
            llm,
            search_provider,
            search_limiter: Arc::new(SearchLimiter::default()),
            http_client,
            browser,
            reporter,
        })
    }
}

pub async fn run_review(
    request: &ReviewRunRequest,
    deps: &ReviewDeps,
    run_id_override: Option<String>,
    create_record: bool,
) -> Result<ReviewRunResult> {
    info!("Starting review run");
    deps.storage.init_db()?;

    let resolved_run_id = run_id_override.unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    let created_at = Utc::now();
    let run_paths = build_run_paths(
        &request.output_dir,
        &resolved_run_id,
        Some(&request.prompt),
        Some(created_at),
        request.run_dir_name.as_deref(),
    )?;

    let usage_tracker = UsageTracker::new();
    let profile = resolve_research_profile(&request.prompt, request.research_mode);

    let run_record = RunRecord {
        run_id: resolved_run_id.clone(),
        prompt: request.prompt.clone(),
        created_at,
        status: RunStatus::InProgress,
        max_urls: request.max_urls,
        max_agents: request.max_agents,
        headful: request.headful,
        output_dir: run_paths.run.clone(),
    };
    if create_record {
        deps.storage.create_run(&run_record)?;
    }

    info!(
        "Run initialized: run_id={} max_urls={} max_agents={} headful={} research_mode={}",
        resolved_run_id, request.max_urls, request.max_agents, request.headful, profile.mode
    );

    let outcome = execute_review_pipeline(
        request,
        deps,
        &resolved_run_id,
        &run_paths,
        &profile,
        &usage_tracker,
    )
    .await;

    deps.browser.close().await;

    match outcome {
        Ok(synthesis_markdown) => {
            deps.storage
                .update_run_status(&resolved_run_id, RunStatus::Completed)?;
            let (total, fetched, failed) = deps.storage.fetch_run_stats(&resolved_run_id)?;
            let stats = ReviewRunStats {
                total_urls: total,
                fetched,
                failed,
            };
            info!("Run stats: {total} total, {fetched} fetched, {failed} failed");
            log_usage_snapshot(&usage_tracker.snapshot());

            Ok(ReviewRunResult {
                run_id: resolved_run_id,
                prompt: request.prompt.clone(),
                created_at,
                stats,
                synthesis_markdown,
            })
        }
        Err(err) => {
            warn!("Run failed: {err:#}");
            let _ = deps
                .storage
                .update_run_status(&resolved_run_id, RunStatus::Failed);
            Err(err)
        }
    }
}

async fn execute_review_pipeline(
    request: &ReviewRunRequest,
    deps: &ReviewDeps,
    run_id: &str,
    run_paths: &RunPaths,
    profile: &ResearchProfile,
    usage_tracker: &UsageTracker,
) -> Result<String> {
    // Run media collection (YouTube + Podcasts) in parallel with lane planning to minimize wall time.
    let yt_limit = deps
        .settings
        .youtube_max_videos
        .min(profile.youtube_results);
    let pod_limit = deps
        .settings
        .podcast_max_episodes
        .min(profile.podcast_results);

    let (youtube_transcripts, podcast_transcripts, lane_plan_res) = tokio::join!(
        collect_youtube_transcripts(
            &request.prompt,
            run_paths,
            yt_limit,
            profile,
            &deps.settings,
            deps.llm.clone(),
            usage_tracker,
        ),
        collect_podcast_transcripts(
            &request.prompt,
            run_paths,
            pod_limit,
            profile,
            deps,
            usage_tracker,
        ),
        plan_lanes(
            &request.prompt,
            profile,
            &deps.settings,
            deps.llm.as_ref(),
            Some(usage_tracker),
            request.planner_model.as_deref(),
        )
    );

    let lane_plan = lane_plan_res?;
    let lanes = allocate_lane_budgets(
        select_lanes(lane_plan.lanes, request.max_agents),
        request.max_urls,
    );
    let search_budgets = allocate_search_query_budgets(
        &lanes,
        deps.settings.search_query_budget,
        deps.settings.search_query_budget_per_lane,
    );

    info!("Planned {} lanes", lanes.len());
    deps.reporter.on_lanes_planned(lanes.len());
    for (lane, s_budget) in lanes.iter().zip(search_budgets.iter()) {
        info!(
            "Lane planned: {} | goal={} | url_budget={} | search_budget={}",
            lane.name,
            lane.goal,
            lane.url_budget.unwrap_or(0),
            s_budget
        );
    }

    // Run all lanes concurrently while sharing search state so two lanes never crawl
    // the same URL, while still merging every cross-lane discovery by canonical URL.
    let any_lane_targets_reddit = lanes
        .iter()
        .any(|l| lane_targets_reddit(l, &l.seed_queries));
    let any_lane_targets_hn = lanes.iter().any(|l| lane_targets_hn(l, &l.seed_queries));
    let shared_state = Arc::new(SharedSearchState::default());
    let lane_futs =
        lanes
            .into_iter()
            .zip(search_budgets)
            .enumerate()
            .map(|(idx, (lane, search_budget))| {
                let reddit_fallback =
                    profile.use_reddit_search && !any_lane_targets_reddit && idx == 0;
                let hn_fallback = profile.use_hn_search && !any_lane_targets_hn && idx == 0;
                run_lane(
                    run_id,
                    lane,
                    search_budget,
                    reddit_fallback,
                    hn_fallback,
                    shared_state.clone(),
                    request,
                    run_paths,
                    profile,
                    deps,
                    usage_tracker,
                )
            });
    let lane_results = join_all(lane_futs).await;

    // Build source cards once and attach full cross-lane discovery provenance.
    let (lane_packets, all_source_cards) = build_lane_context_packets(
        &request.prompt,
        &lane_results,
        &run_paths.markdown,
        &youtube_transcripts,
        &podcast_transcripts,
        profile,
        &deps.settings,
        Some(&shared_state),
    );
    let raw_fallback = if lane_packets.is_empty() {
        build_raw_synthesis_context(
            &lane_results,
            &run_paths.markdown,
            &youtube_transcripts,
            &podcast_transcripts,
        )
    } else {
        String::new()
    };

    if lane_packets.is_empty() && raw_fallback.trim().is_empty() {
        let errors = shared_state
            .search_errors
            .lock()
            .expect("search_errors lock poisoned");
        let successes = shared_state.search_successes.load(Ordering::Relaxed);
        if successes == 0 && !errors.is_empty() {
            let sample = errors
                .first()
                .map(String::as_str)
                .unwrap_or("unknown error");
            bail!(
                "all {} search request(s) failed ({sample}); withholding unsupported synthesis",
                errors.len()
            );
        }
        bail!("no evidence could be retrieved from search or media sources; withholding unsupported synthesis");
    }

    let synthesis_markdown = run_hierarchical_synthesis(
        &request.prompt,
        &lane_packets,
        &raw_fallback,
        profile,
        &deps.settings,
        deps.llm.clone(),
        Some(usage_tracker),
        request.sub_agent_model.as_deref(),
    )
    .await?;

    info!("Synthesis complete");

    let synthesis_path = run_paths.run.join("synthesis.md");
    fs::write(&synthesis_path, &synthesis_markdown)?;

    persist_followup_artifacts(
        &run_paths.run,
        run_id,
        &request.prompt,
        &synthesis_markdown,
        all_source_cards,
        &youtube_transcripts,
        &podcast_transcripts,
    )?;

    Ok(synthesis_markdown)
}

#[allow(clippy::too_many_arguments)]
async fn run_lane(
    run_id: &str,
    lane: LaneSpec,
    search_query_budget: usize,
    reddit_fallback: bool,
    hn_fallback: bool,
    shared_state: Arc<SharedSearchState>,
    request: &ReviewRunRequest,
    run_paths: &RunPaths,
    profile: &ResearchProfile,
    deps: &ReviewDeps,
    usage_tracker: &UsageTracker,
) -> LaneResult {
    let budget = lane.url_budget.unwrap_or(0);
    if budget == 0 {
        return LaneResult {
            lane_name: lane.name,
            goal: lane.goal,
            url_tasks: Vec::new(),
        };
    }

    let lane_slug = slugify(&lane.name);
    let seed_budget = seed_budget_for(budget, deps.settings.seed_query_budget_ratio);
    let mut remaining_search_queries =
        search_query_budget.min(deps.settings.search_query_budget_per_lane);
    let initial_query_count =
        remaining_search_queries.min(deps.settings.initial_search_queries_per_lane);

    let seed_queries: Vec<SearchQuery> = lane
        .seed_queries
        .iter()
        .take(initial_query_count)
        .cloned()
        .collect();

    let (initial_tasks, queries_used) = collect_urls_for_queries(
        &lane,
        &seed_queries,
        seed_budget,
        &shared_state,
        profile,
        deps,
        usage_tracker,
        true,
        reddit_fallback,
        hn_fallback,
    )
    .await;
    remaining_search_queries = remaining_search_queries.saturating_sub(queries_used);
    info!(
        "Lane {} seed search collected {} urls ({} queries)",
        lane.name,
        initial_tasks.len(),
        queries_used
    );
    deps.reporter.on_urls_discovered(initial_tasks.len());
    store_url_records(&deps.storage, run_id, &initial_tasks);

    let mut all_tasks = initial_tasks.clone();
    let initial_fb_size = initial_feedback_size(seed_budget, initial_tasks.len());
    let first_batch = initial_tasks[..initial_fb_size].to_vec();
    let mut remaining_tasks = initial_tasks[initial_fb_size..].to_vec();

    crawl_tasks(
        run_id,
        &first_batch,
        run_paths,
        request,
        deps,
        usage_tracker,
    )
    .await;

    let mut evidence_tasks = first_batch;
    let targets = refinement_targets(budget);
    for (round_idx, target) in targets
        .into_iter()
        .take(deps.settings.refinement_rounds)
        .enumerate()
    {
        if remaining_search_queries == 0 {
            break;
        }
        let budget_remaining = budget.saturating_sub(all_tasks.len());
        if budget_remaining == 0 || evidence_tasks.is_empty() {
            break;
        }
        let evidence = build_evidence_snippets(&evidence_tasks, &run_paths.markdown);
        if evidence.trim().is_empty() {
            break;
        }

        let refinement = match refine_lane_queries(
            &request.prompt,
            &lane.name,
            &lane.goal,
            &evidence,
            profile,
            &deps.settings,
            deps.llm.as_ref(),
            Some(usage_tracker),
            request.sub_agent_model.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                warn!(
                    "Lane {} refinement round {} failed: {err}",
                    lane.name,
                    round_idx + 1
                );
                break;
            }
        };

        let ref_queries: Vec<SearchQuery> = refinement
            .queries
            .into_iter()
            .take(remaining_search_queries)
            .collect();
        if ref_queries.is_empty() {
            break;
        }

        // Focused rewrites for specific evidence gaps (don't append broad discovery suffix).
        let (new_tasks, used) = collect_urls_for_queries(
            &lane,
            &ref_queries,
            budget_remaining,
            &shared_state,
            profile,
            deps,
            usage_tracker,
            false,
            false,
            false,
        )
        .await;
        remaining_search_queries = remaining_search_queries.saturating_sub(used);

        if new_tasks.is_empty() {
            continue;
        }
        store_url_records(&deps.storage, run_id, &new_tasks);
        all_tasks.extend(new_tasks.iter().cloned());
        remaining_tasks.extend(new_tasks.iter().cloned());
        deps.reporter.on_urls_discovered(new_tasks.len());

        let fb_size = initial_feedback_size(target, new_tasks.len())
            .min(new_tasks.len())
            .max(1);
        let fb_batch = new_tasks[..fb_size].to_vec();
        crawl_tasks(run_id, &fb_batch, run_paths, request, deps, usage_tracker).await;

        let fb_urls: HashSet<String> = fb_batch.iter().map(|t| t.url.clone()).collect();
        remaining_tasks.retain(|t| !fb_urls.contains(&t.url));
        evidence_tasks.extend(fb_batch);
        if evidence_tasks.len() > target {
            let start = evidence_tasks.len() - target;
            evidence_tasks = evidence_tasks.split_off(start);
        }
    }

    crawl_tasks(
        run_id,
        &remaining_tasks,
        run_paths,
        request,
        deps,
        usage_tracker,
    )
    .await;

    let lane_md = build_lane_markdown(&lane, &all_tasks, &run_paths.markdown);
    let _ = fs::write(run_paths.lanes.join(format!("{lane_slug}.md")), lane_md);
    deps.reporter.on_lane_done(&lane.name);

    LaneResult {
        lane_name: lane.name,
        goal: lane.goal,
        url_tasks: all_tasks,
    }
}

#[allow(clippy::too_many_arguments)]
async fn collect_urls_for_queries(
    lane: &LaneSpec,
    queries: &[SearchQuery],
    budget: usize,
    shared_state: &SharedSearchState,
    profile: &ResearchProfile,
    deps: &ReviewDeps,
    usage_tracker: &UsageTracker,
    apply_broad_shaping: bool,
    reddit_fallback: bool,
    hn_fallback: bool,
) -> (Vec<UrlTask>, usize) {
    if budget == 0 || queries.is_empty() {
        return (Vec::new(), 0);
    }

    // Keep the first seed query focused/unshaped for primary-source precision, and apply
    // the profile discovery suffix to subsequent seed queries for publisher breadth.
    // On refinement rounds (apply_broad_shaping = false), keep all gap queries focused.
    let raw_queries: Vec<String> = queries
        .iter()
        .enumerate()
        .map(|(idx, q)| {
            if apply_broad_shaping && idx > 0 && deps.settings.query_shaping_enabled {
                let suffix = if !profile.query_suffix.is_empty() {
                    profile.query_suffix
                } else {
                    deps.settings.query_shaping_suffix.as_str()
                };
                shape_query(&q.query, suffix, true).query
            } else {
                q.query.trim().to_string()
            }
        })
        .collect();

    let expanded = if let Some((first, rest)) = raw_queries.split_first() {
        expand_queries(first, rest, queries.len())
    } else {
        Vec::new()
    };
    if expanded.is_empty() {
        return (Vec::new(), 0);
    }

    // Cost-efficient per-query result count: defaults to 10 (Exa's $0.007 flat tier).
    let per_query_results = search_result_request_size(budget, &deps.settings);

    // Run native Reddit search in parallel whenever this lane targets Reddit (or on the
    // first lane's seed pass for Reddit-relevant domains), since Exa does not index reddit.com.
    let reddit_queries: Vec<String> = if reddit_search_available(&deps.settings) {
        if lane_targets_reddit(lane, queries) {
            queries
                .iter()
                .take(3)
                .map(|q| q.query.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else if reddit_fallback && apply_broad_shaping {
            queries
                .iter()
                .take(1)
                .map(|q| q.query.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Run free Algolia Hacker News search in parallel for `tech` or HN-targeted lanes.
    let hn_queries: Vec<String> = if deps.settings.hn_search_enabled {
        if lane_targets_hn(lane, queries) {
            queries
                .iter()
                .take(3)
                .map(|q| q.query.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else if hn_fallback && apply_broad_shaping {
            queries
                .iter()
                .take(2)
                .map(|q| q.query.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Execute queries concurrently under the shared search concurrency + QPS limiter while
    // preserving planner order so `retrieval::reconcile` tie-breaking is deterministic.
    let futs = expanded.iter().enumerate().map(|(idx, q)| {
        let provider = deps.search_provider.clone();
        let limiter = deps.search_limiter.clone();
        let query_str = q.clone();
        let category = exa_category_for_query(profile, idx, apply_broad_shaping);
        async move {
            let _permit = limiter.acquire().await;
            debug!(
                "Search ({}, category={:?}): {}",
                lane.name, category, query_str
            );
            provider
                .search_with_category(&query_str, per_query_results, category)
                .await
        }
    });
    let reddit_limit = deps.settings.reddit_post_limit.clamp(5, 10);
    let (responses, reddit_pages, hn_pages) = tokio::join!(
        join_all(futs),
        search_reddit_pages(
            &reddit_queries,
            reddit_limit,
            &deps.http_client,
            &deps.settings
        ),
        search_hn_pages(&hn_queries, 8, &deps.http_client, &deps.settings)
    );

    let mut pages: Vec<SearchPage> =
        Vec::with_capacity(responses.len() + reddit_pages.len() + hn_pages.len());
    for res in responses {
        match res {
            Ok(page) => {
                shared_state.record_success();
                usage_tracker.add_search(&page);
                pages.push(page);
            }
            Err(err) => {
                warn!("Search query failed in lane {}: {err}", lane.name);
                shared_state.record_error(err.to_string());
            }
        }
    }
    for page in reddit_pages.into_iter().chain(hn_pages) {
        shared_state.record_success();
        usage_tracker.add_search(&page);
        pages.push(page);
    }

    let queries_executed = expanded.len();
    // Record every cross-lane discovery by canonical URL BEFORE applying crawl exclusions.
    if !pages.is_empty() {
        shared_state.record_discoveries(&pages);
    }

    let reconciled = {
        let mut seen = shared_state
            .seen_urls
            .lock()
            .expect("seen_urls lock poisoned");
        let chosen = reconcile(&pages, &seen, budget);
        for ranked in &chosen {
            seen.insert(ranked.canonical_url.clone());
            seen.insert(ranked.hit.url.clone());
        }
        chosen
    };
    let mut selected = Vec::with_capacity(reconciled.len());
    for ranked in reconciled {
        let primary_query = ranked
            .discoveries
            .first()
            .map(|d| d.query.clone())
            .unwrap_or_default();
        let provider_name = ranked.discoveries.first().map(|d| d.provider.clone());
        selected.push(UrlTask {
            url: ranked.hit.url,
            title: ranked.hit.title,
            source_query: primary_query,
            lane_name: lane.name.clone(),
            provider_name,
            provider_markdown: ranked.hit.markdown,
            provider_html: ranked.hit.html,
            provider_snippet: ranked.hit.snippet,
            fused_score: ranked.fusion_score,
            discoveries: ranked.discoveries,
        });
    }

    (selected, queries_executed)
}

async fn crawl_tasks(
    run_id: &str,
    url_tasks: &[UrlTask],
    run_paths: &RunPaths,
    request: &ReviewRunRequest,
    deps: &ReviewDeps,
    usage_tracker: &UsageTracker,
) {
    if url_tasks.is_empty() {
        return;
    }
    let concurrency = deps
        .settings
        .crawl_concurrency_per_lane
        .min(url_tasks.len())
        .max(1);
    let sem = Arc::new(Semaphore::new(concurrency));
    let futs = url_tasks.iter().map(|task| {
        let sem = sem.clone();
        async move {
            let _permit = sem.acquire_owned().await.ok();
            crawl_single(run_id, task, run_paths, request, deps, usage_tracker).await;
        }
    });
    join_all(futs).await;
}

async fn crawl_single(
    run_id: &str,
    task: &UrlTask,
    run_paths: &RunPaths,
    request: &ReviewRunRequest,
    deps: &ReviewDeps,
    usage_tracker: &UsageTracker,
) {
    // 1. Domain-specific adapter (Reddit JSON, YouTube captions/Whisper, PDF extract)
    if let Some(custom) = fetch_custom_content(
        &task.url,
        &deps.http_client,
        &deps.settings,
        deps.llm.as_ref(),
        &run_paths.videos,
        &run_paths.transcripts,
        &run_paths.pdf,
    )
    .await
    {
        let html_path =
            run_paths
                .html
                .join(url_to_filename(&task.url, ".html", task.title.as_deref()));
        let md_path =
            run_paths
                .markdown
                .join(url_to_filename(&task.url, ".md", task.title.as_deref()));
        let _ = fs::write(&html_path, &custom.html);
        if fs::write(&md_path, &custom.markdown).is_ok() {
            let _ = deps
                .storage
                .mark_url_fetched(run_id, &task.url, Some(&html_path), &md_path);
            usage_tracker.add_source(custom.source, 1);
            if let Some(ref u) = custom.usage {
                usage_tracker.add_llm(u, custom.model_name.as_deref());
            }
            deps.reporter.on_url_done(true);
            return;
        }
    }

    // 2. Search-provider returned full markdown/HTML (instant, no extra crawl needed)
    if let Some(md) = task
        .provider_markdown
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let html_path = task.provider_html.as_deref().and_then(|h| {
            let p = run_paths
                .html
                .join(url_to_filename(&task.url, ".html", task.title.as_deref()));
            fs::write(&p, h).ok().map(|_| p)
        });
        let md_path =
            run_paths
                .markdown
                .join(url_to_filename(&task.url, ".md", task.title.as_deref()));
        if fs::write(&md_path, md).is_ok() {
            let _ =
                deps.storage
                    .mark_url_fetched(run_id, &task.url, html_path.as_deref(), &md_path);
            usage_tracker.add_source(task.provider_name.as_deref().unwrap_or("search"), 1);
            deps.reporter.on_url_done(true);
            return;
        }
    } else if let Some(raw_html) = task
        .provider_html
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if let Ok(extracted) = html_to_markdown(raw_html, &task.url, Some(&task.source_query)) {
            let html_path =
                run_paths
                    .html
                    .join(url_to_filename(&task.url, ".html", task.title.as_deref()));
            let md_path =
                run_paths
                    .markdown
                    .join(url_to_filename(&task.url, ".md", task.title.as_deref()));
            let _ = fs::write(&html_path, raw_html);
            if fs::write(&md_path, &extracted.markdown).is_ok() {
                let _ =
                    deps.storage
                        .mark_url_fetched(run_id, &task.url, Some(&html_path), &md_path);
                usage_tracker.add_source(task.provider_name.as_deref().unwrap_or("search"), 1);
                deps.reporter.on_url_done(true);
                return;
            }
        }
    }

    // 3. Static HTTP fetch + native Rust Readability/HTML-to-Markdown
    let mut best_html: Option<String> = None;
    let mut best_md: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut needs_browser = false;

    match fetch_static_html(&deps.http_client, &task.url, request.navigation_timeout_ms).await {
        Ok(html) => match html_to_markdown(&html, &task.url, Some(&task.source_query)) {
            Ok(extracted) => {
                let is_thin = extracted.markdown.chars().count() < THIN_MARKDOWN_THRESHOLD_CHARS
                    || extracted.strategy == "metadata";
                best_html = Some(html);
                best_md = Some(extracted.markdown);
                if is_thin {
                    needs_browser = true;
                }
            }
            Err(err) => {
                last_error = Some(err.to_string());
                needs_browser = true;
            }
        },
        Err(err) => {
            last_error = Some(err.to_string());
            needs_browser = true;
        }
    }

    // 4. Targeted lazy Chromium fallback (only if static failed or was thin)
    if needs_browser {
        match deps
            .browser
            .fetch_html(&task.url, request.navigation_timeout_ms, false)
            .await
        {
            Ok(browser_html) => {
                if let Ok(extracted) =
                    html_to_markdown(&browser_html, &task.url, Some(&task.source_query))
                {
                    let better = best_md
                        .as_ref()
                        .map(|prev| extracted.markdown.len() > prev.len())
                        .unwrap_or(true);
                    if better {
                        best_html = Some(browser_html);
                        best_md = Some(extracted.markdown);
                    }
                }
            }
            Err(err) => {
                let msg = err.to_string();
                if request.headful && should_retry_with_browser(&msg) {
                    if let Ok(headful_html) = deps
                        .browser
                        .fetch_html(&task.url, request.navigation_timeout_ms, true)
                        .await
                    {
                        if let Ok(extracted) =
                            html_to_markdown(&headful_html, &task.url, Some(&task.source_query))
                        {
                            best_html = Some(headful_html);
                            best_md = Some(extracted.markdown);
                        }
                    }
                }
                if best_md.is_none() {
                    last_error = Some(msg);
                }
            }
        }
    }

    // 5. Fallback to provider highlight excerpt if full fetch failed (explicitly labeled)
    if best_md.is_none() {
        if let Some(excerpt) = task
            .provider_snippet
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            best_md = Some(format!("[Excerpt from search provider]\n\n{excerpt}"));
        }
    }

    if let Some(md) = best_md {
        let html_path = best_html.as_deref().and_then(|h| {
            let p = run_paths
                .html
                .join(url_to_filename(&task.url, ".html", task.title.as_deref()));
            fs::write(&p, h).ok().map(|_| p)
        });
        let md_path =
            run_paths
                .markdown
                .join(url_to_filename(&task.url, ".md", task.title.as_deref()));
        if fs::write(&md_path, &md).is_ok() {
            let _ =
                deps.storage
                    .mark_url_fetched(run_id, &task.url, html_path.as_deref(), &md_path);
            usage_tracker.add_source("web", 1);
            deps.reporter.on_url_done(true);
            return;
        }
    }

    let err_str = last_error.unwrap_or_else(|| "fetch returned no usable content".to_string());
    warn!("Failed url: {} ({err_str})", task.url);
    let _ = deps.storage.mark_url_failed(run_id, &task.url, &err_str);
    deps.reporter.on_url_done(false);
}

async fn collect_youtube_transcripts(
    prompt: &str,
    run_paths: &RunPaths,
    max_videos: usize,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: Arc<dyn LlmRunner>,
    usage_tracker: &UsageTracker,
) -> Vec<YouTubeTranscript> {
    if max_videos == 0 {
        return Vec::new();
    }
    let query = build_media_query(prompt, profile, "youtube");
    let mut transcripts = transcribe_youtube_videos_with_timeout(
        &query,
        max_videos,
        &run_paths.videos,
        &run_paths.transcripts,
        &settings.whisper_model,
        settings.youtube_ingest_timeout_seconds,
    )
    .await;

    if !transcripts.is_empty() && settings.youtube_summarize_transcripts {
        let sem = Arc::new(Semaphore::new(settings.youtube_summary_concurrency.max(1)));
        let futs = transcripts.into_iter().map(|mut item| {
            let sem = sem.clone();
            let llm = llm.clone();
            let model = settings.youtube_summary_model.clone();
            let max_chars = settings.youtube_transcript_max_chars;
            async move {
                let _permit = sem.acquire_owned().await.ok();
                let prompt = build_transcript_summary_prompt(
                    &item.transcript,
                    item.title.as_deref(),
                    &item.url,
                    "YouTube",
                );
                let usage = match llm
                    .run(LlmRequest::text(prompt, Some(model.clone())).with_tier(ModelTier::Fast))
                    .await
                {
                    Ok(resp) if !resp.message.trim().is_empty() => {
                        item.transcript = clip_chars(&resp.message, max_chars);
                        Some((resp.usage, model))
                    }
                    _ => {
                        item.transcript = clip_chars(&item.transcript, max_chars);
                        None
                    }
                };
                (item, usage)
            }
        });
        let results = join_all(futs).await;
        transcripts = Vec::with_capacity(results.len());
        for (item, usage) in results {
            if let Some((u, model)) = usage {
                usage_tracker.add_llm(&u, Some(&model));
            }
            transcripts.push(item);
        }
    }

    if !transcripts.is_empty() {
        usage_tracker.add_source("youtube", transcripts.len());
    }
    transcripts
}

async fn collect_podcast_transcripts(
    prompt: &str,
    run_paths: &RunPaths,
    max_episodes: usize,
    profile: &ResearchProfile,
    deps: &ReviewDeps,
    usage_tracker: &UsageTracker,
) -> Vec<PodcastTranscript> {
    if max_episodes == 0 {
        return Vec::new();
    }
    let query = build_media_query(prompt, profile, "podcast");
    let _permit = deps.search_limiter.acquire().await;
    let page = match deps
        .search_provider
        .search(
            &query,
            search_result_request_size(max_episodes, &deps.settings),
        )
        .await
    {
        Ok(p) => {
            drop(_permit);
            usage_tracker.add_search(&p);
            p
        }
        Err(_) => return Vec::new(),
    };

    let episodes = select_podcast_episodes(&deps.http_client, &page.hits, max_episodes).await;
    if episodes.is_empty() {
        return Vec::new();
    }

    let mut transcripts = transcribe_podcast_episodes_with_timeout(
        &deps.http_client,
        &episodes,
        &run_paths.videos,
        &run_paths.transcripts,
        &deps.settings.whisper_model,
        deps.settings.podcast_ingest_timeout_seconds,
    )
    .await;

    if !transcripts.is_empty() && deps.settings.podcast_summarize_transcripts {
        let sem = Arc::new(Semaphore::new(
            deps.settings.podcast_summary_concurrency.max(1),
        ));
        let futs = transcripts.into_iter().map(|mut item| {
            let sem = sem.clone();
            let llm = deps.llm.clone();
            let model = deps.settings.podcast_summary_model.clone();
            let max_chars = deps.settings.podcast_transcript_max_chars;
            async move {
                let _permit = sem.acquire_owned().await.ok();
                let prompt = build_transcript_summary_prompt(
                    &item.transcript,
                    item.title.as_deref(),
                    &item.url,
                    "podcast",
                );
                let usage = match llm
                    .run(LlmRequest::text(prompt, Some(model.clone())).with_tier(ModelTier::Fast))
                    .await
                {
                    Ok(resp) if !resp.message.trim().is_empty() => {
                        item.transcript = clip_chars(&resp.message, max_chars);
                        Some((resp.usage, model))
                    }
                    _ => {
                        item.transcript = clip_chars(&item.transcript, max_chars);
                        None
                    }
                };
                (item, usage)
            }
        });
        let results = join_all(futs).await;
        transcripts = Vec::with_capacity(results.len());
        for (item, usage) in results {
            if let Some((u, model)) = usage {
                usage_tracker.add_llm(&u, Some(&model));
            }
            transcripts.push(item);
        }
    }

    if !transcripts.is_empty() {
        usage_tracker.add_source("podcast", transcripts.len());
    }
    transcripts
}

fn build_media_query(prompt: &str, profile: &ResearchProfile, source_kind: &str) -> String {
    match source_kind {
        "youtube" => match profile.mode {
            ResearchMode::Product => format!("{prompt} review comparison youtube"),
            ResearchMode::Tech => format!("{prompt} architecture benchmark talk youtube"),
            ResearchMode::Business => format!("{prompt} earnings analysis interview youtube"),
            ResearchMode::General => format!("{prompt} explainer interview youtube"),
            ResearchMode::Services | ResearchMode::Dining | ResearchMode::Science => {
                prompt.to_string()
            }
        },
        "podcast" => match profile.mode {
            ResearchMode::Product => format!("{prompt} podcast owner interview"),
            ResearchMode::Tech => format!("{prompt} engineering podcast discussion"),
            ResearchMode::Science => format!("{prompt} research podcast interview"),
            ResearchMode::Business => format!("{prompt} business podcast interview"),
            _ => format!("{prompt} podcast interview discussion"),
        },
        _ => prompt.to_string(),
    }
}

pub fn select_lanes(mut lanes: Vec<LaneSpec>, max_agents: usize) -> Vec<LaneSpec> {
    lanes.truncate(max_agents);
    lanes
}

pub fn allocate_lane_budgets(lanes: Vec<LaneSpec>, max_urls: usize) -> Vec<LaneSpec> {
    if lanes.is_empty() {
        return Vec::new();
    }
    let requested: usize = lanes.iter().map(|l| l.url_budget.unwrap_or(0)).sum();
    let n = lanes.len();
    let mut budgets = if max_urls < n {
        (0..n).map(|i| usize::from(i < max_urls)).collect()
    } else if requested == 0 {
        let base = max_urls / n;
        let mut b = vec![base; n];
        let rem = max_urls.saturating_sub(b.iter().sum());
        for idx in 0..rem {
            b[idx % n] += 1;
        }
        b
    } else {
        let scale = max_urls as f64 / requested as f64;
        let mut b: Vec<usize> = lanes
            .iter()
            .map(|l| (((l.url_budget.unwrap_or(1) as f64) * scale) as usize).max(1))
            .collect();
        let mut sum: usize = b.iter().sum();
        let mut idx = 0;
        while sum != max_urls {
            if sum < max_urls {
                b[idx % n] += 1;
                sum += 1;
            } else if b[idx % n] > 1 {
                b[idx % n] -= 1;
                sum -= 1;
            } else {
                // Guard against infinite loop if all entries are 1
                if b.iter().all(|&v| v <= 1) {
                    break;
                }
            }
            idx += 1;
        }
        b
    };

    lanes
        .into_iter()
        .zip(budgets.drain(..))
        .map(|(mut lane, budget)| {
            lane.url_budget = Some(budget);
            lane
        })
        .collect()
}

pub fn allocate_search_query_budgets(
    lanes: &[LaneSpec],
    max_search_queries: usize,
    per_lane_cap: usize,
) -> Vec<usize> {
    if lanes.is_empty() || max_search_queries == 0 || per_lane_cap == 0 {
        return vec![0; lanes.len()];
    }
    let mut budgets = vec![0usize; lanes.len()];
    let mut remaining = max_search_queries;
    let mut order: Vec<usize> = (0..lanes.len()).collect();
    order.sort_by(|&a, &b| {
        lanes[b]
            .url_budget
            .unwrap_or(1)
            .cmp(&lanes[a].url_budget.unwrap_or(1))
            .then_with(|| {
                lanes[b]
                    .seed_queries
                    .len()
                    .cmp(&lanes[a].seed_queries.len())
            })
            .then_with(|| lanes[b].name.cmp(&lanes[a].name))
    });

    while remaining > 0 {
        let mut allocated = false;
        for &idx in &order {
            if remaining == 0 {
                break;
            }
            if budgets[idx] >= per_lane_cap {
                continue;
            }
            budgets[idx] += 1;
            remaining -= 1;
            allocated = true;
        }
        if !allocated {
            break;
        }
    }
    budgets
}

fn seed_budget_for(total_budget: usize, ratio: f64) -> usize {
    if total_budget <= 3 {
        return total_budget;
    }
    let planned = (total_budget as f64 * ratio).round() as usize;
    planned.clamp(1, total_budget - 1)
}

fn initial_feedback_size(budget: usize, total_tasks: usize) -> usize {
    if total_tasks == 0 {
        return 0;
    }
    let target = (budget / 3).clamp(3, 5);
    total_tasks.min(target)
}

fn refinement_targets(budget: usize) -> Vec<usize> {
    if budget == 0 {
        return Vec::new();
    }
    if budget <= 3 {
        return (1..=budget).collect();
    }
    let first = ((budget as f64 * 0.3).round() as usize).max(1);
    let mut second = ((budget as f64 * 0.6) as usize).max(first + 1);
    if second >= budget {
        second = (budget - 1).max(first + 1);
    }
    let mut set = vec![first, second, budget];
    set.sort_unstable();
    set.dedup();
    set
}

fn search_result_request_size(target_count: usize, settings: &Settings) -> usize {
    if target_count == 0 {
        return 0;
    }
    settings
        .search_num_results
        .min((target_count * 2).max(settings.search_min_results_per_query))
}

fn exa_category_for_query(
    profile: &ResearchProfile,
    query_idx: usize,
    is_seed_round: bool,
) -> Option<&'static str> {
    if !is_seed_round || profile.exa_categories.is_empty() {
        return None;
    }
    if profile.exa_primary_category {
        if query_idx == 0 {
            return Some(profile.exa_categories[0]);
        }
        return None;
    }
    if query_idx == 0 {
        return None;
    }
    profile.exa_categories.get(query_idx - 1).copied()
}

fn lane_targets_reddit(lane: &LaneSpec, queries: &[SearchQuery]) -> bool {
    let mentions_reddit = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("reddit") || lower.contains("r/")
    };
    mentions_reddit(&lane.name)
        || mentions_reddit(&lane.goal)
        || queries.iter().any(|q| mentions_reddit(&q.query))
}

fn lane_targets_hn(lane: &LaneSpec, queries: &[SearchQuery]) -> bool {
    let mentions_hn = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("hacker news")
            || lower.contains("ycombinator")
            || lower
                .split(|c: char| !c.is_alphanumeric())
                .any(|tok| tok == "hn")
    };
    mentions_hn(&lane.name)
        || mentions_hn(&lane.goal)
        || queries.iter().any(|q| mentions_hn(&q.query))
}

fn store_url_records(storage: &Storage, run_id: &str, tasks: &[UrlTask]) {
    if tasks.is_empty() {
        return;
    }
    let records: Vec<UrlRecord> = tasks
        .iter()
        .map(|t| UrlRecord {
            run_id: run_id.to_string(),
            url: t.url.clone(),
            title: t.title.clone(),
            source_query: format!("{}: {}", t.lane_name, t.source_query),
            status: UrlStatus::Pending,
            html_path: None,
            markdown_path: None,
            error: None,
        })
        .collect();
    let _ = storage.insert_urls(&records);
}

fn build_evidence_snippets(url_tasks: &[UrlTask], markdown_dir: &Path) -> String {
    let mut snippets = Vec::new();
    for task in url_tasks {
        let Some(path) = find_url_artifact(markdown_dir, &task.url, ".md", task.title.as_deref())
        else {
            continue;
        };
        let raw = fs::read_to_string(path).unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        snippets.push(format!("URL: {}\n{trimmed}", task.url));
    }
    snippets.join("\n\n")
}

fn build_lane_markdown(lane: &LaneSpec, url_tasks: &[UrlTask], markdown_dir: &Path) -> String {
    let mut parts = vec![
        format!("# Lane: {}", lane.name),
        lane.goal.clone(),
        String::new(),
    ];
    for task in url_tasks {
        let Some(path) = find_url_artifact(markdown_dir, &task.url, ".md", task.title.as_deref())
        else {
            continue;
        };
        let raw = fs::read_to_string(path).unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let title = task.title.as_deref().unwrap_or("(untitled)");
        parts.push(format!("## {title}\nURL: {}\n\n{trimmed}\n", task.url));
    }
    parts.join("\n")
}

fn build_raw_synthesis_context(
    lane_results: &[LaneResult],
    markdown_dir: &Path,
    youtube_transcripts: &[YouTubeTranscript],
    podcast_transcripts: &[PodcastTranscript],
) -> String {
    let mut parts = Vec::new();
    for lane in lane_results {
        let mut lane_docs = Vec::new();
        for task in &lane.url_tasks {
            let Some(path) =
                find_url_artifact(markdown_dir, &task.url, ".md", task.title.as_deref())
            else {
                continue;
            };
            let raw = fs::read_to_string(path).unwrap_or_default();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let title = task.title.as_deref().unwrap_or("(untitled)");
            lane_docs.push(format!("## {title}\nURL: {}\n\n{trimmed}\n", task.url));
        }
        if !lane_docs.is_empty() {
            parts.push(format!("# Lane: {}\n{}\n", lane.lane_name, lane.goal));
            parts.extend(lane_docs);
        }
    }
    let yt_docs: Vec<String> = youtube_transcripts
        .iter()
        .filter(|v| !v.transcript.trim().is_empty())
        .map(|v| {
            format!(
                "## {}\nURL: {}\n\n{}\n",
                v.title.as_deref().unwrap_or("(untitled)"),
                v.url,
                v.transcript.trim()
            )
        })
        .collect();
    if !yt_docs.is_empty() {
        parts.push("# Video Transcripts\n".to_string());
        parts.extend(yt_docs);
    }
    let pod_docs: Vec<String> = podcast_transcripts
        .iter()
        .filter(|p| !p.transcript.trim().is_empty())
        .map(|p| {
            format!(
                "## {}\nURL: {}\n\n{}\n",
                p.title.as_deref().unwrap_or("(untitled)"),
                p.url,
                p.transcript.trim()
            )
        })
        .collect();
    if !pod_docs.is_empty() {
        parts.push("# Podcast Transcripts\n".to_string());
        parts.extend(pod_docs);
    }
    parts.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn build_lane_context_packets(
    prompt: &str,
    lane_results: &[LaneResult],
    markdown_dir: &Path,
    youtube_transcripts: &[YouTubeTranscript],
    podcast_transcripts: &[PodcastTranscript],
    profile: &ResearchProfile,
    settings: &Settings,
    shared_state: Option<&SharedSearchState>,
) -> (Vec<LaneContextPacket>, Vec<SourceCard>) {
    let mut packets = Vec::new();
    let mut all_cards = Vec::new();
    for lane in lane_results {
        let cards = build_source_cards_for_lane(
            prompt,
            &lane.lane_name,
            &lane.goal,
            markdown_dir,
            &lane.url_tasks,
            settings.evidence_max_chars,
            shared_state,
        );
        all_cards.extend(cards.iter().cloned());
        let packed = pack_source_cards(
            &cards,
            |cards_md| {
                build_lane_synthesis_prompt(prompt, &lane.lane_name, &lane.goal, cards_md, profile)
            },
            settings.synthesis_merge_target_tokens,
            settings.synthesis_merge_hard_max_tokens,
            settings.synthesis_merge_max_sources,
            settings,
        );
        if !packed.is_empty() {
            packets.push(LaneContextPacket {
                lane_name: lane.lane_name.clone(),
                lane_goal: lane.goal.clone(),
                cards: packed,
            });
        }
    }

    let yt_cards: Vec<SourceCard> = youtube_transcripts
        .iter()
        .filter_map(|t| {
            build_source_card(
                prompt,
                "Video Evidence",
                "Supplementary evidence from YouTube transcripts",
                &t.url,
                t.title.as_deref(),
                &t.transcript,
                None,
                settings.evidence_max_chars,
            )
        })
        .collect();
    all_cards.extend(yt_cards.iter().cloned());
    if !yt_cards.is_empty() {
        let packed = pack_source_cards(
            &yt_cards,
            |md| {
                build_lane_synthesis_prompt(
                    prompt,
                    "Video Evidence",
                    "Supplementary evidence from YouTube transcripts",
                    md,
                    profile,
                )
            },
            settings.synthesis_merge_target_tokens,
            settings.synthesis_merge_hard_max_tokens,
            settings.synthesis_merge_max_sources,
            settings,
        );
        if !packed.is_empty() {
            packets.push(LaneContextPacket {
                lane_name: "Video Evidence".to_string(),
                lane_goal: "Supplementary evidence from YouTube transcripts".to_string(),
                cards: packed,
            });
        }
    }

    let pod_cards: Vec<SourceCard> = podcast_transcripts
        .iter()
        .filter_map(|t| {
            build_source_card(
                prompt,
                "Podcast Evidence",
                "Supplementary evidence from podcast transcripts",
                &t.url,
                t.title.as_deref(),
                &t.transcript,
                None,
                settings.evidence_max_chars,
            )
        })
        .collect();
    all_cards.extend(pod_cards.iter().cloned());
    if !pod_cards.is_empty() {
        let packed = pack_source_cards(
            &pod_cards,
            |md| {
                build_lane_synthesis_prompt(
                    prompt,
                    "Podcast Evidence",
                    "Supplementary evidence from podcast transcripts",
                    md,
                    profile,
                )
            },
            settings.synthesis_merge_target_tokens,
            settings.synthesis_merge_hard_max_tokens,
            settings.synthesis_merge_max_sources,
            settings,
        );
        if !packed.is_empty() {
            packets.push(LaneContextPacket {
                lane_name: "Podcast Evidence".to_string(),
                lane_goal: "Supplementary evidence from podcast transcripts".to_string(),
                cards: packed,
            });
        }
    }

    (packets, all_cards)
}

fn build_source_cards_for_lane(
    prompt: &str,
    lane_name: &str,
    lane_goal: &str,
    markdown_dir: &Path,
    url_tasks: &[UrlTask],
    evidence_max_chars: usize,
    shared_state: Option<&SharedSearchState>,
) -> Vec<SourceCard> {
    url_tasks
        .iter()
        .filter_map(|task| {
            let path = find_url_artifact(markdown_dir, &task.url, ".md", task.title.as_deref())?;
            let raw = fs::read_to_string(path).ok()?;
            let mut card = build_source_card(
                prompt,
                lane_name,
                lane_goal,
                &task.url,
                task.title.as_deref(),
                &raw,
                Some(&task.source_query),
                evidence_max_chars,
            )?;
            let merged = shared_state
                .map(|st| st.discoveries_for(&task.url))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| task.discoveries.clone());
            card.discoveries = merged;
            Some(card)
        })
        .collect()
}

fn persist_followup_artifacts(
    run_dir: &Path,
    run_id: &str,
    prompt: &str,
    synthesis_markdown: &str,
    source_cards: Vec<SourceCard>,
    youtube_transcripts: &[YouTubeTranscript],
    podcast_transcripts: &[PodcastTranscript],
) -> Result<()> {
    let memory = FollowupMemory {
        run_id: run_id.to_string(),
        prompt: prompt.to_string(),
        synthesis_markdown: synthesis_markdown.to_string(),
        source_cards,
    };
    fs::write(
        run_dir.join(FOLLOWUP_MEMORY_FILENAME),
        serde_json::to_string_pretty(&memory)?,
    )?;
    fs::write(
        run_dir.join(YOUTUBE_TRANSCRIPTS_FILENAME),
        serde_json::to_string_pretty(youtube_transcripts)?,
    )?;
    fs::write(
        run_dir.join(PODCAST_TRANSCRIPTS_FILENAME),
        serde_json::to_string_pretty(podcast_transcripts)?,
    )?;
    Ok(())
}

fn log_usage_snapshot(snapshot: &UsageSnapshot) {
    info!(
        "LLM usage: input={} output={} total={} requests={}",
        snapshot.input_tokens,
        snapshot.output_tokens,
        snapshot.total_tokens(),
        snapshot.requests
    );
    if snapshot.search_requests > 0 {
        info!(
            "Search usage: requests={} requested_results={} returned_results={}",
            snapshot.search_requests,
            snapshot.search_requested_results,
            snapshot.search_returned_results
        );
    }
    if let Some(cost) = snapshot.search_cost_total_usd {
        let label = if snapshot.search_cost_any_estimated {
            " (includes estimates)"
        } else {
            ""
        };
        info!("Search spend total: ${cost:.6}{label}");
    }
    if let Some(credits) = snapshot.search_credit_total {
        info!("Search credit total: {credits:.2}");
    }
    if !snapshot.sources.is_empty() {
        let summary: Vec<String> = snapshot
            .sources
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        info!("Source counts: {}", summary.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_lane_and_search_budgets_fairly() {
        let lanes = vec![
            LaneSpec {
                name: "A".into(),
                goal: "g".into(),
                seed_queries: vec![],
                url_budget: Some(10),
            },
            LaneSpec {
                name: "B".into(),
                goal: "g".into(),
                seed_queries: vec![],
                url_budget: Some(30),
            },
        ];
        let allocated = allocate_lane_budgets(lanes, 20);
        let sum: usize = allocated.iter().filter_map(|l| l.url_budget).sum();
        assert_eq!(sum, 20);
        assert!(allocated[1].url_budget > allocated[0].url_budget);

        let search_budgets = allocate_search_query_budgets(&allocated, 7, 5);
        assert_eq!(search_budgets.iter().sum::<usize>(), 7);
    }

    #[test]
    fn preserves_full_discovery_provenance_in_followup_memory() {
        use crate::retrieval::Discovery;

        let tmp = tempfile::tempdir().unwrap();
        let md_dir = tmp.path().join("markdown");
        fs::create_dir_all(&md_dir).unwrap();
        let url = "https://appliances.test/bosch-800";
        let title = Some("Bosch 800 Review");
        let md_path = md_dir.join(url_to_filename(url, ".md", title));
        fs::write(
            &md_path,
            "Measured at 42 dB over 100 apartment wash cycles.\nHowever, wide bowls can catch on lower tines.\nWe recommend Bosch 800 for quiet kitchens.",
        )
        .unwrap();

        let discoveries = vec![
            Discovery {
                provider: "exa".into(),
                query: "Bosch 800 decibel measurement".into(),
                rank: 1,
            },
            Discovery {
                provider: "exa".into(),
                query: "Bosch 800 quiet apartment review".into(),
                rank: 2,
            },
        ];

        let lane_results = vec![LaneResult {
            lane_name: "Acoustics".into(),
            goal: "Measure decibels".into(),
            url_tasks: vec![UrlTask {
                url: url.into(),
                title: title.map(ToOwned::to_owned),
                source_query: "Bosch 800 decibel measurement".into(),
                lane_name: "Acoustics".into(),
                provider_name: Some("exa".into()),
                provider_markdown: None,
                provider_html: None,
                provider_snippet: None,
                fused_score: 0.032,
                discoveries: discoveries.clone(),
            }],
        }];

        let settings = Settings::from_env_map(&std::collections::HashMap::new());
        let profile = resolve_research_profile("best quiet dishwasher", None);
        let (_, cards) = build_lane_context_packets(
            "best quiet dishwasher",
            &lane_results,
            &md_dir,
            &[],
            &[],
            &profile,
            &settings,
            None,
        );
        persist_followup_artifacts(
            tmp.path(),
            "run-prov",
            "best quiet dishwasher",
            "# Research Synthesis\nSummary",
            cards,
            &[],
            &[],
        )
        .unwrap();

        let raw = fs::read_to_string(tmp.path().join(FOLLOWUP_MEMORY_FILENAME)).unwrap();
        let loaded: FollowupMemory = serde_json::from_str(&raw).unwrap();
        assert_eq!(loaded.source_cards.len(), 1);
        assert_eq!(loaded.source_cards[0].discoveries.len(), 2);
        assert_eq!(loaded.source_cards[0].discoveries[0].rank, 1);
        assert_eq!(loaded.source_cards[0].discoveries[1].rank, 2);
    }
}
