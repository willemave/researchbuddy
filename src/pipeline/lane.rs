//! One research lane: seed searches, page reads, then refinement rounds on what was found.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::domain::{
    ExecutionMode, LaneResult, LaneSpec, QueryPurpose, RefinementStatus, SearchQuery, SourceKind,
    UrlRecord, UrlStatus, UrlTask,
};
use crate::llm::RefinementInput;
use crate::pipeline::crawl::read_page;
use crate::pipeline::refinement::refine_lane_queries;
use crate::pipeline::review::RunCtx;
use crate::pipeline::search_state::{search_result_request_size, web_search, WebSearch};
use crate::pipeline::telemetry::{
    SearchOutcome, SearchSource, SelectionReason, StopReason, TelemetryEvent,
};
use crate::providers::media::hackernews::search_hn_pages;
use crate::providers::media::reddit::{reddit_search_available, search_reddit_pages};
use crate::providers::search::{SearchAttempt, SearchHit, SearchPage};
use crate::retrieval::{
    canonical_url, expand_queries, group_hits, is_text_relevant, rank_by_coverage, rank_unclaimed,
    CoveredHit, SentQuery,
};
use crate::storage::{find_url_artifact, slugify};
use crate::text::{distill_source_for_query, shape_query, ResearchProfile};

const SEED_ROUND: usize = 0;
/// Queries the refiner may suggest per round. The search budget may allow fewer.
const MAX_QUERIES_PER_ROUND: usize = 4;
/// Other URLs of a work to try when its best version cannot be read.
const MAX_ALTERNATES: usize = 2;
// Limits on what one refinement prompt quotes from the pages read so far.
const PASSAGE_CHARS_PER_PAGE: usize = 1200;
const PASSAGE_CHARS_TOTAL: usize = 16_000;

pub(crate) struct LaneJob {
    pub(crate) lane: LaneSpec,
    /// Web searches this lane may send.
    pub(crate) search_budget: usize,
    /// Search Reddit / Hacker News from this lane because no lane targets them.
    pub(crate) reddit_fallback: bool,
    pub(crate) hn_fallback: bool,
    pub(crate) refinement_rounds: usize,
}

/// A search result this lane may read.
struct Candidate {
    task: UrlTask,
    /// Canonical URLs and ids of the work.
    keys: Vec<String>,
    /// Canonical URLs already attempted and failed for this work.
    failed_urls: Vec<String>,
    alternates: VecDeque<SearchHit>,
    purpose_queries: Vec<(QueryPurpose, String)>,
    round: usize,
    intent: String,
    reason: SelectionReason,
}

struct SearchRound {
    selected: Vec<Candidate>,
    requests_sent: usize,
}

struct LaneRun<'a> {
    ctx: &'a RunCtx<'a>,
    job: LaneJob,
    url_budget: usize,
    searches_left: usize,
    /// Results that did not fit the URL budget, newest round first. They replace failed reads.
    reserve: VecDeque<Candidate>,
    /// Bounds the extra reads, so a lane of dead links stops.
    backfills_left: usize,
    /// Pages read with usable text.
    read: Vec<UrlTask>,
    purposes_met: HashSet<QueryPurpose>,
    executed_queries: Vec<String>,
    /// What the last refinement asked to keep in mind.
    entities: Vec<String>,
    unresolved_claims: Vec<String>,
}

/// One search-then-read step of a dependent lane.
#[derive(Debug, PartialEq, Eq)]
struct Stage {
    queries: usize,
    /// Pages the lane may hold when the stage ends, so unused slots move to the next stage.
    pages_by_end: usize,
}

impl Candidate {
    /// Record the current URL as failed and switch to the next URL of the same work, if any.
    fn advance_version(&mut self) -> bool {
        if let Some(dead) = canonical_url(&self.task.url) {
            self.failed_urls.push(dead);
        }
        let Some(hit) = self.alternates.pop_front() else {
            return false;
        };
        self.reason = SelectionReason::AlternateVersion;
        let prev_title = self.task.title.take();
        self.task.url = hit.url;
        self.task.title = hit.title.or(prev_title);
        self.task.published_date = hit.published_date;
        self.task.provider_markdown = hit.markdown;
        self.task.provider_html = hit.html;
        self.task.provider_snippet = hit.snippet;
        true
    }
}

pub(crate) async fn run_lane(ctx: &RunCtx<'_>, job: LaneJob) -> LaneResult {
    let started = Instant::now();
    let url_budget = job.lane.url_budget.unwrap_or(0);
    let mut run = LaneRun {
        ctx,
        url_budget,
        searches_left: job
            .search_budget
            .min(ctx.deps.settings.search_query_budget_per_lane),
        reserve: VecDeque::new(),
        backfills_left: url_budget,
        read: Vec::new(),
        purposes_met: HashSet::new(),
        executed_queries: Vec::new(),
        entities: Vec::new(),
        unresolved_claims: Vec::new(),
        job,
    };
    let stop_reason = if url_budget == 0 {
        StopReason::NoUrlBudget
    } else {
        run.research().await
    };

    let LaneRun { job, read, .. } = run;
    ctx.telemetry.record(&TelemetryEvent::LaneDone {
        lane: &job.lane.name,
        usable_evidence: read.len(),
        stop_reason,
        latency_ms: started.elapsed().as_millis() as u64,
    });
    if url_budget > 0 {
        let lane_md = build_lane_markdown(&job.lane, &read, &ctx.run_paths.markdown);
        let path = ctx
            .run_paths
            .lanes
            .join(format!("{}.md", slugify(&job.lane.name)));
        if let Err(err) = fs::write(&path, lane_md) {
            warn!("could not write {}: {err}", path.display());
        }
        ctx.deps.reporter.on_lane_done(&job.lane.name);
    }
    LaneResult {
        lane_name: job.lane.name,
        goal: job.lane.goal,
        url_tasks: read,
    }
}

impl LaneRun<'_> {
    async fn research(&mut self) -> StopReason {
        // Without refinement no later query can depend on an earlier page.
        match self.job.lane.execution_mode {
            ExecutionMode::Dependent if self.job.refinement_rounds > 0 => {
                self.research_in_stages().await
            }
            ExecutionMode::Dependent | ExecutionMode::Parallel => self.research_in_parallel().await,
        }
    }

    /// Read each stage's pages before planning the next stage's queries.
    async fn research_in_stages(&mut self) -> StopReason {
        let stages = dependent_stages(
            self.url_budget,
            self.searches_left,
            self.job.refinement_rounds,
        );
        let total_stages = stages.len();
        let mut read_before = self.read.len();
        for (round, stage) in stages.into_iter().enumerate() {
            let slots = stage.pages_by_end.saturating_sub(self.read.len());
            if slots == 0 {
                return StopReason::UrlBudgetFull;
            }
            let queries = if round == SEED_ROUND {
                let seeds = &self.job.lane.seed_queries;
                seeds.iter().take(stage.queries).cloned().collect()
            } else {
                if self.searches_left == 0 {
                    return StopReason::SearchBudgetUsed;
                }
                match self.next_queries(0, round, stage.queries).await {
                    Ok(queries) => queries,
                    Err(stop_reason) => return stop_reason,
                }
            };
            let batch = self.search(&queries, slots, round).await.selected;
            self.read_pages(batch).await;
            // If a stage yielded no new readable pages, stop rather than re-planning from stale evidence.
            if self.read.len() == read_before && round + 1 < total_stages {
                return StopReason::NoReadableEvidence;
            }
            read_before = self.read.len();
        }
        StopReason::RoundLimit
    }

    async fn research_in_parallel(&mut self) -> StopReason {
        let settings = &self.ctx.deps.settings;
        // Without refinement there is nothing to hold searches or URLs back for.
        let (seed_budget, seed_count) = if self.job.refinement_rounds == 0 {
            (self.url_budget, self.searches_left)
        } else {
            (
                seed_budget_for(self.url_budget, settings.seed_query_budget_ratio),
                self.searches_left
                    .min(settings.initial_search_queries_per_lane),
            )
        };
        let seed_queries: Vec<SearchQuery> = self
            .job
            .lane
            .seed_queries
            .iter()
            .take(seed_count)
            .cloned()
            .collect();

        let seed = self.search(&seed_queries, seed_budget, SEED_ROUND).await;
        info!(
            "Lane {} seed search collected {} urls ({} queries)",
            self.job.lane.name,
            seed.selected.len(),
            seed.requests_sent
        );
        let mut first_batch = seed.selected;
        let mut unread =
            first_batch.split_off(initial_feedback_size(seed_budget, first_batch.len()));
        self.read_pages(first_batch).await;

        let stop_reason = self.refine(&mut unread).await;
        self.read_pages(unread).await;
        stop_reason
    }

    async fn refine(&mut self, unread: &mut Vec<Candidate>) -> StopReason {
        // Only moves forward: a page dropped from the prompt must not return when the target grows.
        let mut evidence_start = 0;
        let targets = refinement_targets(self.url_budget);
        for (target, round) in targets
            .into_iter()
            .take(self.job.refinement_rounds)
            .zip(1..)
        {
            if self.searches_left == 0 {
                return StopReason::SearchBudgetUsed;
            }
            let budget_left = self
                .url_budget
                .saturating_sub(self.read.len() + unread.len());
            if budget_left == 0 {
                return StopReason::UrlBudgetFull;
            }
            let queries = match self.next_queries(evidence_start, round, usize::MAX).await {
                Ok(queries) => queries,
                Err(stop_reason) => return stop_reason,
            };
            let mut batch = self.search(&queries, budget_left, round).await.selected;
            if batch.is_empty() {
                continue;
            }
            unread.extend(batch.split_off(initial_feedback_size(target, batch.len())));
            self.read_pages(batch).await;
            evidence_start = evidence_start.max(self.read.len().saturating_sub(target));
        }
        StopReason::RoundLimit
    }

    /// Ask for the queries of a refinement round, or say why the lane should stop. The prompt
    /// quotes the pages read from `evidence_start` on.
    async fn next_queries(
        &mut self,
        evidence_start: usize,
        round: usize,
        limit: usize,
    ) -> Result<Vec<SearchQuery>, StopReason> {
        let ctx = self.ctx;
        let passages = self.attributed_passages(&self.read[evidence_start..]);
        if passages.is_empty() {
            return Err(StopReason::NoReadableEvidence);
        }
        let lane = &self.job.lane;
        let input = RefinementInput {
            prompt: &ctx.request.prompt,
            lane_name: &lane.name,
            lane_goal: &lane.goal,
            executed_queries: &self.executed_queries,
            covered_purposes: QueryPurpose::ALL
                .into_iter()
                .filter(|purpose| self.purposes_met.contains(purpose))
                .collect(),
            entities: &self.entities,
            unresolved_claims: &self.unresolved_claims,
            passages: &passages,
            max_queries: limit.min(self.searches_left).min(MAX_QUERIES_PER_ROUND),
        };
        let refinement = refine_lane_queries(
            &input,
            ctx.profile,
            &ctx.deps.settings,
            ctx.deps.llm.as_ref(),
            Some(ctx.usage),
            ctx.request.sub_agent_model.as_deref(),
        )
        .await
        .map_err(|err| {
            warn!(
                "Lane {} refinement round {round} failed: {err:#}",
                lane.name
            );
            StopReason::RefinementFailed
        })?;
        self.entities = refinement.entities;
        self.unresolved_claims = refinement.unresolved_claims;
        match refinement.status {
            RefinementStatus::AdequateSupport => Err(StopReason::AdequateSupport),
            RefinementStatus::NoNewLead => Err(StopReason::NoNewLead),
            RefinementStatus::Continue if refinement.queries.is_empty() => {
                Err(StopReason::NoNewQueries)
            }
            RefinementStatus::Continue => Ok(refinement.queries),
        }
    }

    /// The passages of each page that fit the lane's goal. When not all pages fit, the newest do.
    fn attributed_passages(&self, pages: &[UrlTask]) -> String {
        let ctx = self.ctx;
        let mut entries = Vec::new();
        let mut used = 0;
        for task in pages.iter().rev() {
            let Some(raw) = stored_text(task, &ctx.run_paths.markdown) else {
                continue;
            };
            let passages = distill_source_for_query(
                &raw,
                &ctx.request.prompt,
                &self.job.lane.goal,
                PASSAGE_CHARS_PER_PAGE,
            );
            if passages.trim().is_empty() {
                continue;
            }
            let entry = format!(
                "## {}\nURL: {}\nFound by: {}\n\n{passages}",
                task.title.as_deref().unwrap_or("(untitled)"),
                task.url,
                task.source_query
            );
            used += entry.chars().count();
            if used > PASSAGE_CHARS_TOTAL {
                break;
            }
            entries.push(entry);
        }
        entries.reverse();
        entries.join("\n\n")
    }

    /// Run one round of searches and claim the best `url_budget` results for this lane.
    async fn search(
        &mut self,
        queries: &[SearchQuery],
        url_budget: usize,
        round: usize,
    ) -> SearchRound {
        let started = Instant::now();
        let ctx = self.ctx;
        let settings = &ctx.deps.settings;
        let is_seed_round = round == SEED_ROUND;
        let shape_seeds = is_seed_round && settings.query_shaping_enabled;

        // Keep the first seed query as written for primary-source precision, and add the
        // profile suffix to the others for breadth. Refinement queries target one gap each.
        let web_queries: Vec<String> = queries
            .iter()
            .enumerate()
            .map(|(idx, q)| {
                if shape_seeds && idx > 0 {
                    let suffix = if ctx.profile.query_suffix.is_empty() {
                        settings.query_shaping_suffix.as_str()
                    } else {
                        ctx.profile.query_suffix
                    };
                    shape_query(&q.query, suffix, true).query
                } else {
                    q.query.trim().to_string()
                }
            })
            .collect();
        let distinct = match web_queries.split_first() {
            Some((first, rest)) if url_budget > 0 => expand_queries(first, rest, queries.len()),
            _ => Vec::new(),
        };
        if distinct.is_empty() {
            return SearchRound {
                selected: Vec::new(),
                requests_sent: 0,
            };
        }

        self.executed_queries
            .extend(queries.iter().map(|q| q.query.trim().to_string()));

        let limit = search_result_request_size(url_budget, settings);
        let use_categories = is_seed_round && ctx.deps.search_provider.supports_categories();
        let lane = &self.job.lane;
        let web = distinct.iter().enumerate().map(|(idx, query)| {
            let intent = web_queries
                .iter()
                .position(|q| q.trim() == query)
                .map_or("", |i| queries[i].rationale.as_str());
            web_search(
                ctx,
                WebSearch {
                    lane: &lane.name,
                    round,
                    query,
                    intent,
                    category: exa_category_for_query(ctx.profile, idx, use_categories),
                    limit,
                },
            )
        });

        // Exa does not index reddit.com, and Hacker News search is free.
        let reddit_queries = if reddit_search_available(settings) {
            native_queries(
                queries,
                lane_targets_reddit(lane, queries),
                self.job.reddit_fallback && is_seed_round,
                1,
            )
        } else {
            Vec::new()
        };
        let hn_queries = if settings.hn_search_enabled {
            native_queries(
                queries,
                lane_targets_hn(lane, queries),
                self.job.hn_fallback && is_seed_round,
                2,
            )
        } else {
            Vec::new()
        };
        let (web_results, reddit, hn) = tokio::join!(
            join_all(web),
            search_reddit_pages(
                &reddit_queries,
                settings.reddit_post_limit.clamp(5, 10),
                &ctx.deps.http_client,
                settings
            ),
            search_hn_pages(&hn_queries, 8, &ctx.deps.http_client, settings)
        );

        // Pages stay in planner order, because reconcile breaks ties by order.
        let requests_sent = web_results.iter().filter(|r| r.sent).count();
        let mut pages: Vec<SearchPage> = web_results.into_iter().filter_map(|r| r.page).collect();
        pages.extend(self.native_pages(reddit, SearchSource::Reddit, round));
        pages.extend(self.native_pages(hn, SearchSource::HackerNews, round));
        self.searches_left = self.searches_left.saturating_sub(requests_sent);

        let works = group_hits(&pages);
        ctx.searches.record_discoveries(&self.job.lane.name, &works);
        let ranked = rank_unclaimed(works, |keys| ctx.searches.is_claimed(keys), usize::MAX);
        let candidate_count = ranked.len();
        let sent: Vec<SentQuery> = web_queries
            .iter()
            .zip(queries)
            .map(|(sent, planned)| SentQuery {
                sent: sent.trim(),
                planned,
            })
            .collect();
        let ranked = rank_by_coverage(ranked, &sent, &self.purposes_met);
        let mut selected = Vec::new();
        let mut leftover = VecDeque::new();
        for hit in ranked {
            let candidate = self.candidate(hit, round, queries, &web_queries);
            if selected.len() == url_budget {
                leftover.push_back(candidate);
            } else if ctx.searches.claim(&candidate.keys) {
                selected.push(candidate);
            }
        }
        leftover.append(&mut self.reserve);
        self.reserve = leftover;
        self.admit(&selected);

        ctx.telemetry.record(&TelemetryEvent::LaneRound {
            lane: &self.job.lane.name,
            round,
            request_count: requests_sent,
            candidate_count,
            selected_count: selected.len(),
            latency_ms: started.elapsed().as_millis() as u64,
        });
        SearchRound {
            selected,
            requests_sent,
        }
    }

    /// Log native searches and keep the pages that have hits.
    fn native_pages(
        &self,
        attempts: Vec<SearchAttempt>,
        source_type: SearchSource,
        round: usize,
    ) -> Vec<SearchPage> {
        let ctx = self.ctx;
        let mut pages = Vec::new();
        for attempt in attempts {
            let (outcome, candidate_count, error) = match &attempt.result {
                Ok(page) if page.hits.is_empty() => (SearchOutcome::ZeroHits, 0, None),
                Ok(page) => (SearchOutcome::Hits, page.hits.len(), None),
                Err(err) => {
                    warn!("{} search failed: {err:#}", attempt.provider);
                    (SearchOutcome::Failed, 0, Some(format!("{err:#}")))
                }
            };
            ctx.telemetry.record(&TelemetryEvent::Search {
                lane: &self.job.lane.name,
                round,
                intent: &self.job.lane.goal,
                source_type,
                provider: attempt.provider,
                category: None,
                query: &attempt.query,
                outcome,
                candidate_count,
                request_count: 1,
                latency_ms: attempt.latency_ms,
                error,
            });
            if let Ok(page) = attempt.result {
                if !page.hits.is_empty() {
                    ctx.searches.record_success();
                    ctx.usage.add_search(&page);
                    pages.push(page);
                }
            }
        }
        pages
    }

    fn candidate(
        &self,
        CoveredHit {
            ranked,
            purpose_queries,
            ..
        }: CoveredHit,
        round: usize,
        queries: &[SearchQuery],
        web_queries: &[String],
    ) -> Candidate {
        let lane_name = &self.job.lane.name;
        let mut discoveries = ranked.discoveries;
        for found in &mut discoveries {
            found.lane = Some(lane_name.clone());
        }
        let first = discoveries.first();
        let source_query = first.map(|d| d.query.clone()).unwrap_or_default();
        let provider_name = first.map(|d| d.provider.clone());
        let intent = web_queries
            .iter()
            .position(|q| q.trim() == source_query)
            .map_or(&self.job.lane.goal, |i| &queries[i].rationale)
            .clone();
        Candidate {
            keys: ranked.keys,
            failed_urls: Vec::new(),
            alternates: ranked.alternates.into_iter().take(MAX_ALTERNATES).collect(),
            purpose_queries,
            round,
            intent,
            reason: SelectionReason::Ranked,
            task: UrlTask {
                url: ranked.hit.url,
                title: ranked.hit.title,
                source_query,
                lane_name: lane_name.clone(),
                provider_name,
                provider_markdown: ranked.hit.markdown,
                provider_html: ranked.hit.html,
                provider_snippet: ranked.hit.snippet,
                published_date: ranked.hit.published_date,
                work_id: ranked.work_id,
                fused_score: ranked.fusion_score,
                discoveries,
            },
        }
    }

    /// Read pages. One that fails is replaced by another URL of the same work, or else by the
    /// next best unused result.
    async fn read_pages(&mut self, mut batch: Vec<Candidate>) {
        while !batch.is_empty() {
            let usable = read_batch(self.ctx, &batch).await;
            let mut alternates = Vec::new();
            let mut lost = 0;
            for (mut candidate, ok) in batch.into_iter().zip(usable) {
                if ok {
                    let read_text = self.confirmed_page_text(&candidate.task);
                    for (purpose, query) in &candidate.purpose_queries {
                        if is_text_relevant(&read_text, query) {
                            self.purposes_met.insert(*purpose);
                        }
                    }
                    self.read.push(candidate.task);
                } else if candidate.advance_version() {
                    alternates.push(candidate);
                } else {
                    self.ctx
                        .searches
                        .release_failed_work(&candidate.keys, &candidate.failed_urls);
                    lost += 1;
                }
            }
            self.admit(&alternates);
            batch = alternates;
            batch.extend(self.take_backfill(lost));
        }
    }

    /// Combine the actually stored page text with its title and date for purpose confirmation.
    fn confirmed_page_text(&self, task: &UrlTask) -> String {
        const TEXT_CHARS: usize = 4000;
        let stored = stored_text(task, &self.ctx.run_paths.markdown);
        [&task.title, &task.published_date, &stored]
            .into_iter()
            .flatten()
            .flat_map(|part| part.chars().take(TEXT_CHARS).chain([' ']))
            .collect()
    }

    fn take_backfill(&mut self, wanted: usize) -> Vec<Candidate> {
        let wanted = wanted.min(self.backfills_left);
        let mut taken = Vec::new();
        while taken.len() < wanted {
            let Some(mut candidate) = self.reserve.pop_front() else {
                break;
            };
            if self.ctx.searches.claim(&candidate.keys) {
                candidate.reason = SelectionReason::Backfill;
                taken.push(candidate);
            }
        }
        self.backfills_left -= taken.len();
        self.admit(&taken);
        taken
    }

    /// Record claimed URLs before they are read, so `status` shows them.
    fn admit(&self, candidates: &[Candidate]) {
        if candidates.is_empty() {
            return;
        }
        let records: Vec<UrlRecord> = candidates
            .iter()
            .map(|Candidate { task, .. }| UrlRecord {
                run_id: self.ctx.run_id.to_string(),
                url: task.url.clone(),
                title: task.title.clone(),
                source_query: format!("{}: {}", task.lane_name, task.source_query),
                status: UrlStatus::Pending,
                html_path: None,
                markdown_path: None,
                error: None,
            })
            .collect();
        if let Err(err) = self.ctx.deps.storage.insert_urls(&records) {
            warn!("could not record {} urls: {err:#}", records.len());
        }
        self.ctx.deps.reporter.on_urls_discovered(records.len());
    }
}

/// Whether each page ended up with usable text, in batch order.
async fn read_batch(ctx: &RunCtx<'_>, batch: &[Candidate]) -> Vec<bool> {
    let permits = Arc::new(Semaphore::new(
        ctx.deps.settings.crawl_concurrency_per_lane.max(1),
    ));
    join_all(batch.iter().map(|candidate| {
        let permits = permits.clone();
        async move {
            let _permit = permits.acquire_owned().await.ok();
            let task = &candidate.task;
            let result = read_page(ctx, task).await;
            let page = result.page.as_ref();
            let purposes: Vec<QueryPurpose> = candidate
                .purpose_queries
                .iter()
                .map(|(purpose, _)| *purpose)
                .collect();
            ctx.telemetry.record(&TelemetryEvent::PageRead {
                lane: &task.lane_name,
                round: candidate.round,
                intent: &candidate.intent,
                source_type: SourceKind::infer(&task.url, task.title.as_deref()).as_str(),
                provider: task.provider_name.as_deref(),
                url: &task.url,
                candidate_ranks: task.discoveries.iter().map(|d| d.rank).collect(),
                selection_reason: candidate.reason,
                purposes: &purposes,
                reader: page.map(|p| p.reader),
                extraction: page.and_then(|p| p.extraction),
                usable_evidence: page.is_some(),
                evidence_chars: page.map_or(0, |p| p.chars),
                latency_ms: result.latency_ms,
                failed_readers: &result.failed_readers,
            });
            page.is_some()
        }
    }))
    .await
}

/// Queries for Reddit or Hacker News: up to 3 when the lane targets them, fewer as a fallback.
fn native_queries(
    queries: &[SearchQuery],
    lane_targets_source: bool,
    fallback: bool,
    fallback_count: usize,
) -> Vec<String> {
    let count = match (lane_targets_source, fallback) {
        (true, _) => 3,
        (false, true) => fallback_count,
        (false, false) => 0,
    };
    queries
        .iter()
        .take(count)
        .map(|q| q.query.trim().to_string())
        .filter(|q| !q.is_empty())
        .collect()
}

/// 2+1+1 queries and 40/30/30% of the pages, over fewer stages when a budget is smaller.
fn dependent_stages(url_budget: usize, searches: usize, refinement_rounds: usize) -> Vec<Stage> {
    let count = searches.min(refinement_rounds + 1).min(3);
    let seeds = (searches + 1).saturating_sub(count).min(2);
    (0..count)
        .map(|idx| Stage {
            queries: if idx == 0 { seeds } else { 1 },
            pages_by_end: match idx {
                _ if idx + 1 == count => url_budget,
                0 => (url_budget * 4).div_ceil(10),
                _ => (url_budget * 7).div_ceil(10),
            },
        })
        .collect()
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

pub(crate) fn lane_targets_reddit(lane: &LaneSpec, queries: &[SearchQuery]) -> bool {
    let mentions_reddit = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("reddit") || lower.contains("r/")
    };
    mentions_reddit(&lane.name)
        || mentions_reddit(&lane.goal)
        || queries.iter().any(|q| mentions_reddit(&q.query))
}

pub(crate) fn lane_targets_hn(lane: &LaneSpec, queries: &[SearchQuery]) -> bool {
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

fn stored_text(task: &UrlTask, markdown_dir: &Path) -> Option<String> {
    let path = find_url_artifact(markdown_dir, &task.url, ".md", task.title.as_deref())?;
    let raw = fs::read_to_string(path).ok()?;
    let text = raw.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn build_lane_markdown(lane: &LaneSpec, url_tasks: &[UrlTask], markdown_dir: &Path) -> String {
    let mut parts = vec![
        format!("# Lane: {}", lane.name),
        lane.goal.clone(),
        String::new(),
    ];
    for task in url_tasks {
        let Some(text) = stored_text(task, markdown_dir) else {
            continue;
        };
        let title = task.title.as_deref().unwrap_or("(untitled)");
        parts.push(format!("## {title}\nURL: {}\n\n{text}\n", task.url));
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependent_stages_fit_any_budget() {
        let stages = |urls, searches, rounds| -> Vec<(usize, usize)> {
            dependent_stages(urls, searches, rounds)
                .into_iter()
                .map(|s| (s.queries, s.pages_by_end))
                .collect()
        };
        assert_eq!(stages(10, 5, 3), [(2, 4), (1, 7), (1, 10)]);
        assert_eq!(stages(10, 3, 3), [(1, 4), (1, 7), (1, 10)]);
        assert_eq!(stages(10, 5, 1), [(2, 4), (1, 10)]);
        assert_eq!(stages(10, 1, 3), [(1, 10)]);
        assert_eq!(stages(10, 0, 3), []);
    }
}
