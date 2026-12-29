//! Evidence-driven follow-up query refinement for a research lane.

use anyhow::Result;

use crate::config::Settings;
use crate::domain::{LaneRefinement, SearchQuery, UsageTracker};
use crate::llm::{
    build_lane_refiner_prompt, lane_refinement_schema, run_structured, LlmRequest, LlmRunner,
    ModelTier, RefinementInput,
};
use crate::text::{cluster_texts_by_similarity, ResearchProfile};

/// Carried into the next prompt, so a model that ignores the schema cannot grow it.
const MAX_CARRIED_ITEMS: usize = 12;

pub async fn refine_lane_queries(
    input: &RefinementInput<'_>,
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
        build_lane_refiner_prompt(input, profile),
        Some(model.clone()),
        lane_refinement_schema(),
    )
    .with_tier(ModelTier::Fast);
    let (mut result, response): (LaneRefinement, _) =
        run_structured(llm, req, "LaneRefinement").await?;
    if let Some(tracker) = usage_tracker {
        tracker.add_llm(&response.usage, Some(&model));
    }

    result.queries = new_queries(result.queries, input.executed_queries, settings);
    result.queries.truncate(input.max_queries);
    result.entities.truncate(MAX_CARRIED_ITEMS);
    result.unresolved_claims.truncate(MAX_CARRIED_ITEMS);
    Ok(result)
}

/// Drop suggestions that say the same as an executed query or an earlier suggestion.
fn new_queries(
    suggested: Vec<SearchQuery>,
    executed: &[String],
    settings: &Settings,
) -> Vec<SearchQuery> {
    let texts: Vec<String> = executed
        .iter()
        .chain(suggested.iter().map(|q| &q.query))
        .cloned()
        .collect();
    let mut firsts: Vec<usize> = cluster_texts_by_similarity(
        &texts,
        settings.semantic_query_similarity_threshold,
        settings.semantic_dedupe_enabled,
    )
    .into_iter()
    .filter_map(|cluster| cluster.into_iter().min())
    .collect();
    firsts.sort_unstable();
    suggested
        .into_iter()
        .enumerate()
        .filter(|(idx, q)| {
            !q.query.trim().is_empty() && firsts.binary_search(&(executed.len() + idx)).is_ok()
        })
        .map(|(_, q)| q)
        .collect()
}
