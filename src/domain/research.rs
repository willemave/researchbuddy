//! Research domain models: modes, lanes, source cards, synthesis, and follow-up memory.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResearchMode {
    Services,
    #[serde(alias = "product_review")]
    Product,
    #[serde(alias = "restaurant_recommendation")]
    Dining,
    Tech,
    Science,
    Business,
    #[serde(alias = "general_research")]
    General,
}

impl ResearchMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Services => "services",
            Self::Product => "product",
            Self::Dining => "dining",
            Self::Tech => "tech",
            Self::Science => "science",
            Self::Business => "business",
            Self::General => "general",
        }
    }
}

impl fmt::Display for ResearchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SearchProviderName {
    Exa,
    Tavily,
    Firecrawl,
    /// Google in a visible Chrome window. Used only when the user chose it.
    Chrome,
}

impl SearchProviderName {
    pub const ALL: [Self; 4] = [Self::Exa, Self::Tavily, Self::Firecrawl, Self::Chrome];
    /// Providers that need a key, in the order they are picked when several keys are set.
    pub const WITH_KEY: [Self; 3] = [Self::Exa, Self::Tavily, Self::Firecrawl];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Exa => "exa",
            Self::Tavily => "tavily",
            Self::Firecrawl => "firecrawl",
            Self::Chrome => "chrome",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let name = raw.trim();
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(name))
    }

    pub fn env_key_name(&self) -> Option<&'static str> {
        match self {
            Self::Exa => Some("EXA_API_KEY"),
            Self::Tavily => Some("TAVILY_API_KEY"),
            Self::Firecrawl => Some("FIRECRAWL_API_KEY"),
            Self::Chrome => None,
        }
    }

    pub fn signup_url(&self) -> Option<&'static str> {
        match self {
            Self::Exa => Some("https://dashboard.exa.ai/api-keys"),
            Self::Tavily => Some("https://app.tavily.com"),
            Self::Firecrawl => Some("https://www.firecrawl.dev/app/api-keys"),
            Self::Chrome => None,
        }
    }
}

impl fmt::Display for SearchProviderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much the X lane may search in one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum XLaneSize {
    /// Send nothing to X.
    Off,
    /// 2 searches, at most $0.15.
    Small,
    /// 4 searches, at most $0.40.
    Medium,
    /// 6 searches and 2 threads, at most $1.00.
    Large,
}

impl XLaneSize {
    pub const ALL: [Self; 4] = [Self::Off, Self::Small, Self::Medium, Self::Large];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let name = raw.trim();
        Self::ALL
            .into_iter()
            .find(|size| size.as_str().eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceKind {
    Youtube,
    Reddit,
    HackerNews,
    X,
    Publication,
    Podcast,
    Forum,
    Blog,
    LocalPublication,
    Pdf,
    Web,
}

impl SourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Youtube => "youtube",
            Self::Reddit => "reddit",
            Self::HackerNews => "hacker-news",
            Self::X => "x",
            Self::Publication => "publication",
            Self::Podcast => "podcast",
            Self::Forum => "forum",
            Self::Blog => "blog",
            Self::LocalPublication => "local-publication",
            Self::Pdf => "pdf",
            Self::Web => "web",
        }
    }

    pub fn infer(url: &str, title: Option<&str>) -> Self {
        let lowered = url.to_ascii_lowercase();
        if lowered.contains("youtube.com/") || lowered.contains("youtu.be/") {
            return Self::Youtube;
        }
        if lowered.contains("reddit.com") {
            return Self::Reddit;
        }
        if lowered.contains("news.ycombinator.com") {
            return Self::HackerNews;
        }
        // Compare the whole host: many others end in "x.com".
        let host = lowered.split('/').nth(2).unwrap_or_default();
        if matches!(host.trim_start_matches("www."), "x.com" | "twitter.com") {
            return Self::X;
        }
        if [
            "arxiv.org",
            "pubmed.ncbi.nlm.nih.gov",
            "pmc.ncbi.nlm.nih.gov",
            "nature.com",
            "science.org",
            "nejm.org",
            "thelancet.com",
            "dl.acm.org",
            "ieeexplore.ieee.org",
            "biorxiv.org",
            "medrxiv.org",
            "doi.org",
        ]
        .iter()
        .any(|m| lowered.contains(m))
        {
            return Self::Publication;
        }
        if crate::providers::media::podcast::is_podcast_url(url, title) {
            return Self::Podcast;
        }
        if ["forum", "community", "board", "discourse"]
            .iter()
            .any(|m| lowered.contains(m))
        {
            return Self::Forum;
        }
        if ["substack.com", "medium.com", "/blog", "blog."]
            .iter()
            .any(|m| lowered.contains(m))
        {
            return Self::Blog;
        }
        if [
            "eater.com",
            "infatuation.com",
            "timeout.com",
            "magazine",
            "local",
        ]
        .iter()
        .any(|m| lowered.contains(m))
        {
            return Self::LocalPublication;
        }
        if lowered.ends_with(".pdf") || lowered.contains(".pdf?") {
            return Self::Pdf;
        }
        Self::Web
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The kind of evidence a query looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryPurpose {
    PrimaryMeasurement,
    IndependentReplication,
    Counterexample,
    FirsthandReport,
    SpecOrFiling,
    #[default]
    General,
}

impl QueryPurpose {
    pub const ALL: [Self; 6] = [
        Self::PrimaryMeasurement,
        Self::IndependentReplication,
        Self::Counterexample,
        Self::FirsthandReport,
        Self::SpecOrFiling,
        Self::General,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PrimaryMeasurement => "primary_measurement",
            Self::IndependentReplication => "independent_replication",
            Self::Counterexample => "counterexample",
            Self::FirsthandReport => "firsthand_report",
            Self::SpecOrFiling => "spec_or_filing",
            Self::General => "general",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchQuery {
    pub query: String,
    pub rationale: String,
    #[serde(default)]
    pub purpose: QueryPurpose,
}

/// Whether a lane's later queries need what its earlier pages say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// All seed queries run at once.
    #[default]
    Parallel,
    /// Searches run in stages, and each stage reads its pages before the next one starts.
    Dependent,
}

impl ExecutionMode {
    pub const ALL: [Self; 2] = [Self::Parallel, Self::Dependent];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Parallel => "parallel",
            Self::Dependent => "dependent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneSpec {
    pub name: String,
    pub goal: String,
    pub seed_queries: Vec<SearchQuery>,
    #[serde(default)]
    pub url_budget: Option<usize>,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanePlan {
    pub lanes: Vec<LaneSpec>,
    /// Only asked for when the X lane is on.
    #[serde(default)]
    pub x_queries: Vec<XQuery>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XQuery {
    pub query: String,
    /// Search all of X instead of the last seven days.
    #[serde(default)]
    pub archive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneRefinement {
    #[serde(default)]
    pub status: RefinementStatus,
    /// Names, models, papers or people worth searching for next.
    #[serde(default)]
    pub entities: Vec<String>,
    /// Claims the lane has seen but not confirmed.
    #[serde(default)]
    pub unresolved_claims: Vec<String>,
    pub queries: Vec<SearchQuery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefinementStatus {
    #[default]
    Continue,
    AdequateSupport,
    NoNewLead,
}

impl RefinementStatus {
    pub const ALL: [Self; 3] = [Self::Continue, Self::AdequateSupport, Self::NoNewLead];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::AdequateSupport => "adequate_support",
            Self::NoNewLead => "no_new_lead",
        }
    }
}

/// What kind of support a claim has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceType {
    Measurement,
    OfficialRecord,
    FirsthandReport,
    ExpertAnalysis,
    SecondaryReport,
}

impl EvidenceType {
    pub const ALL: [Self; 5] = [
        Self::Measurement,
        Self::OfficialRecord,
        Self::FirsthandReport,
        Self::ExpertAnalysis,
        Self::SecondaryReport,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Measurement => "measurement",
            Self::OfficialRecord => "official_record",
            Self::FirsthandReport => "firsthand_report",
            Self::ExpertAnalysis => "expert_analysis",
            Self::SecondaryReport => "secondary_report",
        }
    }
}

/// One statement tied to the `S#` ids of the sources that support it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub claim: String,
    pub source_ids: Vec<String>,
    pub evidence_type: EvidenceType,
    #[serde(default)]
    pub caveat: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConflict {
    pub topic: String,
    pub positions: Vec<String>,
    pub source_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceNote {
    pub source_id: String,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneSynthesis {
    pub summary: String,
    pub claims: Vec<Claim>,
    pub conflicts: Vec<SourceConflict>,
    pub sources: Vec<SourceNote>,
    pub gaps: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportSection {
    pub heading: String,
    pub body_markdown: String,
    pub source_ids: Vec<String>,
}

/// The final report before citations are linked. It has no source list: that is generated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewSynthesis {
    pub executive_summary: String,
    pub sections: Vec<ReportSection>,
    pub conflicts_and_caveats: Vec<String>,
    pub recommendation: String,
    pub gaps: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrlTask {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    pub source_query: String,
    pub lane_name: String,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub provider_markdown: Option<String>,
    #[serde(default)]
    pub provider_html: Option<String>,
    #[serde(default)]
    pub provider_snippet: Option<String>,
    #[serde(default)]
    pub published_date: Option<String>,
    /// Set when the page is a published work, or was found at more than one URL.
    #[serde(default)]
    pub work_id: Option<String>,
    #[serde(default)]
    pub fused_score: f64,
    #[serde(default)]
    pub discoveries: Vec<crate::retrieval::Discovery>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneResult {
    pub lane_name: String,
    pub goal: String,
    pub url_tasks: Vec<UrlTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceCard {
    pub lane_name: String,
    pub lane_goal: String,
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub source_query: Option<String>,
    pub source_kind: String,
    pub distilled_text: String,
    pub relevance_score: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discoveries: Vec<crate::retrieval::Discovery>,
    // Runs stored before these fields existed load as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    /// Shared by different URLs of one underlying work, such as a paper's abstract and PDF.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// `S1..Sn`, the id prompts and reports cite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
}

impl SourceCard {
    /// Lanes whose searches found this source, or the card's own lane when none was recorded.
    pub fn discovery_lanes(&self) -> Vec<&str> {
        let mut lanes: Vec<&str> = Vec::new();
        for lane in self.discoveries.iter().filter_map(|d| d.lane.as_deref()) {
            if !lanes.contains(&lane) {
                lanes.push(lane);
            }
        }
        if lanes.is_empty() {
            lanes.push(&self.lane_name);
        }
        lanes
    }

    pub fn value_density(&self) -> f64 {
        self.relevance_score as f64 / (self.distilled_text.chars().count().max(200) as f64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowupMemory {
    pub run_id: String,
    pub prompt: String,
    pub synthesis_markdown: String,
    #[serde(default)]
    pub source_cards: Vec<SourceCard>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_x_hosts_are_x_posts() {
        for (url, kind) in [
            ("https://x.com/dana/status/1", SourceKind::X),
            ("https://www.twitter.com/dana/status/1", SourceKind::X),
            ("https://netflix.com/title/1", SourceKind::Web),
            ("https://a.test/?via=https://x.com/dana", SourceKind::Web),
        ] {
            assert_eq!(SourceKind::infer(url, None), kind, "{url}");
        }
    }
}
