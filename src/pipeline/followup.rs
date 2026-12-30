//! Zero-recrawl follow-up memory loading, card ranking, and question answering.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use tracing::warn;

use crate::config::Settings;
use crate::constants::{
    FOLLOWUP_MEMORY_FILENAME, PODCAST_TRANSCRIPTS_FILENAME, YOUTUBE_TRANSCRIPTS_FILENAME,
};
use crate::domain::{
    FollowupMemory, PodcastTranscript, SourceCard, UrlRecord, UrlStatus, YouTubeTranscript,
};
use crate::llm::{build_followup_answer_prompt, LlmRequest, LlmRunner};
use crate::pipeline::synthesis::{final_limits, pack_source_cards};
use crate::storage::{find_url_artifact, resolve_stored_artifact_path, Storage};
use crate::text::{
    build_source_card, distill_source_for_query, estimate_tokens, score_source_card,
    tokenize_score_terms,
};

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
        match serde_json::from_str::<FollowupMemory>(&raw) {
            Ok(memory) if memory.run_id == run_id => return Ok(memory),
            Ok(memory) => warn!(
                "rebuilding follow-up memory: file run_id {} does not match requested {}",
                memory.run_id, run_id
            ),
            Err(err) => warn!("rebuilding unreadable follow-up memory: {err}"),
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

/// Replace each card's text with the passages of the stored page that answer `question`.
/// A card keeps its saved text when the page is no longer on disk.
pub fn refresh_cards_for_question(
    memory: &FollowupMemory,
    storage: &Storage,
    run_dir: &Path,
    question: &str,
    settings: &Settings,
) -> Result<FollowupMemory> {
    let stored_paths: HashMap<String, PathBuf> = storage
        .list_run_urls(&memory.run_id, Some(UrlStatus::Fetched))?
        .into_iter()
        .filter_map(|record| {
            let path = stored_markdown_path(storage, run_dir, &record)?;
            Some((record.url, path))
        })
        .collect();
    let mut refreshed = memory.clone();
    for card in &mut refreshed.source_cards {
        // The database may be missing the page, for example after a copy to another machine.
        let path = stored_paths.get(&card.url).cloned().or_else(|| {
            let title = card.title.as_deref();
            find_url_artifact(&run_dir.join("markdown"), &card.url, ".md", title)
        });
        let Some(raw) = path.and_then(|path| fs::read_to_string(path).ok()) else {
            continue;
        };
        let text =
            distill_source_for_query(&raw, question, &memory.prompt, settings.evidence_max_chars);
        if !text.is_empty() {
            card.distilled_text = text;
        }
    }
    Ok(refreshed)
}

fn stored_markdown_path(storage: &Storage, run_dir: &Path, record: &UrlRecord) -> Option<PathBuf> {
    record
        .markdown_path
        .as_deref()
        .and_then(|p| {
            resolve_stored_artifact_path(p, run_dir, Some("markdown"), Some(storage.db_path()))
        })
        .or_else(|| {
            let title = record.title.as_deref();
            find_url_artifact(&run_dir.join("markdown"), &record.url, ".md", title)
        })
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
        estimate_tokens(&build_followup_answer_prompt(memory, question, &[])),
        final_limits(settings),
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
    for record in url_records {
        let Some(md_path) = stored_markdown_path(storage, run_dir, &record) else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{RunRecord, RunStatus};
    use chrono::Utc;

    #[test]
    fn mismatched_memory_run_id_rebuilds_from_requested_run() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("researchbuddy.db");
        let run_dir = dir.path().join("run-b");
        let md_dir = run_dir.join("markdown");
        fs::create_dir_all(&md_dir).unwrap();
        let md_path = md_dir.join("page.md");
        fs::write(&md_path, "Run B measured 39 dB on silent cycle.").unwrap();

        let storage = Storage::new(db_path);
        storage.init_db().unwrap();
        storage
            .create_run(&RunRecord {
                run_id: "run-b".into(),
                prompt: "quiet dishwasher".into(),
                created_at: Utc::now(),
                status: RunStatus::Completed,
                max_urls: 5,
                max_agents: 1,
                headful: false,
                output_dir: run_dir.clone(),
            })
            .unwrap();
        storage
            .insert_urls(&[UrlRecord {
                run_id: "run-b".into(),
                url: "https://run-b.test/".into(),
                title: Some("Run B Page".into()),
                source_query: "Noise: quiet".into(),
                status: UrlStatus::Fetched,
                html_path: None,
                markdown_path: Some(md_path),
                error: None,
            }])
            .unwrap();

        // Plant a valid memory file copied from another run (`run-a`).
        let foreign = FollowupMemory {
            run_id: "run-a".into(),
            prompt: "other".into(),
            synthesis_markdown: "other".into(),
            source_cards: vec![],
        };
        fs::write(
            run_dir.join(FOLLOWUP_MEMORY_FILENAME),
            serde_json::to_string(&foreign).unwrap(),
        )
        .unwrap();

        let settings = Settings::from_env_map(&HashMap::new());
        let loaded = load_followup_memory(
            &storage,
            "run-b",
            &run_dir,
            "quiet dishwasher",
            "# Synthesis",
            &settings,
        )
        .unwrap();
        assert_eq!(loaded.run_id, "run-b");
        assert_eq!(loaded.source_cards.len(), 1);
        assert_eq!(loaded.source_cards[0].url, "https://run-b.test/");
    }
}
