//! Signal-dense source distillation, scoring, and source-card formatting.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::domain::{SourceCard, SourceKind};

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

const SIGNAL_MARKERS: &[&str] = &[
    "recommend",
    "tested",
    "comparison",
    "durability",
    "reliability",
    "quiet",
    "noise",
    "battery",
    "performance",
    "warranty",
    "return",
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

pub fn distill_source_text(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let cleaned = raw.trim();
    if cleaned.is_empty() {
        return String::new();
    }

    let candidates = extract_signal_segments(cleaned);
    let mut scored: Vec<(i32, String)> = Vec::new();
    let mut seen_segments: HashSet<String> = HashSet::new();

    for candidate in candidates {
        let normalized = normalize_segment(&candidate);
        if normalized.len() < 20 || !seen_segments.insert(normalized) {
            continue;
        }
        let score = score_segment(&candidate);
        if score <= 0 {
            continue;
        }
        scored.push((score, candidate));
    }

    if scored.is_empty() {
        return clip_chars(&collapse_whitespace(cleaned), max_chars);
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.len().cmp(&a.1.len())));

    let mut highlights = Vec::new();
    let mut quantitative = Vec::new();
    let mut caveats = Vec::new();

    for (_, candidate) in scored {
        let lowered = candidate.to_ascii_lowercase();
        if CAVEAT_MARKERS.iter().any(|m| lowered.contains(m)) {
            caveats.push(candidate);
        } else if numeric_signal_re().is_match(&candidate) {
            quantitative.push(candidate);
        } else {
            highlights.push(candidate);
        }
    }

    let mut parts = Vec::new();
    append_section(&mut parts, "Highlights", &highlights, 5);
    append_section(&mut parts, "Quantitative Signals", &quantitative, 4);
    append_section(&mut parts, "Caveats", &caveats, 3);

    let distilled = parts.join("\n").trim().to_string();
    if distilled.is_empty() {
        return clip_chars(&collapse_whitespace(cleaned), max_chars);
    }
    clip_chars(&distilled, max_chars)
}

fn extract_signal_segments(raw: &str) -> Vec<String> {
    let lines: Vec<String> = raw
        .lines()
        .map(|l| {
            l.trim_matches(|c: char| c.is_whitespace() || c == '-' || c == '*')
                .to_string()
        })
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() >= 6 {
        return lines;
    }

    // Split on sentence boundaries without lookbehind (Rust regex crate is linear-time).
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = raw.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        current.push(ch);
        let is_end = matches!(ch, '.' | '!' | '?');
        let next_is_ws = chars.get(idx + 1).is_some_and(|c| c.is_whitespace());
        if is_end && next_is_ws {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                segments.push(trimmed.to_string());
            }
            current.clear();
        }
    }
    let tail = current.trim();
    if !tail.is_empty() {
        segments.push(tail.to_string());
    }
    segments
}

fn normalize_segment(value: &str) -> String {
    value
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn score_segment(segment: &str) -> i32 {
    let lowered = segment.to_ascii_lowercase();
    if NOISE_MARKERS.iter().any(|m| lowered.contains(m)) {
        return -5;
    }
    let mut score = 0;
    if numeric_signal_re().is_match(segment) {
        score += 3;
    }
    if CAVEAT_MARKERS.iter().any(|m| lowered.contains(m)) {
        score += 2;
    }
    if SIGNAL_MARKERS.iter().any(|m| lowered.contains(m)) {
        score += 1;
    }
    let len = segment.chars().count();
    if (40..=280).contains(&len) {
        score += 1;
    }
    if len > 450 {
        score -= 1;
    }
    score
}

fn append_section(parts: &mut Vec<String>, heading: &str, values: &[String], limit: usize) {
    if values.is_empty() {
        return;
    }
    parts.push(format!("### {heading}"));
    for value in values.iter().take(limit) {
        parts.push(format!("- {value}"));
    }
    parts.push(String::new());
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
    if distilled_text.contains("### Quantitative Signals") {
        score += 6;
    }
    if distilled_text.contains("### Caveats") {
        score += 5;
    }
    if distilled_text.contains("### Highlights") {
        score += 3;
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
    let distilled_text = distill_source_text(raw, evidence_max_chars);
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
    })
}

pub fn format_source_card(card: &SourceCard) -> String {
    let title = card.title.as_deref().unwrap_or("(untitled)");
    let mut lines = vec![
        "### Source Card".to_string(),
        format!("Lane: {}", card.lane_name),
        format!("Goal: {}", card.lane_goal),
        format!("Type: {}", card.source_kind),
        format!("Relevance Score: {}/100", card.relevance_score),
        format!("Title: {title}"),
        format!("URL: {}", card.url),
    ];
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
    fn distills_signals_and_drops_cookie_noise() {
        let raw = "\
Accept all cookies and privacy policy before continuing.\n\
Tested at 42 dB noise level over 120 cycles with consistent drying.\n\
However, the lower rack tines are a known complaint on wide plates.\n\
We recommend this dishwasher for quiet apartment kitchens.\n\
Sign in or subscribe for newsletter advertisements.\n\
Battery backup is not applicable; power draw measured at 1.2 kWh per cycle.";
        let distilled = distill_source_text(raw, 1400);
        assert!(distilled.contains("### Quantitative Signals"));
        assert!(distilled.contains("### Caveats"));
        assert!(!distilled.to_ascii_lowercase().contains("cookies"));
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
