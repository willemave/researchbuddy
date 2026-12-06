//! Zero-recrawl follow-up memory loading, card ranking, and question answering.

use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::config::Settings;
use crate::constants::{
    FOLLOWUP_MEMORY_FILENAME, PODCAST_TRANSCRIPTS_FILENAME, YOUTUBE_TRANSCRIPTS_FILENAME,
};
use crate::domain::{FollowupMemory, PodcastTranscript, SourceCard, UrlStatus, YouTubeTranscript};
use crate::llm::{
    build_followup_answer_prompt, build_followup_answer_prompt_from_markdown, LlmRequest, LlmRunner,
};
use crate::pipeline::synthesis::pack_source_cards;
use crate::storage::{find_url_artifact, resolve_stored_artifact_path, Storage};
use crate::text::{build_source_card, score_source_card, tokenize_score_terms};

pub fn load_followup_memory(
    storage: &Storage,
    run_id: &str,
    run_dir: &Path,
    prompt: &str,
    synthesis_markdown: &str,
    settings: &Settings,
) -> Result<FollowupMemory> {
    let memory_file = run_dir.join(FOLLOWUP_MEMORY_FILENAME);
    if memory_file.exists() {
        let raw = fs::read_to_string(&memory_file)?;
        if let Ok(memory) = serde_json::from_str::<FollowupMemory>(&raw) {
            return Ok(memory);
        }
    }
    rebuild_followup_memory(
        storage,
        run_id,
        run_dir,
        prompt,
        synthesis_markdown,
        settings,
    )
}

pub fn rank_followup_source_cards(
    memory: &FollowupMemory,
    question: &str,
    settings: &Settings,
) -> Vec<SourceCard> {
    let question_tokens = tokenize_score_terms(&[Some(question)]);
    let mut ranked: Vec<SourceCard> = memory
        .source_cards
        .iter()
        .map(|card| {
            let q_score = score_source_card(
                question,
                &card.lane_name,
                &card.lane_goal,
                &card.url,
                card.title.as_deref(),
                &card.distilled_text,
                &card.source_kind,
                settings.evidence_max_chars,
            );
            let card_tokens = tokenize_score_terms(&[
                card.title.as_deref(),
                Some(&card.url),
                Some(&card.distilled_text),
                Some(&card.lane_name),
                Some(&card.lane_goal),
            ]);
            let overlap = question_tokens
                .iter()
                .filter(|t| card_tokens.contains(*t))
                .count() as i32;
            let overlap_boost = (overlap * 8).min(24);
            let combined =
                (((q_score as f64 * 0.85) + (card.relevance_score as f64 * 0.15)).round() as i32
                    + overlap_boost)
                    .clamp(1, 100);
            let mut copy = card.clone();
            copy.relevance_score = combined;
            copy
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.relevance_score
            .cmp(&a.relevance_score)
            .then_with(|| {
                b.value_density()
                    .partial_cmp(&a.value_density())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.distilled_text.len().cmp(&a.distilled_text.len()))
    });
    ranked
}

pub async fn answer_followup_question(
    memory: &FollowupMemory,
    question: &str,
    settings: &Settings,
    llm: &dyn LlmRunner,
    model_override: Option<&str>,
) -> Result<String> {
    let ranked = rank_followup_source_cards(memory, question, settings);
    let packed = pack_source_cards(
        &ranked,
        |cards_md| build_followup_answer_prompt_from_markdown(memory, question, cards_md),
        settings.synthesis_final_target_tokens,
        settings.synthesis_final_hard_max_tokens,
        settings.synthesis_final_max_sources,
        settings,
    );
    let prompt = build_followup_answer_prompt(memory, question, &packed);
    let model = model_override
        .unwrap_or(&settings.synthesizer_model)
        .to_string();
    let response = llm.run(LlmRequest::text(prompt, Some(model))).await?;
    Ok(response.message.trim().to_string())
}

fn rebuild_followup_memory(
    storage: &Storage,
    run_id: &str,
    run_dir: &Path,
    prompt: &str,
    synthesis_markdown: &str,
    settings: &Settings,
) -> Result<FollowupMemory> {
    let url_records = storage.list_run_urls(run_id, Some(UrlStatus::Fetched))?;
    let mut cards = Vec::new();
    let markdown_dir = run_dir.join("markdown");
    for record in url_records {
        let md_path = record
            .markdown_path
            .as_deref()
            .and_then(|p| {
                resolve_stored_artifact_path(p, run_dir, Some("markdown"), Some(storage.db_path()))
            })
            .or_else(|| {
                find_url_artifact(&markdown_dir, &record.url, ".md", record.title.as_deref())
            });
        let Some(md_path) = md_path else {
            continue;
        };
        let raw = fs::read_to_string(md_path).unwrap_or_default();
        let (lane_name, source_query) = split_source_query(&record.source_query);
        if let Some(card) = build_source_card(
            prompt,
            lane_name,
            "Persisted evidence from a prior run",
            &record.url,
            record.title.as_deref(),
            &raw,
            source_query,
            settings.evidence_max_chars,
        ) {
            cards.push(card);
        }
    }

    if let Ok(raw) = fs::read_to_string(run_dir.join(YOUTUBE_TRANSCRIPTS_FILENAME)) {
        if let Ok(list) = serde_json::from_str::<Vec<YouTubeTranscript>>(&raw) {
            for item in list {
                if let Some(card) = build_source_card(
                    prompt,
                    "Video Evidence",
                    "Supplementary evidence from YouTube transcripts",
                    &item.url,
                    item.title.as_deref(),
                    &item.transcript,
                    None,
                    settings.evidence_max_chars,
                ) {
                    cards.push(card);
                }
            }
        }
    }

    if let Ok(raw) = fs::read_to_string(run_dir.join(PODCAST_TRANSCRIPTS_FILENAME)) {
        if let Ok(list) = serde_json::from_str::<Vec<PodcastTranscript>>(&raw) {
            for item in list {
                if let Some(card) = build_source_card(
                    prompt,
                    "Podcast Evidence",
                    "Supplementary evidence from podcast transcripts",
                    &item.url,
                    item.title.as_deref(),
                    &item.transcript,
                    None,
                    settings.evidence_max_chars,
                ) {
                    cards.push(card);
                }
            }
        }
    }

    Ok(FollowupMemory {
        run_id: run_id.to_string(),
        prompt: prompt.to_string(),
        synthesis_markdown: synthesis_markdown.to_string(),
        source_cards: cards,
    })
}

fn split_source_query(raw: &str) -> (&str, Option<&str>) {
    if let Some((lane, query)) = raw.split_once(": ") {
        let lane_trimmed = lane.trim();
        let query_trimmed = query.trim();
        (
            if lane_trimmed.is_empty() {
                "Stored Evidence"
            } else {
                lane_trimmed
            },
            (!query_trimmed.is_empty()).then_some(query_trimmed),
        )
    } else if raw.trim().is_empty() {
        ("Stored Evidence", None)
    } else {
        ("Stored Evidence", Some(raw.trim()))
    }
}
