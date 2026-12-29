//! Optional last search pass (`SYNTHESIS_GAP_CLOSURE_ENABLED`) for gaps the lanes report.

use tracing::{info, warn};

use crate::domain::{LaneRefinement, LaneResult, LaneSpec};
use crate::llm::{build_gap_closure_prompt, lane_refinement_schema, ModelTier};
use crate::pipeline::lane::{run_lane, LaneJob};
use crate::pipeline::review::RunCtx;
use crate::pipeline::synthesis::{format_child_summaries, LaneSummaryPacket, SynthesisCtx};

// One small batch on top of the run's own search and URL budgets.
const MAX_QUERIES: usize = 4;
const MAX_URLS: usize = 8;

/// Search for the most important open gaps across lanes. `None` when nothing was found.
pub(crate) async fn close_gaps(
    ctx: &RunCtx<'_>,
    synthesis: SynthesisCtx<'_>,
    summaries: &[LaneSummaryPacket],
) -> Option<LaneResult> {
    if summaries.iter().all(|s| s.synthesis.gaps.is_empty()) {
        return None;
    }
    let prompt = build_gap_closure_prompt(
        &ctx.request.prompt,
        &format_child_summaries(summaries),
        MAX_QUERIES,
    );
    let plan: LaneRefinement = match synthesis
        .structured(
            "GapClosure",
            prompt,
            lane_refinement_schema(),
            ModelTier::Fast,
        )
        .await
    {
        Ok(plan) => plan,
        Err(err) => {
            warn!("Gap search skipped, planning failed: {err:#}");
            return None;
        }
    };
    let mut seed_queries = plan.queries;
    seed_queries.truncate(MAX_QUERIES);
    info!("Gap search: {} queries", seed_queries.len());
    let job = LaneJob {
        search_budget: seed_queries.len(),
        lane: LaneSpec {
            name: "Gap Closure".to_string(),
            goal: "Answer questions the other lanes left open".to_string(),
            seed_queries,
            url_budget: Some(MAX_URLS),
        },
        reddit_fallback: false,
        hn_fallback: false,
        refinement_rounds: 0,
    };
    let result = run_lane(ctx, job).await;
    (!result.url_tasks.is_empty()).then_some(result)
}
