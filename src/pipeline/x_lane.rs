//! The X lane: a small, separately capped search for posts, next to the web lanes.

use std::fs;

use anyhow::Result;
use tracing::{info, warn};

use crate::domain::{LaneResult, UrlRecord, UrlStatus, UrlTask, XQuery};
use crate::pipeline::review::RunCtx;
use crate::pipeline::telemetry::{SearchOutcome, SearchSource, TelemetryEvent};
use crate::providers::media::x::{XClient, XPlan, XSource};
use crate::retrieval::canonical_url;
use crate::storage::url_to_filename;

const LANE_NAME: &str = "X Posts";
const LANE_GOAL: &str = "Find opinions and firsthand reports posted on X";

pub(crate) struct XLane<'a> {
    client: &'a XClient,
    plan: XPlan,
}

impl<'a> XLane<'a> {
    /// `None` when the lane is off or has no token.
    pub(crate) fn resolve(ctx: &RunCtx<'a>) -> Result<Option<Self>> {
        let deps = ctx.deps;
        let size = deps
            .settings
            .effective_x_lane(ctx.request.x_lane, ctx.profile.x_lane)?;
        let Some(plan) = XPlan::for_size(size) else {
            return Ok(None);
        };
        let Some(client) = &deps.x_client else {
            info!(
                "X lane ({}) skipped: no X_BEARER_TOKEN is set. Add one with `researchbuddy setup`, or pass --x off.",
                size.as_str()
            );
            return Ok(None);
        };
        info!("X lane: {}, at most ${:.2}", size.as_str(), plan.max_usd());
        Ok(Some(Self { client, plan }))
    }

    pub(crate) fn query_count(&self) -> usize {
        self.plan.queries
    }

    /// The best posts as pages of their own lane. `None` when nothing was kept.
    pub(crate) async fn run(&self, ctx: &RunCtx<'_>, queries: &[XQuery]) -> Option<LaneResult> {
        if queries.is_empty() {
            info!("X lane skipped: the planner suggested no X queries");
            return None;
        }
        let results = self.client.collect(self.plan, queries).await;
        let mut failed_usages = results.failed_search_usages.iter();
        for attempt in &results.attempts {
            let (outcome, found, error) = match &attempt.result {
                Ok(page) => {
                    ctx.usage.add_search(page);
                    match page.usage.returned_results {
                        0 => (SearchOutcome::ZeroHits, 0, None),
                        found => (SearchOutcome::Hits, found, None),
                    }
                }
                Err(err) => {
                    if let Some(usage) = failed_usages.next() {
                        ctx.usage.add_search_usage(attempt.provider, usage);
                    }
                    warn!("X search failed: {err:#}");
                    (SearchOutcome::Failed, 0, Some(format!("{err:#}")))
                }
            };
            ctx.telemetry.record(&TelemetryEvent::Search {
                lane: LANE_NAME,
                round: 0,
                intent: LANE_GOAL,
                source_type: SearchSource::X,
                provider: attempt.provider,
                category: None,
                query: &attempt.query,
                outcome,
                candidate_count: found,
                request_count: 1,
                latency_ms: attempt.latency_ms,
                error,
            });
        }
        if let Some(usage) = &results.author_lookup {
            ctx.usage.add_content_fetch("x", usage);
        }
        let url_tasks: Vec<UrlTask> = results
            .sources
            .iter()
            .filter(|source| {
                canonical_url(&source.url).is_some_and(|key| ctx.searches.claim(&[key]))
            })
            .filter_map(|source| store_post(ctx, source))
            .collect();
        info!("X lane kept {} posts", url_tasks.len());
        (!url_tasks.is_empty()).then(|| LaneResult {
            lane_name: LANE_NAME.to_string(),
            goal: LANE_GOAL.to_string(),
            url_tasks,
        })
    }
}

/// Save the post like any page that was read, so `followup` can use it.
fn store_post(ctx: &RunCtx<'_>, source: &XSource) -> Option<UrlTask> {
    let path =
        ctx.run_paths
            .markdown
            .join(url_to_filename(&source.url, ".md", Some(&source.title)));
    if let Err(err) = fs::write(&path, &source.markdown) {
        warn!("could not write {}: {err}", path.display());
        return None;
    }
    let record = UrlRecord {
        run_id: ctx.run_id.to_string(),
        url: source.url.clone(),
        title: Some(source.title.clone()),
        source_query: format!("{LANE_NAME}: {}", source.query),
        status: UrlStatus::Fetched,
        html_path: None,
        markdown_path: Some(path),
        error: None,
    };
    if let Err(err) = ctx.deps.storage.insert_urls(&[record]) {
        warn!("could not record {}: {err:#}", source.url);
    }
    Some(UrlTask {
        url: source.url.clone(),
        title: Some(source.title.clone()),
        source_query: source.query.clone(),
        lane_name: LANE_NAME.to_string(),
        provider_name: Some("x".to_string()),
        provider_markdown: None,
        provider_html: None,
        provider_snippet: None,
        published_date: source.published_date.clone(),
        work_id: None,
        fused_score: 0.0,
        discoveries: Vec::new(),
    })
}
