//! Source cards of a run: built from stored page text, numbered once, packed per lane.

use std::fs;

use tracing::warn;

use crate::domain::{LaneResult, SourceCard, SourceKind, UrlTask};
use crate::llm::build_lane_synthesis_prompt;
use crate::pipeline::citations::assign_source_ids;
use crate::pipeline::review::RunCtx;
use crate::pipeline::synthesis::{merge_limits, pack_source_cards, LaneContextPacket};
use crate::storage::find_url_artifact;
use crate::text::{build_source_card, estimate_tokens};

pub(crate) struct LaneEvidence {
    name: String,
    goal: String,
    cards: Vec<SourceCard>,
}

#[derive(Default)]
pub(crate) struct EvidenceSet {
    pub(crate) lanes: Vec<LaneEvidence>,
}

impl EvidenceSet {
    pub(crate) fn add_lane(&mut self, ctx: &RunCtx<'_>, lane: &LaneResult) {
        let cards = lane
            .url_tasks
            .iter()
            .filter_map(|task| card_for_page(ctx, lane, task))
            .collect();
        self.push(&lane.lane_name, &lane.goal, cards);
    }

    /// Add transcripts, each given as URL, title and text.
    pub(crate) fn add_transcripts<'t>(
        &mut self,
        ctx: &RunCtx<'_>,
        name: &str,
        goal: &str,
        transcripts: impl Iterator<Item = (&'t str, Option<&'t str>, &'t str)>,
    ) {
        let prompt = &ctx.request.prompt;
        let max_chars = ctx.deps.settings.evidence_max_chars;
        let cards = transcripts
            .filter_map(|(url, title, text)| {
                build_source_card(prompt, name, goal, url, title, text, None, max_chars)
            })
            .collect();
        self.push(name, goal, cards);
    }

    fn push(&mut self, name: &str, goal: &str, cards: Vec<SourceCard>) {
        if !cards.is_empty() {
            self.lanes.push(LaneEvidence {
                name: name.to_string(),
                goal: goal.to_string(),
                cards,
            });
        }
    }

    pub(crate) fn has_non_x_cards(&self) -> bool {
        self.lanes.iter().any(|lane| {
            lane.cards
                .iter()
                .any(|card| card.source_kind != SourceKind::X.as_str())
        })
    }

    /// Number all sources. Lanes added later do not change earlier numbers.
    pub(crate) fn number_sources(&mut self) {
        assign_source_ids(self.lanes.iter_mut().flat_map(|lane| &mut lane.cards));
    }

    /// Prompt-sized packets for the lanes from index `first` on.
    pub(crate) fn packets(&self, ctx: &RunCtx<'_>, first: usize) -> Vec<LaneContextPacket> {
        let settings = &ctx.deps.settings;
        self.lanes[first..]
            .iter()
            .filter_map(|lane| {
                let prompt = build_lane_synthesis_prompt(
                    &ctx.request.prompt,
                    &lane.name,
                    &lane.goal,
                    "",
                    ctx.profile,
                );
                let prompt_tokens = estimate_tokens(&prompt);
                let limits = merge_limits(settings);
                let cards = pack_source_cards(&lane.cards, prompt_tokens, limits, settings);
                if cards.is_empty() {
                    warn!("Lane {} has no source that fits its prompt", lane.name);
                    return None;
                }
                Some(LaneContextPacket {
                    lane_name: lane.name.clone(),
                    lane_goal: lane.goal.clone(),
                    cards,
                })
            })
            .collect()
    }

    pub(crate) fn into_cards(self) -> Vec<SourceCard> {
        self.lanes.into_iter().flat_map(|lane| lane.cards).collect()
    }
}

fn card_for_page(ctx: &RunCtx<'_>, lane: &LaneResult, task: &UrlTask) -> Option<SourceCard> {
    let title = task.title.as_deref();
    let path = find_url_artifact(&ctx.run_paths.markdown, &task.url, ".md", title)?;
    let text = fs::read_to_string(path).ok()?;
    let mut card = build_source_card(
        &ctx.request.prompt,
        &lane.lane_name,
        &lane.goal,
        &task.url,
        title,
        &text,
        Some(&task.source_query),
        ctx.deps.settings.evidence_max_chars,
    )?;
    // Other lanes may have found this page too.
    card.discoveries = ctx
        .searches
        .discoveries_for(&task.url, task.work_id.as_deref());
    card.work_id = task.work_id.clone();
    card.published_date = task.published_date.clone();
    Some(card)
}
