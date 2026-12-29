//! Run, URL, and runtime metadata domain models.

use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::{ResearchMode, XLaneSize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    InProgress,
    Completed,
    Failed,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => Self::InProgress,
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UrlStatus {
    Pending,
    Fetched,
    Failed,
}

impl UrlStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Fetched => "fetched",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "fetched" => Self::Fetched,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

impl fmt::Display for UrlStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRunRequest {
    pub prompt: String,
    pub max_urls: usize,
    pub max_agents: usize,
    pub headful: bool,
    pub navigation_timeout_ms: u64,
    pub output_dir: PathBuf,
    #[serde(default)]
    pub research_mode: Option<ResearchMode>,
    /// Overrides `X_LANE_SIZE` and the domain's default.
    #[serde(default)]
    pub x_lane: Option<XLaneSize>,
    #[serde(default)]
    pub planner_model: Option<String>,
    #[serde(default)]
    pub sub_agent_model: Option<String>,
    #[serde(default)]
    pub run_dir_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRunStats {
    pub total_urls: usize,
    pub fetched: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRunResult {
    pub run_id: String,
    pub prompt: String,
    pub created_at: DateTime<Utc>,
    pub stats: ReviewRunStats,
    pub synthesis_markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub prompt: String,
    pub created_at: DateTime<Utc>,
    pub status: RunStatus,
    pub max_urls: usize,
    pub max_agents: usize,
    pub headful: bool,
    pub output_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrlRecord {
    pub run_id: String,
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    pub source_query: String,
    pub status: UrlStatus,
    #[serde(default)]
    pub html_path: Option<PathBuf>,
    #[serde(default)]
    pub markdown_path: Option<PathBuf>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRuntimeRecord {
    pub run_id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub log_path: Option<PathBuf>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct RunPaths {
    pub run: PathBuf,
    pub html: PathBuf,
    pub markdown: PathBuf,
    pub lanes: PathBuf,
    pub videos: PathBuf,
    pub transcripts: PathBuf,
    pub pdf: PathBuf,
}
