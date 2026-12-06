//! Hierarchical lane synthesis, merge tree, MMR card packing, and final synthesis formatting.

use std::sync::Arc;

use anyhow::Result;
use futures_util::future::try_join_all;
use tokio::sync::Semaphore;
use tracing::info;

use crate::config::Settings;
use crate::domain::{LaneSynthesis, ReviewSynthesis, SourceCard, UsageTracker};
use crate::llm::{
    build_final_synthesis_prompt, build_lane_synthesis_prompt, build_merge_synthesis_prompt,
    lane_synthesis_schema, review_synthesis_schema, run_structured, LlmRequest, LlmRunner,
    ModelTier,
};
use crate::text::{estimate_tokens, format_source_cards, mmr_rank_texts, ResearchProfile};

const SYNTHESIS_CONCURRENCY: usize = 3;

#[derive(Debug, Clone)]
pub struct LaneContextPacket {
    pub lane_name: String,
    pub lane_goal: String,
    pub cards: Vec<SourceCard>,
}

#[derive(Debug, Clone)]
pub struct LaneSummaryPacket {
    pub lane_name: String,
    pub lane_goal: String,
    pub synthesis: LaneSynthesis,
    pub cards: Vec<SourceCard>,
}

pub fn ordered_source_cards(cards: &[SourceCard], settings: &Settings) -> Vec<SourceCard> {
    if cards.len() <= 2 {
        let mut sorted = cards.to_vec();
        sorted.sort_by(|a, b| {
            b.relevance_score
                .cmp(&a.relevance_score)
                .then_with(|| {
                    b.value_density()
                        .partial_cmp(&a.value_density())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.distilled_text.len().cmp(&a.distilled_text.len()))
        });
        return sorted;
    }

    let texts: Vec<String> = cards
        .iter()
        .map(|c| {
            let mut s = String::new();
            if let Some(ref t) = c.title {
                s.push_str(t);
                s.push('\n');
            }
            s.push_str(&c.distilled_text);
            s
        })
        .collect();
    let scores: Vec<f64> = cards
        .iter()
        .map(|c| c.relevance_score as f64 + (c.value_density() * 40.0).min(8.0))
        .collect();
    let order = mmr_rank_texts(
        &texts,
        &scores,
        settings.semantic_card_mmr_lambda,
        settings.semantic_dedupe_enabled,
    );
    order.into_iter().map(|idx| cards[idx].clone()).collect()
}

pub fn pack_source_cards<F>(
    cards: &[SourceCard],
    prompt_builder: F,
    max_target_tokens: usize,
    max_hard_tokens: usize,
    max_sources: usize,
    settings: &Settings,
) -> Vec<SourceCard>
where
    F: Fn(&str) -> String,
{
    if cards.is_empty() || max_target_tokens == 0 || max_hard_tokens == 0 || max_sources == 0 {
        return Vec::new();
    }
    let mut packed: Vec<SourceCard> = Vec::new();
    for card in ordered_source_cards(cards, settings) {
        if packed.len() >= max_sources {
            break;
        }
        let mut candidate = packed.clone();
        candidate.push(card);
        let candidate_prompt = prompt_builder(&format_source_cards(&candidate));
        let candidate_tokens = estimate_tokens(&candidate_prompt);
        if candidate_tokens > max_hard_tokens {
            continue;
        }
        if !packed.is_empty() && candidate_tokens > max_target_tokens {
            continue;
        }
        packed = candidate;
    }
    packed
}

pub fn format_summary_packet(packet: &LaneSummaryPacket) -> String {
    let mut parts = vec![
        format!("## {}", packet.lane_name),
        format!("Goal: {}", packet.lane_goal),
        String::new(),
        format!("Summary: {}", packet.synthesis.summary),
        String::new(),
        "Key Findings:".to_string(),
    ];
    for f in &packet.synthesis.key_findings {
        parts.push(format!("- {f}"));
    }
    parts.push(String::new());
    parts.push("Top Sources:".to_string());
    for s in &packet.synthesis.sources {
        let label = s.title.as_deref().unwrap_or(&s.url);
        parts.push(format!("- {label}: {} ({})", s.url, s.notes));
    }
    if !packet.synthesis.gaps.is_empty() {
        parts.push(String::new());
        parts.push("Gaps:".to_string());
        for g in &packet.synthesis.gaps {
            parts.push(format!("- {g}"));
        }
    }
    parts.join("\n").trim().to_string()
}

pub fn format_child_summaries(packets: &[LaneSummaryPacket]) -> String {
    packets
        .iter()
        .map(format_summary_packet)
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn format_evidence_appendix(cards: &[SourceCard]) -> String {
    if cards.is_empty() {
        return String::new();
    }
    format!("# Evidence Appendix\n\n{}", format_source_cards(cards))
}

pub async fn synthesize_lane(
    prompt: &str,
    packet: &LaneContextPacket,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: &dyn LlmRunner,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<LaneSynthesis> {
    let model = model_override
        .unwrap_or(&settings.synthesizer_model)
        .to_string();
    let timeout = settings.agent_timeout_seconds.max(240);
    let mut req = LlmRequest::structured(
        build_lane_synthesis_prompt(
            prompt,
            &packet.lane_name,
            &packet.lane_goal,
            &format_source_cards(&packet.cards),
            profile,
        ),
        Some(model.clone()),
        lane_synthesis_schema(),
    )
    .with_tier(ModelTier::Fast);
    req.timeout_seconds = Some(timeout);

    let (result, response): (LaneSynthesis, _) = run_structured(llm, req, "LaneSynthesis").await?;
    if let Some(tracker) = usage_tracker {
        tracker.add_llm(&response.usage, Some(&model));
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub async fn synthesize_merge_node(
    prompt: &str,
    node_name: &str,
    child_summaries_markdown: &str,
    supporting_evidence_markdown: &str,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: &dyn LlmRunner,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<LaneSynthesis> {
    let model = model_override
        .unwrap_or(&settings.synthesizer_model)
        .to_string();
    let timeout = settings.agent_timeout_seconds.max(240);
    let mut req = LlmRequest::structured(
        build_merge_synthesis_prompt(
            prompt,
            node_name,
            child_summaries_markdown,
            supporting_evidence_markdown,
            profile,
        ),
        Some(model.clone()),
        lane_synthesis_schema(),
    )
    .with_tier(ModelTier::Fast);
    req.timeout_seconds = Some(timeout);

    let (result, response): (LaneSynthesis, _) = run_structured(llm, req, "MergeSynthesis").await?;
    if let Some(tracker) = usage_tracker {
        tracker.add_llm(&response.usage, Some(&model));
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub async fn synthesize_review(
    prompt: &str,
    merged_summary_markdown: &str,
    evidence_appendix_markdown: &str,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: &dyn LlmRunner,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<ReviewSynthesis> {
    let model = model_override
        .unwrap_or(&settings.synthesizer_model)
        .to_string();
    let timeout = settings.agent_timeout_seconds.max(240);
    let mut req = LlmRequest::structured(
        build_final_synthesis_prompt(
            prompt,
            merged_summary_markdown,
            evidence_appendix_markdown,
            profile,
        ),
        Some(model.clone()),
        review_synthesis_schema(),
    );
    req.timeout_seconds = Some(timeout);

    let (result, response): (ReviewSynthesis, _) =
        run_structured(llm, req, "ReviewSynthesis").await?;
    if let Some(tracker) = usage_tracker {
        tracker.add_llm(&response.usage, Some(&model));
    }
    Ok(result)
}

pub fn render_review_synthesis_markdown(synthesis: &ReviewSynthesis) -> String {
    let mut lines = vec![
        "# Research Synthesis".to_string(),
        String::new(),
        synthesis.summary.clone(),
        String::new(),
        "## Key Findings".to_string(),
    ];
    for item in &synthesis.key_findings {
        lines.push(format!("- {item}"));
    }
    lines.push(String::new());
    lines.push("## Bottom Line".to_string());
    lines.push(synthesis.recommendation.clone());
    lines.push(String::new());
    lines.push("## Sources".to_string());
    for s in &synthesis.sources {
        let label = s.title.as_deref().unwrap_or(&s.url);
        lines.push(format!("- {label}: {}", s.url));
    }
    if !synthesis.gaps.is_empty() {
        lines.push(String::new());
        lines.push("## Gaps".to_string());
        for g in &synthesis.gaps {
            lines.push(format!("- {g}"));
        }
    }
    lines.join("\n")
}

pub fn build_final_synthesis_input(
    prompt: &str,
    summary_packets: &[LaneSummaryPacket],
    profile: &ResearchProfile,
    settings: &Settings,
) -> (String, String, usize) {
    let merged_summary_markdown = format_child_summaries(summary_packets);
    let all_cards: Vec<SourceCard> = summary_packets
        .iter()
        .flat_map(|p| p.cards.iter().cloned())
        .collect();
    let supporting_cards = pack_source_cards(
        &all_cards,
        |evidence| {
            build_final_synthesis_prompt(prompt, &merged_summary_markdown, evidence, profile)
        },
        settings.synthesis_final_target_tokens,
        settings.synthesis_final_hard_max_tokens,
        settings.synthesis_final_max_sources,
        settings,
    );
    let mut evidence_appendix = format_evidence_appendix(&supporting_cards);
    let mut estimated = estimate_tokens(&build_final_synthesis_prompt(
        prompt,
        &merged_summary_markdown,
        &evidence_appendix,
        profile,
    ));
    if estimated > settings.synthesis_final_hard_max_tokens {
        evidence_appendix.clear();
        estimated = estimate_tokens(&build_final_synthesis_prompt(
            prompt,
            &merged_summary_markdown,
            "",
            profile,
        ));
    }
    (merged_summary_markdown, evidence_appendix, estimated)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_hierarchical_synthesis(
    prompt: &str,
    lane_packets: &[LaneContextPacket],
    raw_fallback_context: &str,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: Arc<dyn LlmRunner>,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<String> {
    let (merged_summary_markdown, evidence_appendix_markdown) = if lane_packets.is_empty() {
        (raw_fallback_context.to_string(), String::new())
    } else {
        let sem = Arc::new(Semaphore::new(SYNTHESIS_CONCURRENCY));
        let leaf_futs = lane_packets.iter().map(|packet| {
            let sem = sem.clone();
            let llm = llm.clone();
            async move {
                let _permit = sem.acquire_owned().await?;
                let syn = synthesize_lane(
                    prompt,
                    packet,
                    profile,
                    settings,
                    llm.as_ref(),
                    usage_tracker,
                    model_override,
                )
                .await?;
                Ok::<LaneSummaryPacket, anyhow::Error>(LaneSummaryPacket {
                    lane_name: packet.lane_name.clone(),
                    lane_goal: packet.lane_goal.clone(),
                    synthesis: syn,
                    cards: packet.cards.clone(),
                })
            }
        });
        let leaf_packets = try_join_all(leaf_futs).await?;

        let (mut merged_md, mut appendix_md, mut est) =
            build_final_synthesis_input(prompt, &leaf_packets, profile, settings);
        if est > settings.synthesis_final_hard_max_tokens {
            let root = merge_summary_tree(
                prompt,
                leaf_packets,
                profile,
                settings,
                llm.clone(),
                usage_tracker,
                model_override,
            )
            .await?;
            let (m, a, e) = build_final_synthesis_input(prompt, &[root], profile, settings);
            merged_md = m;
            appendix_md = a;
            est = e;
        }
        info!("Final synthesis estimated input tokens={est}");
        (merged_md, appendix_md)
    };

    let review = synthesize_review(
        prompt,
        &merged_summary_markdown,
        &evidence_appendix_markdown,
        profile,
        settings,
        llm.as_ref(),
        usage_tracker,
        model_override,
    )
    .await?;
    Ok(render_review_synthesis_markdown(&review))
}

async fn merge_summary_tree(
    prompt: &str,
    mut current: Vec<LaneSummaryPacket>,
    profile: &ResearchProfile,
    settings: &Settings,
    llm: Arc<dyn LlmRunner>,
    usage_tracker: Option<&UsageTracker>,
    model_override: Option<&str>,
) -> Result<LaneSummaryPacket> {
    let mut level = 1usize;
    let sem = Arc::new(Semaphore::new(SYNTHESIS_CONCURRENCY));
    const MAX_MERGE_DEPTH: usize = 8;

    while current.len() > 1 && level <= MAX_MERGE_DEPTH {
        let mut prepared =
            group_and_prepare_merge_nodes(prompt, &current, level, profile, settings);
        // Guarantee strict reduction on every level so oversized packets can never loop forever.
        if prepared.len() >= current.len() {
            prepared = current
                .chunks(2)
                .enumerate()
                .map(|(i, chunk)| {
                    let node_name = format!("Merge L{level} G{}", i + 1);
                    let child_md = format_child_summaries(chunk);
                    let est = estimate_tokens(&build_merge_synthesis_prompt(
                        prompt, &node_name, &child_md, "", profile,
                    ));
                    (node_name, child_md, Vec::new(), String::new(), est)
                })
                .collect();
        }

        for (name, _, _, _, est) in &prepared {
            info!("Prepared merge node {name} with estimated input tokens={est}");
        }

        let merge_futs = prepared
            .into_iter()
            .map(|(node_name, child_md, cards, ev_md, _)| {
                let sem = sem.clone();
                let llm = llm.clone();
                async move {
                    let _permit = sem.acquire_owned().await?;
                    let syn = synthesize_merge_node(
                        prompt,
                        &node_name,
                        &child_md,
                        &ev_md,
                        profile,
                        settings,
                        llm.as_ref(),
                        usage_tracker,
                        model_override,
                    )
                    .await?;
                    Ok::<LaneSummaryPacket, anyhow::Error>(LaneSummaryPacket {
                        lane_name: node_name,
                        lane_goal: format!("Merged summaries at level {level}"),
                        synthesis: syn,
                        cards,
                    })
                }
            });
        current = try_join_all(merge_futs).await?;
        level += 1;
    }

    Ok(current.remove(0))
}

type PreparedMergeNode = (String, String, Vec<SourceCard>, String, usize);

fn prepare_merge_group(
    prompt: &str,
    packets: &[LaneSummaryPacket],
    level: usize,
    group_index: usize,
    profile: &ResearchProfile,
    settings: &Settings,
) -> PreparedMergeNode {
    let node_name = format!("Merge L{level} G{group_index}");
    let child_md = format_child_summaries(packets);
    let combined_cards: Vec<SourceCard> = packets
        .iter()
        .flat_map(|p| p.cards.iter().cloned())
        .collect();
    let supporting = pack_source_cards(
        &combined_cards,
        |ev| build_merge_synthesis_prompt(prompt, &node_name, &child_md, ev, profile),
        settings.synthesis_merge_target_tokens,
        settings.synthesis_merge_hard_max_tokens,
        settings.synthesis_merge_max_sources,
        settings,
    );
    let ev_md = format_source_cards(&supporting);
    let est = estimate_tokens(&build_merge_synthesis_prompt(
        prompt, &node_name, &child_md, &ev_md, profile,
    ));
    (node_name, child_md, supporting, ev_md, est)
}

fn group_and_prepare_merge_nodes(
    prompt: &str,
    packets: &[LaneSummaryPacket],
    level: usize,
    profile: &ResearchProfile,
    settings: &Settings,
) -> Vec<PreparedMergeNode> {
    let mut prepared_groups: Vec<PreparedMergeNode> = Vec::new();
    let mut current: Vec<LaneSummaryPacket> = Vec::new();
    let mut current_prepared: Option<PreparedMergeNode> = None;

    for packet in packets {
        let mut candidate = current.clone();
        candidate.push(packet.clone());
        let candidate_prepared = prepare_merge_group(
            prompt,
            &candidate,
            level,
            prepared_groups.len() + 1,
            profile,
            settings,
        );
        if !current.is_empty()
            && (candidate.len() > settings.synthesis_merge_max_children
                || candidate_prepared.4 > settings.synthesis_merge_target_tokens)
        {
            if let Some(prev) = current_prepared.take() {
                prepared_groups.push(prev);
            }
            let single = vec![packet.clone()];
            current_prepared = Some(prepare_merge_group(
                prompt,
                &single,
                level,
                prepared_groups.len() + 1,
                profile,
                settings,
            ));
            current = single;
        } else {
            current = candidate;
            current_prepared = Some(candidate_prepared);
        }
    }
    if let Some(last) = current_prepared {
        prepared_groups.push(last);
    }
    prepared_groups
}
