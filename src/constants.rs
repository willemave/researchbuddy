//! Application constants.

use std::path::PathBuf;

pub const APP_NAME: &str = "ResearchBuddy";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const FOLLOWUP_MEMORY_FILENAME: &str = "followup_memory.json";
pub const YOUTUBE_TRANSCRIPTS_FILENAME: &str = "youtube_transcripts.json";
pub const RETRIEVAL_TELEMETRY_FILENAME: &str = "retrieval_telemetry.jsonl";
pub const PODCAST_TRANSCRIPTS_FILENAME: &str = "podcast_transcripts.json";

pub fn default_data_dir() -> PathBuf {
    if let Ok(configured) = std::env::var("RESEARCHBUDDY_HOME") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".researchbuddy")
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(raw)
}
