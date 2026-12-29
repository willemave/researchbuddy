//! Domain-specific media and source adapters (Reddit, PDF, YouTube, Podcast, local audio).

pub mod audio;
pub mod hackernews;
pub mod pdf;
pub mod podcast;
pub mod reddit;
pub mod x;
pub mod youtube;

use std::path::Path;

use crate::config::Settings;
use crate::domain::LlmUsage;
use crate::llm::LlmRunner;

#[derive(Debug, Clone)]
pub struct CustomContent {
    pub html: String,
    pub markdown: String,
    pub source: &'static str,
    pub usage: Option<LlmUsage>,
    pub model_name: Option<String>,
}

/// Route a URL to a domain-specific adapter if applicable.
pub async fn fetch_custom_content(
    url: &str,
    client: &reqwest::Client,
    settings: &Settings,
    llm: &dyn LlmRunner,
    videos_dir: &Path,
    transcripts_dir: &Path,
    pdf_dir: &Path,
) -> Option<CustomContent> {
    if reddit::is_reddit_url(url) {
        return reddit::fetch_reddit_content(url, client, settings).await;
    }
    if hackernews::is_hn_url(url) {
        return hackernews::fetch_hn_content(url, client).await;
    }
    if youtube::is_youtube_url(url) {
        return youtube::fetch_youtube_content(url, videos_dir, transcripts_dir, settings).await;
    }
    if pdf::is_pdf_url(url) {
        return pdf::fetch_pdf_content(url, client, settings, llm, pdf_dir).await;
    }
    None
}
