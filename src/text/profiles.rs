//! Research intent inference, source preferences, and query shaping.

use std::sync::OnceLock;

use regex::Regex;

use crate::domain::{ResearchMode, SourceKind};

const RESTAURANT_KEYWORDS: &[&str] = &[
    "restaurant",
    "restaurants",
    "dining",
    "where to eat",
    "food",
    "brunch",
    "dinner",
    "lunch",
    "breakfast",
    "tasting menu",
    "omakase",
    "pizza",
    "burger",
    "sushi",
    "taco",
    "tacos",
    "barbecue",
    "bbq",
    "coffee shop",
    "cafe",
    "cafes",
    "cocktail bar",
    "wine bar",
    "steakhouse",
];

const PRODUCT_KEYWORDS: &[&str] = &[
    "review",
    "reviews",
    "vs",
    "versus",
    "worth it",
    "buy",
    "purchase",
    "hands on",
    "hands-on",
    "comparison",
    "compare",
    "best",
    "top",
    "quietest",
    "durability",
    "battery life",
    "reliability",
    "model",
    "version",
    "spec",
    "specs",
];

const GENERAL_RESEARCH_HINTS: &[&str] = &[
    "research", "overview", "explain", "history", "trend", "topic", "industry", "market", "policy",
];

#[derive(Debug, Clone)]
pub struct ResearchProfile {
    pub mode: ResearchMode,
    pub label: &'static str,
    pub planner_guidance: &'static str,
    pub refiner_guidance: &'static str,
    pub synthesis_guidance: &'static str,
    pub query_suffix: &'static str,
    pub preferred_source_kinds: &'static [SourceKind],
    pub discouraged_source_kinds: &'static [SourceKind],
    pub youtube_results: usize,
    pub podcast_results: usize,
}

pub fn resolve_research_profile(prompt: &str, mode: Option<ResearchMode>) -> ResearchProfile {
    match mode {
        Some(explicit) => profile_for_mode(explicit),
        None => infer_research_profile(prompt),
    }
}

pub fn infer_research_profile(prompt: &str) -> ResearchProfile {
    let lowered = prompt.to_ascii_lowercase();
    if matches_any(&lowered, RESTAURANT_KEYWORDS) {
        return profile_for_mode(ResearchMode::RestaurantRecommendation);
    }
    if looks_like_product_review(&lowered) {
        return profile_for_mode(ResearchMode::ProductReview);
    }
    profile_for_mode(ResearchMode::GeneralResearch)
}

pub fn profile_for_mode(mode: ResearchMode) -> ResearchProfile {
    match mode {
        ResearchMode::RestaurantRecommendation => ResearchProfile {
            mode: ResearchMode::RestaurantRecommendation,
            label: "Restaurant Recommendations",
            planner_guidance: "Treat this as a restaurant recommendation task. Prioritize local magazines, city guides, neighborhood food publications, Reddit, Chowhound-style forums, and first-hand diner reports. Avoid generic SEO listicles. YouTube is low-priority unless the prompt explicitly asks for it.",
            refiner_guidance: "Bias new queries toward local publications, neighborhood discussions, Reddit, food forums, and menu-specific diner feedback. Avoid generic roundup phrasing and keep YouTube as a fallback only.",
            synthesis_guidance: "Answer as a recommendation brief. Surface atmosphere, signature dishes, pricing signals, neighborhood fit, and consensus or disagreement across locals.",
            query_suffix: r#""local magazine" OR reddit OR forum OR "neighborhood guide" OR blog"#,
            preferred_source_kinds: &[
                SourceKind::Reddit,
                SourceKind::Forum,
                SourceKind::Blog,
                SourceKind::LocalPublication,
            ],
            discouraged_source_kinds: &[SourceKind::Youtube, SourceKind::Podcast],
            youtube_results: 0,
            podcast_results: 0,
        },
        ResearchMode::ProductReview => ResearchProfile {
            mode: ResearchMode::ProductReview,
            label: "Product Reviews",
            planner_guidance: "Treat this as a product review task. Prioritize hands-on blog posts, owner reports, Reddit discussions, YouTube reviews, comparative testing, and reliability or complaint coverage. Avoid retailer pages unless they contain unique specs that matter.",
            refiner_guidance: "Bias new queries toward blog posts, Reddit threads, owner discussions, comparisons, complaints, and YouTube reviews. Keep expanding toward durability, tradeoffs, alternatives, and edge-case ownership feedback.",
            synthesis_guidance: "Answer as a pragmatic buying brief. Make the tradeoffs explicit, highlight who each option fits, and separate marketing claims from reported real-world use.",
            query_suffix: r#"blog OR reddit OR discussion OR "hands on" OR comparison OR youtube"#,
            preferred_source_kinds: &[
                SourceKind::Blog,
                SourceKind::Reddit,
                SourceKind::Youtube,
                SourceKind::Forum,
            ],
            discouraged_source_kinds: &[SourceKind::Podcast],
            youtube_results: 6,
            podcast_results: 1,
        },
        ResearchMode::GeneralResearch => ResearchProfile {
            mode: ResearchMode::GeneralResearch,
            label: "General Research",
            planner_guidance: "Treat this as a general research task. Prioritize broad coverage across explainers, expert analysis, podcasts, interviews, YouTube, and high-signal web sources. Build lanes that expose competing frameworks, historical context, and current debates.",
            refiner_guidance: "Bias new queries toward podcasts, interviews, explainers, YouTube, and strong web analysis. Expand into adjacent terms, opposing views, and deeper context rather than product-style buyer language.",
            synthesis_guidance: "Answer as a research brief. Focus on the clearest conclusions, open questions, important disagreements, and concrete next steps for deeper study.",
            query_suffix: "podcast OR youtube OR interview OR explainer OR analysis OR discussion",
            preferred_source_kinds: &[
                SourceKind::Podcast,
                SourceKind::Youtube,
                SourceKind::Blog,
                SourceKind::Forum,
                SourceKind::Web,
            ],
            discouraged_source_kinds: &[],
            youtube_results: 4,
            podcast_results: 4,
        },
    }
}

fn matches_any(value: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|k| value.contains(k))
}

fn looks_like_product_review(value: &str) -> bool {
    static PRODUCT_PATTERN: OnceLock<Regex> = OnceLock::new();
    if matches_any(value, PRODUCT_KEYWORDS) {
        return true;
    }
    if matches_any(value, GENERAL_RESEARCH_HINTS) {
        return false;
    }
    let re = PRODUCT_PATTERN.get_or_init(|| {
        Regex::new(r"\b[a-z]{3,}\s+(review|reviews|vs|comparison)\b").expect("valid regex")
    });
    re.is_match(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapedQuery {
    pub query: String,
    pub applied: bool,
}

pub fn shape_query(query: &str, suffix: &str, enabled: bool) -> ShapedQuery {
    if !enabled || suffix.trim().is_empty() {
        return ShapedQuery {
            query: query.to_string(),
            applied: false,
        };
    }

    static OR_SPLIT: OnceLock<Regex> = OnceLock::new();
    let split_re = OR_SPLIT.get_or_init(|| Regex::new(r"\s+OR\s+").expect("valid regex"));

    let lowered_query = query.to_ascii_lowercase();
    let remaining: Vec<&str> = split_re
        .split(suffix)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .filter(|c| !query_contains_clause(&lowered_query, &normalize_clause(c)))
        .collect();

    if remaining.is_empty() {
        return ShapedQuery {
            query: query.to_string(),
            applied: false,
        };
    }

    let shaped = format!("{} {}", query.trim(), remaining.join(" OR "))
        .trim()
        .to_string();
    let applied = shaped != query;
    ShapedQuery {
        query: shaped,
        applied,
    }
}

fn normalize_clause(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase()
}

fn query_contains_clause(lowered_query: &str, clause: &str) -> bool {
    if clause.is_empty() {
        return true;
    }
    if clause.contains(' ') {
        return lowered_query.contains(clause);
    }
    lowered_query
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| token == clause)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_modes_correctly() {
        assert_eq!(
            infer_research_profile("best sushi restaurant in portland").mode,
            ResearchMode::RestaurantRecommendation
        );
        assert_eq!(
            infer_research_profile("Bosch 800 vs Miele dishwasher review").mode,
            ResearchMode::ProductReview
        );
        assert_eq!(
            infer_research_profile("history of solid state batteries").mode,
            ResearchMode::GeneralResearch
        );
    }

    #[test]
    fn shapes_query_without_duplicating_existing_clauses() {
        let res = shape_query(
            "bosch 800 reddit review",
            r#"reddit OR forum OR "hands on""#,
            true,
        );
        assert!(res.applied);
        assert_eq!(res.query, r#"bosch 800 reddit review forum OR "hands on""#);
    }
}
