//! YouTube and podcast transcript domain models.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeVideo {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeTranscript {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    pub transcript: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodcastEpisode {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub audio_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodcastTranscript {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    pub transcript: String,
}
