//! Signal-dense source distillation, scoring, and source-card formatting.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::domain::{SourceCard, SourceKind};
use crate::text::passages::distill_source_for_query;

const CAVEAT_MARKERS: &[&str] = &[
    "however",
    "but",
    "downside",
    "issue",
    "problem",
    "complaint",
    "failure",
    "tradeoff",
    "caveat",
    "limitation",
    "concern",
];

const NOISE_MARKERS: &[&str] = &[
    "cookie",
    "privacy policy",
    "terms of service",
    "accept all",
    "sign in",
    "subscribe",
    "javascript",
    "advertisement",
];

fn numeric_signal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b\d+(?:[.,]\d+)?(?:%|x|ms|gb|tb|w|wh|mah|hz|fps|in|inch|hours?|mins?|minutes?|years?)?\b",
        )
        .expect("valid numeric signal regex")
    })
}

pub(crate) fn is_quantified(text: &str) -> bool {
    numeric_signal_re().is_match(text)
}

pub(crate) fn mentions_caveat(text: &str) -> bool {
    let lowered = text.to_lowercase();
    lowered
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| CAVEAT_MARKERS.contains(&word.strip_suffix('s').unwrap_or(word)))
}

/// Short site chrome such as cookie banners. Longer text that mentions cookies is content.
pub(crate) fn is_noise(text: &str) -> bool {
    const MAX_NOISE_CHARS: usize = 200;
    let lowered = text.to_lowercase();
    text.chars().count() <= MAX_NOISE_CHARS && NOISE_MARKERS.iter().any(|m| lowered.contains(m))
}

pub fn tokenize_score_terms(values: &[Option<&str>]) -> HashSet<String> {
    let mut tokens = HashSet::new();
    for value in values.iter().flatten() {
        for part in value
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
        {
            if part.len() >= 3 {
                tokens.insert(part.to_string());
            }
        }
    }
    tokens
}

/// Score a distilled source card against prompt and lane intent.
/// Deliberately excludes `source_query` from evidence text because the search query
/// is provenance, not proof that the fetched page is relevant.
#[allow(clippy::too_many_arguments)]
pub fn score_source_card(
    prompt: &str,
    lane_name: &str,
    lane_goal: &str,
    url: &str,
    title: Option<&str>,
    distilled_text: &str,
    source_kind: &str,
    evidence_max_chars: usize,
) -> i32 {
    let mut score: i32 = 20;
    let mut text = String::new();
    if let Some(t) = title {
        text.push_str(t);
        text.push(' ');
    }
    text.push_str(url);
    text.push(' ');
    text.push_str(distilled_text);
    let lowered = text.to_ascii_lowercase();

    let prompt_overlap = tokenize_score_terms(&[Some(prompt)])
        .into_iter()
        .filter(|tok| lowered.contains(tok))
        .count() as i32;
    let lane_overlap = tokenize_score_terms(&[Some(lane_name), Some(lane_goal)])
        .into_iter()
        .filter(|tok| lowered.contains(tok))
        .count() as i32;

    score += (prompt_overlap * 4).min(28);
    score += (lane_overlap * 3).min(18);
    if title.is_some_and(|t| !t.trim().is_empty()) {
        score += 4;
    }
    if is_quantified(distilled_text) {
        score += 6;
    }
    if mentions_caveat(distilled_text) {
        score += 5;
    }
    if matches!(
        source_kind,
        "reddit" | "youtube" | "podcast" | "forum" | "local-publication"
    ) {
        score += 2;
    }
    let char_len = distilled_text.chars().count();
    if char_len >= 200 && char_len <= evidence_max_chars {
        score += 4;
    }
    score.clamp(1, 100)
}

#[allow(clippy::too_many_arguments)]
pub fn build_source_card(
    prompt: &str,
    lane_name: &str,
    lane_goal: &str,
    url: &str,
    title: Option<&str>,
    raw: &str,
    source_query: Option<&str>,
    evidence_max_chars: usize,
) -> Option<SourceCard> {
    let distilled_text = distill_source_for_query(raw, prompt, lane_goal, evidence_max_chars);
    if distilled_text.is_empty() {
        return None;
    }
    let source_kind = SourceKind::infer(url, title).as_str().to_string();
    let relevance_score = score_source_card(
        prompt,
        lane_name,
        lane_goal,
        url,
        title,
        &distilled_text,
        &source_kind,
        evidence_max_chars,
    );
    Some(SourceCard {
        lane_name: lane_name.to_string(),
        lane_goal: lane_goal.to_string(),
        url: url.to_string(),
        title: title.map(ToOwned::to_owned),
        source_query: source_query.map(ToOwned::to_owned),
        source_kind,
        distilled_text,
        relevance_score,
        discoveries: Vec::new(),
        published_date: None,
        work_id: None,
        source_id: None,
    })
}

pub fn format_source_card(card: &SourceCard) -> String {
    let title = card.title.as_deref().unwrap_or("(untitled)");
    let mut lines = vec!["### Source Card".to_string()];
    if let Some(id) = &card.source_id {
        lines.push(format!("Source ID: {id}"));
    }
    lines.extend([
        format!("Lane: {}", card.lane_name),
        format!("Goal: {}", card.lane_goal),
        format!("Type: {}", card.source_kind),
        format!("Relevance Score: {}/100", card.relevance_score),
        format!("Title: {title}"),
        format!("URL: {}", card.url),
    ]);
    if let Some(date) = &card.published_date {
        lines.push(format!("Published: {date}"));
    }
    if let Some(work) = &card.work_id {
        lines.push(format!("Work ID: {work}"));
    }
    if !card.discoveries.is_empty() {
        // One search can list several versions of a work.
        let searches: HashSet<_> = card
            .discoveries
            .iter()
            .map(|d| (&d.provider, &d.query))
            .collect();
        lines.push(format!(
            "Discoveries: {} searches in {} lanes",
            searches.len(),
            card.discovery_lanes().len()
        ));
    }
    if let Some(q) = card.source_query.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("Source Query: {q}"));
    }
    lines.push(String::new());
    lines.push(card.distilled_text.clone());
    lines.join("\n")
}

pub fn format_source_cards(cards: &[SourceCard]) -> String {
    cards
        .iter()
        .map(format_source_card)
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn clip_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.trim_end().to_string();
    }
    text.chars()
        .take(max_chars)
        .collect::<String>()
        .trim_end()
        .to_string()
}

pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_drops_cookie_noise_and_shows_provenance() {
        let raw = "Accept all cookies and privacy policy before continuing.\n\n\
            Tested at 42 dB noise level over 120 cycles with consistent drying.";
        let mut card = build_source_card(
            "dishwasher noise",
            "Noise",
            "Measure noise",
            "https://a.test/1",
            Some("Noise test"),
            raw,
            None,
            1400,
        )
        .unwrap();
        assert!(!card.distilled_text.to_lowercase().contains("cookies"));
        card.source_id = Some("S4".into());
        card.published_date = Some("2026-01-02".into());
        let text = format_source_card(&card);
        assert!(text.contains("Source ID: S4") && text.contains("Published: 2026-01-02"));
    }

    #[test]
    fn score_source_card_does_not_inflate_from_source_query() {
        let score = score_source_card(
            "bosch 800 dishwasher noise",
            "Acoustics",
            "Measure decibel performance",
            "https://unrelated.example.com/gardening",
            Some("Spring Tomato Tips"),
            "Water tomatoes deeply twice a week in warm climates.",
            "web",
            1400,
        );
        assert!(score < 35, "irrelevant doc scored too high: {score}");
    }
}
