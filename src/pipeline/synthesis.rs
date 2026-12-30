//! Lane claims, merge tree, evidence packing and the final cited report.

use std::collections::HashSet;

use anyhow::{ensure, Result};
use futures_util::stream::{self, StreamExt, TryStreamExt};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::{info, warn};

use crate::config::Settings;
use crate::domain::{LaneSynthesis, ReviewSynthesis, SourceCard, UsageTracker};
use crate::llm::{
    build_final_synthesis_prompt, build_lane_synthesis_prompt, build_merge_synthesis_prompt,
    lane_synthesis_schema, review_synthesis_schema, run_structured, LlmRequest, LlmRunner,
    ModelTier,
};
use crate::pipeline::citation_check::flag_unsupported_citations;
use crate::pipeline::citations::{
    bind_and_verify_citations, normalize_urls_to_markers, SourceCatalog,
};
use crate::text::{estimate_tokens, format_source_cards, mmr_rank_texts, ResearchProfile};

const SYNTHESIS_CONCURRENCY: usize = 3;
const MIN_SYNTHESIS_TIMEOUT_SECONDS: u64 = 240;
const MAX_MERGE_DEPTH: usize = 8;

/// What every synthesis call of a run needs.
#[derive(Clone, Copy)]
pub struct SynthesisCtx<'a> {
    pub prompt: &'a str,
    pub profile: &'a ResearchProfile,
    pub settings: &'a Settings,
    pub llm: &'a dyn LlmRunner,
    pub usage: Option<&'a UsageTracker>,
    pub model_override: Option<&'a str>,
}

impl SynthesisCtx<'_> {
    pub(crate) async fn structured<T: DeserializeOwned>(
        &self,
        name: &str,
        prompt: String,
        schema: Value,
        tier: ModelTier,
    ) -> Result<T> {
        let model = self
            .model_override
            .unwrap_or(&self.settings.synthesizer_model)
            .to_string();
        let mut req = LlmRequest::structured(prompt, Some(model.clone()), schema).with_tier(tier);
        req.timeout_seconds = Some(
            self.settings
                .agent_timeout_seconds
                .max(MIN_SYNTHESIS_TIMEOUT_SECONDS),
        );
        let (result, response) = run_structured(self.llm, req, name).await?;
        if let Some(usage) = self.usage {
            usage.add_llm(&response.usage, Some(&model));
        }
        Ok(result)
    }
}

/// One lane's sources, ready to synthesize.
#[derive(Debug, Clone)]
pub struct LaneContextPacket {
    pub lane_name: String,
    pub lane_goal: String,
    pub cards: Vec<SourceCard>,
}

/// One lane's synthesis (or several merged), with every card its claims may cite.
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
                .then_with(|| b.value_density().total_cmp(&a.value_density()))
                .then_with(|| b.distilled_text.len().cmp(&a.distilled_text.len()))
        });
        return sorted;
    }

    let texts: Vec<String> = cards
        .iter()
        .map(|c| match &c.title {
            Some(title) => format!("{title}\n{}", c.distilled_text),
            None => c.distilled_text.clone(),
        })
        .collect();
    let scores: Vec<f64> = cards
        .iter()
        .map(|c| c.relevance_score as f64 + (c.value_density() * 40.0).min(8.0))
        .collect();
    mmr_rank_texts(
        &texts,
        &scores,
        settings.semantic_card_mmr_lambda,
        settings.semantic_dedupe_enabled,
    )
    .into_iter()
    .map(|idx| cards[idx].clone())
    .collect()
}

#[derive(Debug, Clone, Copy)]
pub struct PackLimits {
    /// Stop adding optional cards here.
    pub target_tokens: usize,
    /// Never go above this.
    pub hard_max_tokens: usize,
    pub max_sources: usize,
}

struct Packer {
    used_tokens: usize,
    max_sources: usize,
    works: HashSet<String>,
    cards: Vec<SourceCard>,
}

impl Packer {
    fn new(prompt_tokens: usize, max_sources: usize) -> Self {
        Self {
            used_tokens: prompt_tokens,
            max_sources,
            works: HashSet::new(),
            cards: Vec::new(),
        }
    }

    fn try_add(&mut self, card: SourceCard, max_tokens: usize) -> bool {
        if self.cards.len() >= self.max_sources {
            return false;
        }
        if card
            .work_id
            .as_ref()
            .is_some_and(|work| self.works.contains(work))
        {
            return false;
        }
        // Two tokens cover the blank line between cards.
        let cost = estimate_tokens(&format_source_cards(std::slice::from_ref(&card))) + 2;
        if self.used_tokens + cost > max_tokens {
            return false;
        }
        self.used_tokens += cost;
        self.works.extend(card.work_id.clone());
        self.cards.push(card);
        true
    }

    /// Add varied cards, one per work, until the target is full.
    fn fill(&mut self, cards: &[SourceCard], limits: PackLimits, settings: &Settings) {
        // Cited sources can fill the pack already. Ordering the rest is the expensive part.
        if self.cards.len() >= self.max_sources {
            return;
        }
        for card in ordered_source_cards(cards, settings) {
            if self.cards.len() >= self.max_sources {
                break;
            }
            // One card may pass the target, so that a small budget still gets some evidence.
            let max_tokens = if self.cards.is_empty() {
                limits.hard_max_tokens
            } else {
                limits.target_tokens.min(limits.hard_max_tokens)
            };
            self.try_add(card, max_tokens);
        }
    }
}

/// Choose the cards that fit next to a prompt of `prompt_tokens`.
pub fn pack_source_cards(
    cards: &[SourceCard],
    prompt_tokens: usize,
    limits: PackLimits,
    settings: &Settings,
) -> Vec<SourceCard> {
    let mut packer = Packer::new(prompt_tokens, limits.max_sources);
    packer.fill(cards, limits, settings);
    packer.cards
}

pub(crate) fn merge_limits(settings: &Settings) -> PackLimits {
    PackLimits {
        target_tokens: settings.synthesis_merge_target_tokens,
        hard_max_tokens: settings.synthesis_merge_hard_max_tokens,
        max_sources: settings.synthesis_merge_max_sources,
    }
}

pub(crate) fn final_limits(settings: &Settings) -> PackLimits {
    PackLimits {
        target_tokens: settings.synthesis_final_target_tokens,
        hard_max_tokens: settings.synthesis_final_hard_max_tokens,
        max_sources: settings.synthesis_final_max_sources,
    }
}

/// Every id a claim or conflict cites.
fn referenced_ids(packets: &[LaneSummaryPacket]) -> HashSet<&str> {
    packets
        .iter()
        .flat_map(|packet| {
            let claims = packet.synthesis.claims.iter().map(|c| &c.source_ids);
            let conflicts = packet.synthesis.conflicts.iter().map(|c| &c.source_ids);
            claims.chain(conflicts).flatten()
        })
        .map(String::as_str)
        .collect()
}

fn unique_cards(packets: &[LaneSummaryPacket]) -> Vec<SourceCard> {
    let mut seen = HashSet::new();
    packets
        .iter()
        .flat_map(|p| &p.cards)
        .filter(|card| seen.insert(card.source_id.as_deref().unwrap_or(&card.url)))
        .cloned()
        .collect()
}

/// Cards for the sources the packets cite, then the best others that fit.
fn hydrate_evidence(
    packets: &[LaneSummaryPacket],
    prompt_tokens: usize,
    limits: PackLimits,
    settings: &Settings,
) -> Vec<SourceCard> {
    let referenced = referenced_ids(packets);
    let is_referenced =
        |card: &SourceCard| matches!(&card.source_id, Some(id) if referenced.contains(id.as_str()));
    let (cited, others): (Vec<_>, Vec<_>) =
        unique_cards(packets).into_iter().partition(is_referenced);

    let mut packer = Packer::new(prompt_tokens, limits.max_sources);
    let mut left_out = 0;
    for card in ordered_source_cards(&cited, settings) {
        if !packer.try_add(card, limits.hard_max_tokens) {
            left_out += 1;
        }
    }
    if left_out > 0 {
        warn!("{left_out} cited sources did not fit the synthesis prompt");
    }
    packer.fill(&others, limits, settings);
    packer.cards
}

pub fn format_summary_packet(packet: &LaneSummaryPacket) -> String {
    let synthesis = &packet.synthesis;
    let mut parts = vec![
        format!("## {}", packet.lane_name),
        format!("Goal: {}", packet.lane_goal),
        String::new(),
        format!("Summary: {}", synthesis.summary),
    ];
    let mut section = |heading: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            parts.push(format!("\n{heading}:"));
            parts.extend(lines);
        }
    };
    section(
        "Claims",
        synthesis
            .claims
            .iter()
            .map(|c| {
                let caveat = c
                    .caveat
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| format!(" Caveat: {text}"))
                    .unwrap_or_default();
                let kind = c.evidence_type.as_str();
                format!("- {} {} ({kind}){caveat}", c.claim, markers(&c.source_ids))
            })
            .collect(),
    );
    section(
        "Conflicts",
        synthesis
            .conflicts
            .iter()
            .map(|c| {
                let positions = c.positions.join(" | ");
                format!("- {}: {positions} {}", c.topic, markers(&c.source_ids))
            })
            .collect(),
    );
    section(
        "Top Sources",
        synthesis
            .sources
            .iter()
            .map(|s| format!("- [{}] {}", s.source_id, s.notes))
            .collect(),
    );
    section(
        "Gaps",
        synthesis
            .gaps
            .iter()
            .map(|gap| format!("- {gap}"))
            .collect(),
    );
    parts.join("\n").trim().to_string()
}

fn markers(ids: &[String]) -> String {
    ids.iter().map(|id| format!("[{id}]")).collect()
}

pub fn format_child_summaries(packets: &[LaneSummaryPacket]) -> String {
    packets
        .iter()
        .map(format_summary_packet)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Drop ids the model made up, and claims left with no source.
fn keep_known_sources(synthesis: &mut LaneSynthesis, cards: &[SourceCard]) {
    let catalog = SourceCatalog::new(cards);
    let before = synthesis.claims.len();
    for claim in &mut synthesis.claims {
        claim.source_ids = catalog.known_ids(&claim.source_ids);
    }
    synthesis
        .claims
        .retain(|claim| !claim.source_ids.is_empty());
    for conflict in &mut synthesis.conflicts {
        conflict.source_ids = catalog.known_ids(&conflict.source_ids);
    }
    synthesis.conflicts.retain(|c| !c.source_ids.is_empty());
    synthesis.sources.retain_mut(|note| {
        let known = catalog.known_ids(std::slice::from_ref(&note.source_id));
        match known.into_iter().next() {
            Some(id) => {
                note.source_id = id;
                true
            }
            None => false,
        }
    });
    let dropped = before - synthesis.claims.len();
    if dropped > 0 {
        warn!("dropped {dropped} claims that cite no known source");
    }
}

/// Run every lane's synthesis, a few at a time. Results keep lane order.
pub async fn synthesize_lanes(
    ctx: SynthesisCtx<'_>,
    packets: Vec<LaneContextPacket>,
) -> Result<Vec<LaneSummaryPacket>> {
    let calls: Vec<_> = packets
        .into_iter()
        .map(|packet| synthesize_lane(ctx, packet))
        .collect();
    stream::iter(calls)
        .buffered(SYNTHESIS_CONCURRENCY)
        .try_collect()
        .await
}

async fn synthesize_lane(
    ctx: SynthesisCtx<'_>,
    packet: LaneContextPacket,
) -> Result<LaneSummaryPacket> {
    let prompt = build_lane_synthesis_prompt(
        ctx.prompt,
        &packet.lane_name,
        &packet.lane_goal,
        &format_source_cards(&packet.cards),
        ctx.profile,
    );
    let schema = lane_synthesis_schema();
    let mut synthesis: LaneSynthesis = ctx
        .structured("LaneSynthesis", prompt, schema, ModelTier::Fast)
        .await?;
    keep_known_sources(&mut synthesis, &packet.cards);
    Ok(LaneSummaryPacket {
        lane_name: packet.lane_name,
        lane_goal: packet.lane_goal,
        synthesis,
        cards: packet.cards,
    })
}

pub struct FinalSynthesisInput {
    pub summaries_markdown: String,
    pub evidence: Vec<SourceCard>,
    pub estimated_tokens: usize,
}

pub fn build_final_synthesis_input(
    prompt: &str,
    packets: &[LaneSummaryPacket],
    profile: &ResearchProfile,
    settings: &Settings,
) -> FinalSynthesisInput {
    let summaries_markdown = format_child_summaries(packets);
    let tokens = |evidence: &str| {
        let text = build_final_synthesis_prompt(prompt, &summaries_markdown, evidence, profile);
        estimate_tokens(&text)
    };
    let evidence = hydrate_evidence(packets, tokens(""), final_limits(settings), settings);
    let estimated_tokens = tokens(&format_source_cards(&evidence));
    FinalSynthesisInput {
        summaries_markdown,
        evidence,
        estimated_tokens,
    }
}

/// Write the final report from the lane summaries, with linked citations and a source list.
pub async fn synthesize_report(
    ctx: SynthesisCtx<'_>,
    packets: Vec<LaneSummaryPacket>,
) -> Result<String> {
    let all_cards = unique_cards(&packets);
    let hard_max = ctx.settings.synthesis_final_hard_max_tokens;
    let mut input = build_final_synthesis_input(ctx.prompt, &packets, ctx.profile, ctx.settings);
    if input.estimated_tokens > hard_max && packets.len() > 1 {
        let root = merge_summary_tree(ctx, packets).await?;
        input = build_final_synthesis_input(ctx.prompt, &[root], ctx.profile, ctx.settings);
    }
    info!(
        "Final synthesis: {} evidence cards, about {} input tokens",
        input.evidence.len(),
        input.estimated_tokens
    );

    let prompt = build_final_synthesis_prompt(
        ctx.prompt,
        &input.summaries_markdown,
        &format_source_cards(&input.evidence),
        ctx.profile,
    );
    let final_tokens = estimate_tokens(&prompt);
    ensure!(
        final_tokens <= hard_max,
        "final synthesis prompt ({final_tokens} tokens) exceeds hard limit ({hard_max})"
    );
    let schema = review_synthesis_schema();
    let review: ReviewSynthesis = ctx
        .structured("ReviewSynthesis", prompt, schema, ModelTier::Strong)
        .await?;

    let catalog = SourceCatalog::new(&all_cards);
    let (mut body, pre_removed_urls) =
        normalize_urls_to_markers(&render_report_body(&review, &catalog), &catalog);
    if ctx.settings.synthesis_verify_citations {
        body = flag_unsupported_citations(ctx, body, &catalog).await;
    }
    let mut report = bind_and_verify_citations(&body, &catalog);
    report.removed_urls.extend(pre_removed_urls);
    if !report.unknown_ids.is_empty() || !report.removed_urls.is_empty() {
        warn!(
            "removed citations that match no source: ids {:?}, urls {:?}",
            report.unknown_ids, report.removed_urls
        );
    }
    if report.cited_ids.is_empty() {
        warn!("the report cites no sources");
    }
    Ok(report.markdown)
}

/// The report with `[S#]` markers, before they become links.
fn render_report_body(review: &ReviewSynthesis, catalog: &SourceCatalog<'_>) -> String {
    let mut parts = vec![
        "# Research Synthesis".to_string(),
        review.executive_summary.trim().to_string(),
    ];
    for section in &review.sections {
        let heading = section.heading.trim_start_matches('#').trim();
        // The source list is generated, so a second one could only disagree with it.
        if ["sources", "references"].contains(&heading.to_lowercase().as_str()) {
            continue;
        }
        parts.push(format!("## {heading}"));
        let body = section.body_markdown.trim();
        let cited_inline = catalog.ids_in(body);
        let uncited: Vec<String> = catalog
            .known_ids(&section.source_ids)
            .into_iter()
            .filter(|id| !cited_inline.contains(id))
            .collect();
        parts.push(body.to_string());
        if !uncited.is_empty() {
            parts.push(format!("Also based on {}.", markers(&uncited)));
        }
    }
    if !review.conflicts_and_caveats.is_empty() {
        parts.push("## Conflicts and Caveats".to_string());
        parts.push(bullets(&review.conflicts_and_caveats));
    }
    parts.push("## Bottom Line".to_string());
    parts.push(review.recommendation.trim().to_string());
    if !review.gaps.is_empty() {
        parts.push("## Gaps".to_string());
        parts.push(bullets(&review.gaps));
    }
    parts.join("\n\n")
}

fn bullets(items: &[String]) -> String {
    items
        .iter()
        // Models sometimes write the bullet themselves.
        .map(|item| {
            let text = item.trim();
            let text = text
                .strip_prefix("- ")
                .or(text.strip_prefix("* "))
                .unwrap_or(text);
            format!("- {text}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Merge summaries level by level until one is left. Every level at least halves the count or
/// groups by budget, so it always ends.
async fn merge_summary_tree(
    ctx: SynthesisCtx<'_>,
    mut current: Vec<LaneSummaryPacket>,
) -> Result<LaneSummaryPacket> {
    let mut level = 1;
    while current.len() > 1 {
        let mut groups = group_for_merge(ctx, &current);
        if groups.len() >= current.len() || level >= MAX_MERGE_DEPTH {
            groups = current.chunks(2).map(<[_]>::to_vec).collect();
        }
        let calls: Vec<_> = groups
            .into_iter()
            .enumerate()
            .map(|(idx, group)| merge_group(ctx, group, level, idx + 1))
            .collect();
        current = stream::iter(calls)
            .buffered(SYNTHESIS_CONCURRENCY)
            .try_collect()
            .await?;
        level += 1;
    }
    Ok(current.remove(0))
}

async fn merge_group(
    ctx: SynthesisCtx<'_>,
    group: Vec<LaneSummaryPacket>,
    level: usize,
    number: usize,
) -> Result<LaneSummaryPacket> {
    let lane_name = format!("Merge L{level} G{number}");
    let children = format_child_summaries(&group);
    let build = |evidence: &str| {
        build_merge_synthesis_prompt(ctx.prompt, &lane_name, &children, evidence, ctx.profile)
    };
    let evidence = hydrate_evidence(
        &group,
        estimate_tokens(&build("")),
        merge_limits(ctx.settings),
        ctx.settings,
    );
    let prompt = build(&format_source_cards(&evidence));
    let merge_tokens = estimate_tokens(&prompt);
    let merge_hard_max = ctx.settings.synthesis_merge_hard_max_tokens;
    ensure!(
        merge_tokens <= merge_hard_max,
        "merge synthesis prompt ({merge_tokens} tokens) exceeds hard limit ({merge_hard_max})"
    );
    let schema = lane_synthesis_schema();
    let mut synthesis: LaneSynthesis = ctx
        .structured("MergeSynthesis", prompt, schema, ModelTier::Fast)
        .await?;
    let cards = unique_cards(&group);
    keep_known_sources(&mut synthesis, &cards);
    Ok(LaneSummaryPacket {
        lane_goal: format!("Merged summaries at level {level}"),
        lane_name,
        synthesis,
        cards,
    })
}

/// Neighboring packets that fit one merge prompt together.
fn group_for_merge(
    ctx: SynthesisCtx<'_>,
    packets: &[LaneSummaryPacket],
) -> Vec<Vec<LaneSummaryPacket>> {
    let mut groups: Vec<Vec<LaneSummaryPacket>> = Vec::new();
    let mut group_tokens = 0;
    for packet in packets {
        let tokens = estimate_tokens(&format_summary_packet(packet));
        match groups.last_mut() {
            Some(group)
                if group.len() < ctx.settings.synthesis_merge_max_children
                    && group_tokens + tokens <= ctx.settings.synthesis_merge_target_tokens =>
            {
                group.push(packet.clone());
                group_tokens += tokens;
            }
            _ => {
                groups.push(vec![packet.clone()]);
                group_tokens = tokens;
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::domain::{Claim, EvidenceType};

    fn source_card(id: &str, url: &str, work_id: Option<&str>, score: i32) -> SourceCard {
        SourceCard {
            lane_name: "L".into(),
            lane_goal: "g".into(),
            url: url.into(),
            title: Some(format!("Title {id}")),
            source_query: None,
            source_kind: "web".into(),
            distilled_text: format!("Measured result from {id}."),
            relevance_score: score,
            discoveries: vec![],
            published_date: None,
            work_id: work_id.map(str::to_owned),
            source_id: Some(id.into()),
        }
    }

    #[test]
    fn hydrate_evidence_enforces_max_sources_and_work_dedup_on_cited_cards() {
        let env = HashMap::from([
            ("SYNTHESIS_MERGE_MAX_SOURCES".into(), "1".into()),
            ("SYNTHESIS_FINAL_MAX_SOURCES".into(), "1".into()),
        ]);
        let settings = Settings::from_env_map(&env);
        let packet = LaneSummaryPacket {
            lane_name: "L".into(),
            lane_goal: "g".into(),
            synthesis: LaneSynthesis {
                summary: "s".into(),
                claims: vec![Claim {
                    claim: "c".into(),
                    source_ids: vec!["S1".into(), "S2".into()],
                    evidence_type: EvidenceType::Measurement,
                    caveat: None,
                }],
                conflicts: vec![],
                sources: vec![],
                gaps: vec![],
            },
            cards: vec![
                source_card("S1", "https://a.test/1", Some("w1"), 90),
                source_card("S2", "https://b.test/2", Some("w2"), 80),
                source_card("S3", "https://c.test/3", Some("w3"), 100),
            ],
        };

        let merged = hydrate_evidence(
            std::slice::from_ref(&packet),
            100,
            merge_limits(&settings),
            &settings,
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source_id.as_deref(), Some("S1"));

        let final_cards = hydrate_evidence(
            std::slice::from_ref(&packet),
            100,
            final_limits(&settings),
            &settings,
        );
        assert_eq!(final_cards.len(), 1);
        assert_eq!(final_cards[0].source_id.as_deref(), Some("S1"));

        // Cited duplicate versions of one work also collapse to one card under work_id dedup.
        let mut dup_packet = packet.clone();
        dup_packet.cards[1].work_id = Some("w1".into());
        let wide_limits = PackLimits {
            target_tokens: 50_000,
            hard_max_tokens: 50_000,
            max_sources: 5,
        };
        let deduped = hydrate_evidence(&[dup_packet], 100, wide_limits, &settings);
        let ids: Vec<&str> = deduped
            .iter()
            .filter_map(|c| c.source_id.as_deref())
            .collect();
        assert_eq!(ids, ["S1", "S3"]);
    }

    #[tokio::test]
    async fn synthesize_report_rejects_fixed_summary_exceeding_hard_token_limit() {
        use crate::llm::{LlmResponse, LlmRunner};
        use crate::text::resolve_research_profile;

        struct PanicLlm;
        #[async_trait::async_trait]
        impl LlmRunner for PanicLlm {
            async fn run(&self, _req: LlmRequest) -> Result<LlmResponse> {
                panic!("oversized prompt must fail before calling the LLM");
            }
        }

        let env = HashMap::from([
            ("SYNTHESIS_FINAL_TARGET_TOKENS".into(), "4000".into()),
            ("SYNTHESIS_FINAL_HARD_MAX_TOKENS".into(), "4000".into()),
        ]);
        let settings = Settings::from_env_map(&env);
        let profile = resolve_research_profile("q", None);
        let huge_packet = LaneSummaryPacket {
            lane_name: "Huge".into(),
            lane_goal: "g".into(),
            synthesis: LaneSynthesis {
                summary: "Oversized summary sentence. ".repeat(1200),
                claims: vec![],
                conflicts: vec![],
                sources: vec![],
                gaps: vec![],
            },
            cards: vec![source_card("S1", "https://a.test/1", None, 90)],
        };
        let llm = PanicLlm;
        let ctx = SynthesisCtx {
            prompt: "q",
            profile: &profile,
            settings: &settings,
            llm: &llm,
            usage: None,
            model_override: None,
        };
        let err = synthesize_report(ctx, vec![huge_packet]).await.unwrap_err();
        assert!(err.to_string().contains("exceeds hard limit"), "{err}");
    }
}
