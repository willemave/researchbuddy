//! Domain-specific research profiles, source routing, and query shaping.

use std::sync::OnceLock;

use regex::Regex;

use crate::domain::{ResearchMode, SourceKind, XLaneSize};

const DINING_KEYWORDS: &[&str] = &[
    "restaurant",
    "restaurants",
    "dining",
    "where to eat",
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

const SERVICES_KEYWORDS: &[&str] = &[
    "optometrist",
    "ophthalmologist",
    "eye doctor",
    "dentist",
    "doctor",
    "physician",
    "dermatologist",
    "pediatrician",
    "therapist",
    "veterinarian",
    "vet ",
    "plumber",
    "electrician",
    "contractor",
    "mechanic",
    "realtor",
    "clinic",
];

const TECH_KEYWORDS: &[&str] = &[
    "rust",
    "python",
    "typescript",
    "kubernetes",
    "postgres",
    "sqlite",
    "compiler",
    "framework",
    "database",
    "sdk",
    "api",
    "llm",
    "open source",
    "github",
    "hacker news",
];

const SCIENCE_KEYWORDS: &[&str] = &[
    "clinical trial",
    "meta-analysis",
    "systematic review",
    "pubmed",
    "arxiv",
    "peer-reviewed",
    "biomarker",
    "randomized controlled",
    "pathology",
    "neuroscience",
];

const BUSINESS_KEYWORDS: &[&str] = &[
    "earnings",
    "10-k",
    "sec filing",
    "valuation",
    "market share",
    "competitor analysis",
    "revenue growth",
    "gross margin",
    "public company",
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
    "spec",
    "specs",
];

#[derive(Debug, Clone)]
pub struct ResearchProfile {
    pub mode: ResearchMode,
    pub label: &'static str,
    pub planner_guidance: &'static str,
    pub refiner_guidance: &'static str,
    pub synthesis_guidance: &'static str,
    pub query_suffix: &'static str,
    /// Optional Exa `/search` `category` filters applied on seed queries.
    /// When `exa_primary_category` is true, index 0 uses `exa_categories[0]`;
    /// otherwise index 0 stays general web and subsequent queries apply `exa_categories`.
    pub exa_categories: &'static [&'static str],
    pub exa_primary_category: bool,
    pub use_reddit_search: bool,
    pub use_hn_search: bool,
    /// Size of the X lane unless the user chose one.
    pub x_lane: XLaneSize,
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
    if matches_any(&lowered, DINING_KEYWORDS) {
        return profile_for_mode(ResearchMode::Dining);
    }
    if matches_any(&lowered, SERVICES_KEYWORDS) {
        return profile_for_mode(ResearchMode::Services);
    }
    if matches_any(&lowered, SCIENCE_KEYWORDS) {
        return profile_for_mode(ResearchMode::Science);
    }
    if matches_any(&lowered, BUSINESS_KEYWORDS) {
        return profile_for_mode(ResearchMode::Business);
    }
    if matches_any(&lowered, TECH_KEYWORDS) {
        return profile_for_mode(ResearchMode::Tech);
    }
    if looks_like_product_review(&lowered) {
        return profile_for_mode(ResearchMode::Product);
    }
    profile_for_mode(ResearchMode::General)
}

pub fn profile_for_mode(mode: ResearchMode) -> ResearchProfile {
    match mode {
        ResearchMode::Services => ResearchProfile {
            mode: ResearchMode::Services,
            label: "Local Services & Providers",
            planner_guidance: "Treat this as a local service or provider search (such as doctors, optometrists, contractors, or clinics). Prioritize local Reddit communities (r/<city/county>), Nextdoor, neighborhood parent/community forums, clinic/provider pages, and verified patient or client reports. Avoid generic national SEO listicles and YouTube.",
            refiner_guidance: "Bias follow-up queries toward local Reddit threads, Nextdoor discussions, neighborhood forums, named practitioners, ownership/continuity, insurance or pricing details, and concrete patient or client caveats.",
            synthesis_guidance: "Answer as a practical local shortlist organized by need or neighborhood. Name specific practitioners and clinics, surface repeat local endorsements and caveats, and flag missing details like availability, pricing, or insurance.",
            query_suffix: r#"reddit OR nextdoor OR forum OR "local recommendations" OR neighborhood"#,
            exa_categories: &[],
            exa_primary_category: false,
            use_reddit_search: true,
            use_hn_search: false,
            x_lane: XLaneSize::Off,
            preferred_source_kinds: &[
                SourceKind::Reddit,
                SourceKind::Forum,
                SourceKind::LocalPublication,
                SourceKind::Web,
            ],
            discouraged_source_kinds: &[SourceKind::Youtube, SourceKind::Podcast],
            youtube_results: 0,
            podcast_results: 0,
        },
        ResearchMode::Product => ResearchProfile {
            mode: ResearchMode::Product,
            label: "Products & Ecommerce",
            planner_guidance: "Treat this as a product evaluation and buying task. Prioritize hands-on testing blogs, long-term owner reports, Reddit discussions, YouTube reviews/teardowns, comparative measurements, and reliability or complaint threads. Avoid shallow retailer pages unless they carry unique specifications.",
            refiner_guidance: "Bias follow-up queries toward independent tests, Reddit owner discussions, long-term reliability complaints, side-by-side comparisons, and YouTube reviews. Expand toward durability, tradeoffs, and edge-case ownership feedback.",
            synthesis_guidance: "Answer as a pragmatic buying brief. Make tradeoffs and measurements explicit, state who each option fits best, and separate marketing claims from reported real-world ownership.",
            query_suffix: r#"blog OR reddit OR discussion OR "hands on" OR comparison OR youtube"#,
            exa_categories: &["personal site"],
            exa_primary_category: false,
            use_reddit_search: true,
            use_hn_search: false,
            x_lane: XLaneSize::Off,
            preferred_source_kinds: &[
                SourceKind::Blog,
                SourceKind::Reddit,
                SourceKind::Youtube,
                SourceKind::Forum,
            ],
            discouraged_source_kinds: &[SourceKind::Podcast],
            youtube_results: 6,
            podcast_results: 0,
        },
        ResearchMode::Dining => ResearchProfile {
            mode: ResearchMode::Dining,
            label: "Dining & Food",
            planner_guidance: "Treat this as a dining recommendation task. Prioritize local magazines, city guides, neighborhood food publications, Reddit (r/<city>), food forums, and first-hand diner reports. Avoid generic SEO listicles and YouTube unless explicitly requested.",
            refiner_guidance: "Bias new queries toward local publications, neighborhood discussions, Reddit, food forums, and menu-specific diner feedback.",
            synthesis_guidance: "Answer as a recommendation brief. Surface atmosphere, standout dishes, pricing signals, neighborhood fit, and consensus or disagreement across locals.",
            query_suffix: r#""local magazine" OR reddit OR forum OR "neighborhood guide" OR blog"#,
            exa_categories: &[],
            exa_primary_category: false,
            use_reddit_search: true,
            use_hn_search: false,
            x_lane: XLaneSize::Off,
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
        ResearchMode::Tech => ResearchProfile {
            mode: ResearchMode::Tech,
            label: "Software & Technology",
            planner_guidance: "Treat this as a software, infrastructure, or technology evaluation. Prioritize official documentation, GitHub repos/issues, engineering postmortems, independent benchmarks, Hacker News discussions, and technical Reddit communities. Separate real production experience from vendor marketing.",
            refiner_guidance: "Bias follow-up queries toward benchmarks, GitHub issues, architecture write-ups, Hacker News threads, migration retrospectives, and failure modes.",
            synthesis_guidance: "Answer as an engineering decision brief. Surface concrete architectural tradeoffs, measured latency/cost/scale numbers, operational caveats, and adoption maturity.",
            query_suffix: r#"benchmark OR architecture OR postmortem OR github OR "hacker news" OR blog"#,
            exa_categories: &["personal site"],
            exa_primary_category: false,
            use_reddit_search: true,
            use_hn_search: true,
            x_lane: XLaneSize::Small,
            preferred_source_kinds: &[
                SourceKind::HackerNews,
                SourceKind::Blog,
                SourceKind::Reddit,
                SourceKind::Forum,
                SourceKind::Web,
            ],
            discouraged_source_kinds: &[],
            youtube_results: 2,
            podcast_results: 2,
        },
        ResearchMode::Science => ResearchProfile {
            mode: ResearchMode::Science,
            label: "Science & Academic Literature",
            planner_guidance: "Treat this as a scientific or academic research task. Prioritize peer-reviewed publications, preprints (arXiv, PubMed, bioRxiv, medRxiv), systematic reviews, meta-analyses, clinical guidelines, and primary PDFs. Report study designs, sample sizes, effect sizes, and conflicting evidence.",
            refiner_guidance: "Bias follow-up queries toward systematic reviews, meta-analyses, replication studies, primary datasets, methodology limitations, and recent 2024-2026 publications.",
            synthesis_guidance: "Answer as an evidence synthesis. Distinguish primary studies and systematic reviews from commentary, cite sample sizes and effect directions where reported, and call out uncertainty and evidence gaps.",
            query_suffix: r#"study OR paper OR "systematic review" OR arxiv OR pubmed OR pdf"#,
            exa_categories: &["publication"],
            exa_primary_category: true,
            use_reddit_search: false,
            use_hn_search: false,
            x_lane: XLaneSize::Off,
            preferred_source_kinds: &[SourceKind::Publication, SourceKind::Pdf, SourceKind::Web],
            discouraged_source_kinds: &[SourceKind::Youtube],
            youtube_results: 0,
            podcast_results: 1,
        },
        ResearchMode::Business => ResearchProfile {
            mode: ResearchMode::Business,
            label: "Business, Markets & Finance",
            planner_guidance: "Treat this as a company, market, or financial research task. Prioritize official company filings, earnings releases, investor letters, financial reports, industry news, and primary executive or analyst interviews. Keep dates, currencies, and denominators explicit.",
            refiner_guidance: "Bias follow-up queries toward earnings transcripts, SEC filings, financial metrics, competitive positioning, regulatory risk, and dated market data.",
            synthesis_guidance: "Answer as an analytical market brief. Lead with dated primary figures, distinguish verified filings from analyst estimates, and list material risks and unresolved questions.",
            query_suffix: r#"earnings OR filing OR "financial report" OR analysis OR news OR interview"#,
            exa_categories: &["company", "financial report", "news"],
            exa_primary_category: false,
            use_reddit_search: false,
            use_hn_search: false,
            x_lane: XLaneSize::Small,
            preferred_source_kinds: &[
                SourceKind::Pdf,
                SourceKind::Web,
                SourceKind::Podcast,
                SourceKind::Blog,
            ],
            discouraged_source_kinds: &[],
            youtube_results: 2,
            podcast_results: 3,
        },
        ResearchMode::General => ResearchProfile {
            mode: ResearchMode::General,
            label: "General Research",
            planner_guidance: "Treat this as a general research task. Prioritize broad coverage across primary sources, explainers, expert analysis, community discussions, podcasts, interviews, and high-signal web sources. Build lanes that expose competing frameworks, historical context, and current debates.",
            refiner_guidance: "Bias new queries toward primary sources, podcasts, interviews, explainers, and strong web analysis. Expand into adjacent terms, opposing views, and deeper context.",
            synthesis_guidance: "Answer as a research brief. Focus on the clearest conclusions, open questions, important disagreements, and concrete next steps for deeper study.",
            query_suffix: "podcast OR youtube OR interview OR explainer OR analysis OR discussion",
            exa_categories: &[],
            exa_primary_category: false,
            use_reddit_search: true,
            use_hn_search: false,
            x_lane: XLaneSize::Off,
            preferred_source_kinds: &[
                SourceKind::Podcast,
                SourceKind::Youtube,
                SourceKind::Blog,
                SourceKind::Forum,
                SourceKind::Reddit,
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
            ResearchMode::Dining
        );
        assert_eq!(
            infer_research_profile("best optometrist in Marin County").mode,
            ResearchMode::Services
        );
        assert_eq!(
            infer_research_profile("Bosch 800 vs Miele dishwasher review").mode,
            ResearchMode::Product
        );
        assert_eq!(
            infer_research_profile("Rust async runtime benchmark on Linux").mode,
            ResearchMode::Tech
        );
        assert_eq!(
            infer_research_profile("systematic review of sleep and longevity pubmed").mode,
            ResearchMode::Science
        );
        assert_eq!(
            infer_research_profile("history of solid state batteries").mode,
            ResearchMode::General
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
