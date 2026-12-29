//! Research lane planning and semantic/lexical lane + query deduplication.

use std::collections::HashSet;

use anyhow::Result;

use crate::config::Settings;
use crate::domain::{ExecutionMode, LanePlan, LaneSpec, SearchQuery, UsageTracker};
use crate::llm::{
    build_lane_planner_prompt, lane_plan_schema, run_structured, LlmRequest, LlmRunner,
};
use crate::text::{cluster_texts_by_similarity, dedupe_items_by_text, ResearchProfile};

pub async fn plan_lanes(
    prompt: &str,
    profile: &ResearchProfile,
    settings: &Settings,
    x_queries: usize,
    llm: &dyn LlmRunner,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<LanePlan> {
    let model = model_override
        .unwrap_or(&settings.planner_model)
        .to_string();
    let req = LlmRequest::structured(
        build_lane_planner_prompt(prompt, profile, x_queries),
        Some(model.clone()),
        lane_plan_schema(x_queries),
    );
    let (plan, response): (LanePlan, _) = run_structured(llm, req, "LanePlan").await?;
    if let Some(tracker) = usage_tracker {
        tracker.add_llm(&response.usage, Some(&model));
    }
    Ok(postprocess_lane_plan(plan, settings))
}

pub fn postprocess_lane_plan(plan: LanePlan, settings: &Settings) -> LanePlan {
    let lanes: Vec<LaneSpec> = plan
        .lanes
        .into_iter()
        .map(|lane| normalize_lane_queries(lane, settings))
        .collect();

    let lane_texts: Vec<String> = lanes
        .iter()
        .map(|l| format!("{}\n{}", l.name, l.goal))
        .collect();
    let clusters = cluster_texts_by_similarity(
        &lane_texts,
        settings.semantic_lane_similarity_threshold,
        settings.semantic_dedupe_enabled,
    );

    let mut merged: Vec<LaneSpec> = clusters
        .into_iter()
        .map(|cluster| {
            let group: Vec<LaneSpec> = cluster.into_iter().map(|idx| lanes[idx].clone()).collect();
            merge_lane_cluster(group, settings)
        })
        .collect();

    if merged.len() < 3 {
        for lane in &lanes {
            if merged
                .iter()
                .any(|existing| existing.name == lane.name && existing.goal == lane.goal)
            {
                continue;
            }
            merged.push(lane.clone());
            if merged.len() >= 3 {
                break;
            }
        }
    }

    merged.truncate(12);
    LanePlan {
        lanes: merged,
        x_queries: plan.x_queries,
    }
}

fn merge_lane_cluster(cluster: Vec<LaneSpec>, settings: &Settings) -> LaneSpec {
    let primary = cluster
        .iter()
        .max_by(|a, b| {
            lane_score(a)
                .partial_cmp(&lane_score(b))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.goal.len().cmp(&a.goal.len()))
        })
        .cloned()
        .expect("non-empty lane cluster");

    // Reading in stages also works for a lane that does not need it, but not the other way round.
    let is_dependent = |lane: &LaneSpec| lane.execution_mode == ExecutionMode::Dependent;
    let execution_mode = if cluster.iter().any(is_dependent) {
        ExecutionMode::Dependent
    } else {
        ExecutionMode::Parallel
    };
    let max_budget = cluster.iter().filter_map(|l| l.url_budget).max();

    let combined_queries: Vec<SearchQuery> =
        cluster.into_iter().flat_map(|l| l.seed_queries).collect();

    LaneSpec {
        name: primary.name,
        goal: primary.goal,
        seed_queries: dedupe_queries(
            combined_queries,
            settings.search_query_budget_per_lane,
            settings,
        ),
        url_budget: max_budget,
        execution_mode,
    }
}

fn normalize_lane_queries(mut lane: LaneSpec, settings: &Settings) -> LaneSpec {
    lane.seed_queries = dedupe_queries(
        lane.seed_queries,
        settings.search_query_budget_per_lane,
        settings,
    );
    lane
}

pub fn dedupe_queries(
    queries: Vec<SearchQuery>,
    max_queries: usize,
    settings: &Settings,
) -> Vec<SearchQuery> {
    let original = queries.clone();
    let mut deduped = dedupe_items_by_text(
        queries,
        |q| q.query.clone(),
        settings.semantic_query_similarity_threshold,
        settings.semantic_dedupe_enabled,
        Some(query_utility_score),
        Some(max_queries),
    );
    if deduped.len() >= 2 {
        return deduped;
    }
    for q in original {
        if deduped.iter().any(|existing| existing.query == q.query) {
            continue;
        }
        deduped.push(q);
        if deduped.len() >= 2 || deduped.len() >= max_queries {
            break;
        }
    }
    deduped.truncate(max_queries);
    deduped
}

fn lane_score(lane: &LaneSpec) -> f64 {
    (lane.url_budget.unwrap_or(0) * 10 + lane.seed_queries.len()) as f64
}

pub fn query_utility_score(query: &SearchQuery) -> f64 {
    let unique_tokens: HashSet<String> = query
        .query
        .to_ascii_lowercase()
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect();
    let rationale_bonus = query.rationale.split_whitespace().count().min(12);
    (unique_tokens.len() + rationale_bonus) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_keeps_a_lane_that_must_read_in_stages() {
        let lane = |queries: &[&str], execution_mode| LaneSpec {
            name: "Noise".into(),
            goal: "Measured noise".into(),
            seed_queries: queries
                .iter()
                .map(|query| SearchQuery {
                    query: (*query).into(),
                    rationale: String::new(),
                    purpose: Default::default(),
                })
                .collect(),
            url_budget: Some(4),
            execution_mode,
        };
        let settings = Settings::from_env_map(&Default::default());
        let merged = merge_lane_cluster(
            vec![
                lane(
                    &["dishwasher noise dB test", "quiet dishwasher review"],
                    ExecutionMode::Parallel,
                ),
                lane(&["noise"], ExecutionMode::Dependent),
            ],
            &settings,
        );
        assert_eq!(merged.execution_mode, ExecutionMode::Dependent);
    }
}
