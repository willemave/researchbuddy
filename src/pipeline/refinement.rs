//! Evidence-driven follow-up query refinement for a research lane.

use anyhow::Result;

use crate::config::Settings;
use crate::domain::{LaneRefinement, UsageTracker};
use crate::llm::{
    build_lane_refiner_prompt, lane_refinement_schema, run_structured, LlmRequest, LlmRunner,
    ModelTier,
};
use crate::pipeline::planning::query_utility_score;
use crate::text::{dedupe_items_by_text, ResearchProfile};

#[allow(clippy::too_many_arguments)]
pub async fn refine_lane_queries(
    prompt: &str,
    lane_name: &str,
    lane_goal: &str,
    evidence_snippets: &str,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: &dyn LlmRunner,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<LaneRefinement> {
    let model = model_override
        .unwrap_or(&settings.refiner_model)
        .to_string();
    let req = LlmRequest::structured(
        build_lane_refiner_prompt(prompt, lane_name, lane_goal, evidence_snippets, profile),
        Some(model.clone()),
        lane_refinement_schema(),
    )
    .with_tier(ModelTier::Fast);
    let (result, response): (LaneRefinement, _) =
        run_structured(llm, req, "LaneRefinement").await?;
    if let Some(tracker) = usage_tracker {
        tracker.add_llm(&response.usage, Some(&model));
    }

    let max_items = settings
        .search_query_budget_per_lane
        .saturating_sub(settings.initial_search_queries_per_lane)
        .max(1);
    let deduped = dedupe_items_by_text(
        result.queries,
        |q| q.query.clone(),
        settings.semantic_query_similarity_threshold,
        settings.semantic_dedupe_enabled,
        Some(query_utility_score),
        Some(max_items),
    );
    Ok(LaneRefinement { queries: deduped })
}
