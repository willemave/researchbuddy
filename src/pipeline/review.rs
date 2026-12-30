//! Concurrent multi-lane review workflow orchestration.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Result};
use chrono::Utc;
use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::Settings;
use crate::constants::{
    FOLLOWUP_MEMORY_FILENAME, PODCAST_TRANSCRIPTS_FILENAME, YOUTUBE_TRANSCRIPTS_FILENAME,
};
use crate::domain::{
    FollowupMemory, LaneSpec, PodcastTranscript, ResearchMode, ReviewRunRequest, ReviewRunResult,
    ReviewRunStats, RunPaths, RunRecord, RunStatus, SearchUsageSnapshot, SourceCard, SourceKind,
    UsageSnapshot, UsageTracker, YouTubeTranscript,
};
use crate::llm::{build_transcript_summary_prompt, LlmRequest, LlmRunner, ModelTier};
use crate::pipeline::evidence::EvidenceSet;
use crate::pipeline::gap_closure::close_gaps;
use crate::pipeline::lane::{lane_targets_hn, lane_targets_reddit, run_lane, LaneJob};
use crate::pipeline::planning::plan_lanes;
use crate::pipeline::reporter::RunReporter;
use crate::pipeline::search_state::{
    search_result_request_size, web_search, SharedSearchState, WebSearch,
};
use crate::pipeline::synthesis::{synthesize_lanes, synthesize_report, SynthesisCtx};
use crate::pipeline::telemetry::TelemetryLog;
use crate::pipeline::x_lane::XLane;
use crate::providers::browser::{build_http_client, BrowserFetcher, LazyChromiumFetcher};
use crate::providers::media::{
    podcast::{select_podcast_episodes, transcribe_podcast_episodes_with_timeout},
    x::XClient,
    youtube::transcribe_youtube_videos_with_timeout,
};
use crate::providers::search::{SearchLimiter, SearchProvider};
use crate::storage::{build_run_paths, Storage};
use crate::text::{clip_chars, resolve_research_profile, ResearchProfile};

/// Everything one run shares across its lanes, page reads and searches.
pub(crate) struct RunCtx<'a> {
    pub(crate) run_id: &'a str,
    pub(crate) request: &'a ReviewRunRequest,
    pub(crate) run_paths: &'a RunPaths,
    pub(crate) profile: &'a ResearchProfile,
    pub(crate) deps: &'a ReviewDeps,
    pub(crate) usage: &'a UsageTracker,
    pub(crate) searches: SharedSearchState,
    pub(crate) telemetry: TelemetryLog,
}

pub struct ReviewDeps {
    pub settings: Settings,
    pub storage: Storage,
    pub llm: Arc<dyn LlmRunner>,
    pub search_provider: Arc<SearchProvider>,
    pub search_limiter: Arc<SearchLimiter>,
    pub http_client: reqwest::Client,
    pub browser: Arc<dyn BrowserFetcher>,
    /// `None` without an X token.
    pub x_client: Option<XClient>,
    pub reporter: Arc<dyn RunReporter>,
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
        let search_limiter = SearchLimiter::default();
        let storage = Storage::new(settings.database_path.clone());
        let browser: Arc<dyn BrowserFetcher> = Arc::new(LazyChromiumFetcher::new(allow_headful));
        let x_client = (!settings.x_bearer_token.is_empty())
            .then(|| XClient::new(http_client.clone(), settings.x_bearer_token.clone()));
        Ok(Self {
            settings,
            storage,
            llm,
            search_provider,
            search_limiter: Arc::new(search_limiter),
            http_client,
            browser,
            x_client,
            reporter,
        })
    }
}

/// Start and persist a brand-new review run.
pub async fn run_new_review(
    request: &ReviewRunRequest,
    deps: &ReviewDeps,
) -> Result<ReviewRunResult> {
    run_review(request, deps, None, true).await
}

/// Execute a review run whose database record was already admitted by `start`.
pub async fn run_admitted_review(
    request: &ReviewRunRequest,
    deps: &ReviewDeps,
    run_id: String,
) -> Result<ReviewRunResult> {
    run_review(request, deps, Some(run_id), false).await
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
            log_usage_snapshot(&usage_tracker.snapshot());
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
    let ctx = RunCtx {
        run_id,
        request,
        run_paths,
        profile,
        deps,
        usage: usage_tracker,
        searches: SharedSearchState::default(),
        telemetry: TelemetryLog::create(&run_paths.run)?,
    };

    let x_lane = XLane::resolve(&ctx)?;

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
        collect_podcast_transcripts(&ctx, pod_limit),
        plan_lanes(
            &request.prompt,
            profile,
            &deps.settings,
            x_lane.as_ref().map_or(0, XLane::query_count),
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
    let lane_futs =
        lanes
            .into_iter()
            .zip(search_budgets)
            .enumerate()
            .map(|(idx, (lane, search_budget))| {
                let job = LaneJob {
                    lane,
                    search_budget,
                    reddit_fallback: profile.use_reddit_search
                        && !any_lane_targets_reddit
                        && idx == 0,
                    hn_fallback: profile.use_hn_search && !any_lane_targets_hn && idx == 0,
                    refinement_rounds: deps.settings.refinement_rounds,
                };
                run_lane(&ctx, job)
            });
    let search_x = async {
        match &x_lane {
            Some(lane) => lane.run(&ctx, &lane_plan.x_queries).await,
            None => None,
        }
    };
    let (lane_results, x_posts) = tokio::join!(join_all(lane_futs), search_x);

    let mut evidence = EvidenceSet::default();
    for lane in &lane_results {
        evidence.add_lane(&ctx, lane);
    }
    evidence.add_transcripts(
        &ctx,
        "Video Evidence",
        "Supplementary evidence from YouTube transcripts",
        youtube_transcripts
            .iter()
            .map(|t| (t.url.as_str(), t.title.as_deref(), t.transcript.as_str())),
    );
    evidence.add_transcripts(
        &ctx,
        "Podcast Evidence",
        "Supplementary evidence from podcast transcripts",
        podcast_transcripts
            .iter()
            .map(|t| (t.url.as_str(), t.title.as_deref(), t.transcript.as_str())),
    );
    if !evidence.has_non_x_cards() {
        if let Some(sample) = ctx.searches.total_failure() {
            bail!("{sample}; withholding unsupported synthesis");
        }
        bail!("no evidence could be retrieved from non-X search or media sources; withholding unsupported synthesis");
    }

    // Added after the check above, because posts alone do not support a report.
    if let Some(posts) = &x_posts {
        evidence.add_lane(&ctx, posts);
    }

    let synthesis = SynthesisCtx {
        prompt: &request.prompt,
        profile,
        settings: &deps.settings,
        llm: deps.llm.as_ref(),
        usage: Some(usage_tracker),
        model_override: request.sub_agent_model.as_deref(),
    };
    evidence.number_sources();
    let packets = evidence.packets(&ctx, 0);
    if !packets.iter().any(|packet| {
        packet
            .cards
            .iter()
            .any(|card| card.source_kind != SourceKind::X.as_str())
    }) {
        bail!("no evidence from non-X sources fits the synthesis token limits; withholding unsupported synthesis");
    }
    let mut summaries = synthesize_lanes(synthesis, packets).await?;
    if deps.settings.synthesis_gap_closure_enabled {
        let first_new = evidence.lanes.len();
        if let Some(lane) = close_gaps(&ctx, synthesis, &summaries).await {
            evidence.add_lane(&ctx, &lane);
            evidence.number_sources();
            summaries.extend(synthesize_lanes(synthesis, evidence.packets(&ctx, first_new)).await?);
        }
    }
    if summaries.is_empty() {
        bail!("no source fits the synthesis token limits; withholding unsupported synthesis");
    }
    let synthesis_markdown = synthesize_report(synthesis, summaries).await?;

    info!("Synthesis complete");

    let synthesis_path = run_paths.run.join("synthesis.md");
    fs::write(&synthesis_path, &synthesis_markdown)?;

    persist_followup_artifacts(
        &run_paths.run,
        run_id,
        &request.prompt,
        &synthesis_markdown,
        evidence.into_cards(),
        &youtube_transcripts,
        &podcast_transcripts,
    )?;

    Ok(synthesis_markdown)
}

trait TranscriptItem {
    fn url(&self) -> &str;
    fn title(&self) -> Option<&str>;
    fn transcript(&self) -> &str;
    fn set_transcript(&mut self, text: String);
}

impl TranscriptItem for YouTubeTranscript {
    fn url(&self) -> &str {
        &self.url
    }
    fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }
    fn transcript(&self) -> &str {
        &self.transcript
    }
    fn set_transcript(&mut self, text: String) {
        self.transcript = text;
    }
}

impl TranscriptItem for PodcastTranscript {
    fn url(&self) -> &str {
        &self.url
    }
    fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }
    fn transcript(&self) -> &str {
        &self.transcript
    }
    fn set_transcript(&mut self, text: String) {
        self.transcript = text;
    }
}

struct TranscriptSummaryConfig<'a> {
    enabled: bool,
    source_label: &'a str,
    model: &'a str,
    concurrency: usize,
    max_chars: usize,
}

async fn summarize_transcripts<T: TranscriptItem>(
    transcripts: Vec<T>,
    config: TranscriptSummaryConfig<'_>,
    llm: &Arc<dyn LlmRunner>,
    usage_tracker: &UsageTracker,
) -> Vec<T> {
    if transcripts.is_empty() || !config.enabled {
        return transcripts;
    }
    let sem = Arc::new(Semaphore::new(config.concurrency.max(1)));
    let futs = transcripts.into_iter().map(|mut item| {
        let sem = sem.clone();
        let llm = llm.clone();
        let model = config.model.to_string();
        let max_chars = config.max_chars;
        let source_label = config.source_label;
        async move {
            let _permit = sem.acquire_owned().await.ok();
            let prompt = build_transcript_summary_prompt(
                item.transcript(),
                item.title(),
                item.url(),
                source_label,
            );
            let usage = match llm
                .run(LlmRequest::text(prompt, Some(model.clone())).with_tier(ModelTier::Fast))
                .await
            {
                Ok(resp) if !resp.message.trim().is_empty() => {
                    item.set_transcript(clip_chars(&resp.message, max_chars));
                    Some((resp.usage, model))
                }
                _ => {
                    let clipped = clip_chars(item.transcript(), max_chars);
                    item.set_transcript(clipped);
                    None
                }
            };
            (item, usage)
        }
    });
    let results = join_all(futs).await;
    let mut out = Vec::with_capacity(results.len());
    for (item, usage) in results {
        if let Some((u, model)) = usage {
            usage_tracker.add_llm(&u, Some(&model));
        }
        out.push(item);
    }
    out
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
    let transcripts = transcribe_youtube_videos_with_timeout(
        &query,
        max_videos,
        &run_paths.videos,
        &run_paths.transcripts,
        &settings.whisper_model,
        settings.youtube_ingest_timeout_seconds,
    )
    .await;

    let transcripts = summarize_transcripts(
        transcripts,
        TranscriptSummaryConfig {
            enabled: settings.youtube_summarize_transcripts,
            source_label: "YouTube",
            model: &settings.youtube_summary_model,
            concurrency: settings.youtube_summary_concurrency,
            max_chars: settings.youtube_transcript_max_chars,
        },
        &llm,
        usage_tracker,
    )
    .await;

    if !transcripts.is_empty() {
        usage_tracker.add_source("youtube", transcripts.len());
    }
    transcripts
}

async fn collect_podcast_transcripts(
    ctx: &RunCtx<'_>,
    max_episodes: usize,
) -> Vec<PodcastTranscript> {
    if max_episodes == 0 {
        return Vec::new();
    }
    let RunCtx {
        deps,
        run_paths,
        usage: usage_tracker,
        ..
    } = ctx;
    let query = build_media_query(&ctx.request.prompt, ctx.profile, "podcast");
    let search = WebSearch {
        lane: "Podcast Evidence",
        round: 0,
        query: &query,
        intent: "find podcast episodes",
        category: None,
        limit: search_result_request_size(max_episodes, &deps.settings),
    };
    let Some(page) = web_search(ctx, search).await.page else {
        return Vec::new();
    };

    let episodes = select_podcast_episodes(&deps.http_client, &page.hits, max_episodes).await;
    if episodes.is_empty() {
        return Vec::new();
    }

    let transcripts = transcribe_podcast_episodes_with_timeout(
        &deps.http_client,
        &episodes,
        &run_paths.videos,
        &run_paths.transcripts,
        &deps.settings.whisper_model,
        deps.settings.podcast_ingest_timeout_seconds,
    )
    .await;

    let transcripts = summarize_transcripts(
        transcripts,
        TranscriptSummaryConfig {
            enabled: deps.settings.podcast_summarize_transcripts,
            source_label: "podcast",
            model: &deps.settings.podcast_summary_model,
            concurrency: deps.settings.podcast_summary_concurrency,
            max_chars: deps.settings.podcast_transcript_max_chars,
        },
        &deps.llm,
        usage_tracker,
    )
    .await;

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
    if let Some(posts) = snapshot.search_usage_by_provider.get("x") {
        let authors = snapshot.content_usage_by_provider.get("x");
        let cost = |usage: &SearchUsageSnapshot| usage.cost_total_usd.unwrap_or(0.0);
        let unknown =
            posts.unknown_cost_requests + authors.map_or(0, |usage| usage.unknown_cost_requests);
        let unknown_note = if unknown > 0 {
            format!(" (+ {unknown} lost request(s) with unknown billing)")
        } else {
            String::new()
        };
        info!(
            "X spend (estimated, part of the total): ${:.3} for {} posts and {} authors{unknown_note}",
            cost(posts) + authors.map_or(0.0, cost),
            posts.returned_results,
            authors.map_or(0, |usage| usage.returned_results)
        );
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
    use crate::domain::ExecutionMode;

    #[test]
    fn allocates_lane_and_search_budgets_fairly() {
        let lanes = vec![
            LaneSpec {
                name: "A".into(),
                goal: "g".into(),
                seed_queries: vec![],
                url_budget: Some(10),
                execution_mode: ExecutionMode::Parallel,
            },
            LaneSpec {
                name: "B".into(),
                goal: "g".into(),
                seed_queries: vec![],
                url_budget: Some(30),
                execution_mode: ExecutionMode::Parallel,
            },
        ];
        let allocated = allocate_lane_budgets(lanes, 20);
        let sum: usize = allocated.iter().filter_map(|l| l.url_budget).sum();
        assert_eq!(sum, 20);
        assert!(allocated[1].url_budget > allocated[0].url_budget);

        let search_budgets = allocate_search_query_budgets(&allocated, 7, 5);
        assert_eq!(search_budgets.iter().sum::<usize>(), 7);
    }

    #[tokio::test]
    async fn summarize_transcripts_handles_disabled_summary_blank_error_and_usage() {
        use crate::domain::LlmUsage;
        use crate::llm::LlmResponse;

        struct StubLlm;
        #[async_trait::async_trait]
        impl LlmRunner for StubLlm {
            async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
                if req.prompt.contains("https://ok.test") {
                    return Ok(LlmResponse {
                        message: "Concise summary of the test".into(),
                        usage: LlmUsage {
                            input_tokens: 100,
                            output_tokens: 20,
                            requests: 1,
                            cached_input_tokens: 0,
                        },
                        thread_id: None,
                    });
                }
                if req.prompt.contains("https://blank.test") {
                    return Ok(LlmResponse {
                        message: "   \n ".into(),
                        usage: LlmUsage {
                            input_tokens: 50,
                            output_tokens: 1,
                            requests: 1,
                            cached_input_tokens: 0,
                        },
                        thread_id: None,
                    });
                }
                bail!("simulated llm failure")
            }
        }

        let make = |url: &str, text: &str| YouTubeTranscript {
            url: url.into(),
            title: Some("Title".into()),
            transcript: text.into(),
        };
        let llm: Arc<dyn LlmRunner> = Arc::new(StubLlm);

        // Disabled mode preserves original transcripts and records zero LLM calls.
        let usage = UsageTracker::new();
        let disabled = summarize_transcripts(
            vec![make("https://ok.test", "Original raw transcript text")],
            TranscriptSummaryConfig {
                enabled: false,
                source_label: "YouTube",
                model: "fast-model",
                concurrency: 2,
                max_chars: 12,
            },
            &llm,
            &usage,
        )
        .await;
        assert_eq!(disabled[0].transcript, "Original raw transcript text");
        assert_eq!(usage.snapshot().requests, 0);

        // Enabled mode summarizes valid items, clips raw fallback on blank/error, and accounts usage.
        let usage = UsageTracker::new();
        let summarized = summarize_transcripts(
            vec![
                make("https://ok.test", "Raw ok transcript"),
                make("https://blank.test", "Raw blank fallback transcript"),
                make("https://err.test", "Raw error fallback transcript"),
            ],
            TranscriptSummaryConfig {
                enabled: true,
                source_label: "YouTube",
                model: "fast-model",
                concurrency: 2,
                max_chars: 15,
            },
            &llm,
            &usage,
        )
        .await;
        assert_eq!(summarized[0].transcript, "Concise summary");
        assert_eq!(summarized[1].transcript, "Raw blank fallb");
        assert_eq!(summarized[2].transcript, "Raw error fallb");
        let snap = usage.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.input_tokens, 100);
        assert_eq!(snap.output_tokens, 20);
        assert!(snap.per_model.contains_key("fast-model"));
    }
}
