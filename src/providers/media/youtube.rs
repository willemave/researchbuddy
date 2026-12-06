//! YouTube detection, search, caption extraction (json3/vtt/xml), and Whisper fallback via `yt-dlp`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde_json::Value;
use tokio::process::Command;
use tracing::{info, warn};
use url::Url;

use crate::config::Settings;
use crate::domain::{YouTubeTranscript, YouTubeVideo};
use crate::providers::media::audio::transcribe_audio_file;
use crate::providers::media::CustomContent;
use crate::text::clip_chars;

const YOUTUBE_HOSTS: &[&str] = &[
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "youtu.be",
    "www.youtu.be",
];

pub fn is_youtube_url(raw_url: &str) -> bool {
    let trimmed = raw_url.trim();
    let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    Url::parse(&candidate)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|host| YOUTUBE_HOSTS.contains(&host.as_str()))
}

pub async fn fetch_youtube_content(
    url: &str,
    videos_dir: &Path,
    transcripts_dir: &Path,
    settings: &Settings,
) -> Option<CustomContent> {
    if !is_youtube_url(url) {
        return None;
    }
    let (tid, title, transcript) =
        match extract_youtube_transcript(url, videos_dir, transcripts_dir, &settings.whisper_model)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                warn!("YouTube handler failed for {url}: {err}");
                return None;
            }
        };

    if fs::create_dir_all(transcripts_dir).is_ok() {
        let _ = fs::write(transcripts_dir.join(format!("{tid}.txt")), &transcript);
    }

    let header = title.as_deref().unwrap_or("YouTube Transcript");
    let snippet = clip_chars(&transcript, settings.youtube_transcript_max_chars);
    let markdown = format!("# {header}\nURL: {url}\n\n{snippet}")
        .trim()
        .to_string();
    let html = format!("<pre>{markdown}</pre>");
    Some(CustomContent {
        html,
        markdown,
        source: "youtube",
        usage: None,
        model_name: None,
    })
}

pub async fn transcribe_youtube_videos_with_timeout(
    query: &str,
    max_videos: usize,
    audio_dir: &Path,
    transcript_dir: &Path,
    model_name: &str,
    timeout_secs: u64,
) -> Vec<YouTubeTranscript> {
    if max_videos == 0 {
        return Vec::new();
    }
    let fut = transcribe_youtube_videos(query, max_videos, audio_dir, transcript_dir, model_name);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await {
        Ok(Ok(list)) => list,
        Ok(Err(err)) => {
            warn!("YouTube ingestion failed: {err}");
            Vec::new()
        }
        Err(_) => {
            warn!("YouTube ingestion timed out after {timeout_secs}s");
            Vec::new()
        }
    }
}

pub async fn transcribe_youtube_videos(
    query: &str,
    max_videos: usize,
    audio_dir: &Path,
    transcript_dir: &Path,
    model_name: &str,
) -> Result<Vec<YouTubeTranscript>> {
    if max_videos == 0 {
        return Ok(Vec::new());
    }
    let videos = search_youtube(query, max_videos).await?;
    if videos.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(transcript_dir)?;

    let mut transcripts = Vec::new();
    for video in videos.into_iter().take(max_videos) {
        match extract_youtube_transcript(&video.url, audio_dir, transcript_dir, model_name).await {
            Ok((tid, title, text)) => {
                let _ = fs::write(transcript_dir.join(format!("{tid}.txt")), &text);
                transcripts.push(YouTubeTranscript {
                    url: video.url,
                    title: video.title.or(title),
                    transcript: text,
                });
            }
            Err(err) => {
                warn!("Skipping YouTube video {}: {err}", video.url);
            }
        }
    }
    Ok(transcripts)
}

pub async fn search_youtube(query: &str, max_videos: usize) -> Result<Vec<YouTubeVideo>> {
    let yt_dlp = which::which("yt-dlp").context("yt-dlp not found in PATH")?;
    let search_arg = format!("ytsearch{max_videos}:{query}");
    let out = Command::new(yt_dlp)
        .args([
            "--dump-single-json",
            "--flat-playlist",
            "--no-warnings",
            "--quiet",
            "--",
            &search_arg,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to run yt-dlp search")?;

    if !out.status.success() {
        bail!(
            "yt-dlp search failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let payload: Value = serde_json::from_slice(&out.stdout)?;
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut videos = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let raw = entry
            .get("webpage_url")
            .or_else(|| entry.get("url"))
            .or_else(|| entry.get("id"))
            .and_then(Value::as_str);
        let Some(raw) = raw else { continue };
        let url = if raw.starts_with("http") {
            raw.to_string()
        } else {
            format!("https://www.youtube.com/watch?v={raw}")
        };
        if !is_youtube_url(&url) || !seen.insert(url.clone()) {
            continue;
        }
        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        videos.push(YouTubeVideo { url, title });
        if videos.len() >= max_videos {
            break;
        }
    }
    Ok(videos)
}

pub async fn extract_youtube_transcript(
    video_url: &str,
    audio_dir: &Path,
    transcript_dir: &Path,
    model_name: &str,
) -> Result<(String, Option<String>, String)> {
    let captions_dir = transcript_dir.join("_captions");
    match download_captions(video_url, &captions_dir).await {
        Ok(result) => return Ok(result),
        Err(err) => {
            info!("Falling back to audio transcription for {video_url}: {err}");
        }
    }

    let (audio_path, title) = download_audio(video_url, audio_dir).await?;
    let transcript = transcribe_audio_file(&audio_path, model_name).await?;
    let stem = audio_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("youtube")
        .to_string();
    Ok((stem, title, transcript))
}

async fn download_captions(
    video_url: &str,
    output_dir: &Path,
) -> Result<(String, Option<String>, String)> {
    let yt_dlp = which::which("yt-dlp").context("yt-dlp not found in PATH")?;
    fs::create_dir_all(output_dir)?;
    let outtmpl = output_dir.join("%(id)s.%(ext)s");
    // `--no-simulate` is required because `--print` implies `--simulate` in yt-dlp.
    let out = Command::new(yt_dlp)
        .args([
            "--no-simulate",
            "--skip-download",
            "--write-subs",
            "--write-auto-subs",
            "--sub-langs",
            "en,en-US,en-GB",
            "--sub-format",
            "json3/vtt/best",
            "--no-playlist",
            "--no-warnings",
            "--print",
            "%(id)s\t%(title)s",
            "-o",
            &outtmpl.to_string_lossy(),
            "--",
            video_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to run yt-dlp captions")?;

    if !out.status.success() {
        bail!(
            "yt-dlp caption download failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let first_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let mut parts = first_line.splitn(2, '\t');
    let video_id = parts.next().unwrap_or("").trim().to_string();
    let title = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if video_id.is_empty() {
        bail!("yt-dlp caption download returned no video id");
    }

    let caption_path = find_caption_file(output_dir, &video_id)
        .ok_or_else(|| anyhow!("no YouTube captions were available"))?;
    let transcript = parse_caption_file(&caption_path)?;
    if transcript.trim().is_empty() {
        bail!("downloaded YouTube captions were empty");
    }
    Ok((video_id, title, transcript))
}

async fn download_audio(video_url: &str, output_dir: &Path) -> Result<(PathBuf, Option<String>)> {
    let yt_dlp = which::which("yt-dlp").context("yt-dlp not found in PATH")?;
    fs::create_dir_all(output_dir)?;
    let outtmpl = output_dir.join("%(id)s.%(ext)s");
    // `--no-simulate` is required because `--print` implies `--simulate` in yt-dlp.
    let out = Command::new(yt_dlp)
        .args([
            "--no-simulate",
            "-f",
            "bestaudio/best",
            "-x",
            "--audio-format",
            "mp3",
            "--audio-quality",
            "192K",
            "--no-playlist",
            "--no-warnings",
            "--print",
            "%(id)s\t%(title)s",
            "-o",
            &outtmpl.to_string_lossy(),
            "--",
            video_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to run yt-dlp audio download")?;

    if !out.status.success() {
        bail!(
            "yt-dlp audio download failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let first_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let mut parts = first_line.splitn(2, '\t');
    let video_id = parts.next().unwrap_or("").trim().to_string();
    let title = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let audio_path = output_dir.join(format!("{video_id}.mp3"));
    if !audio_path.exists() {
        bail!("audio file not found after yt-dlp download");
    }
    Ok((audio_path, title))
}

fn find_caption_file(dir: &Path, video_id: &str) -> Option<PathBuf> {
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    for ext in ["json3", "vtt", "ttml", "srv3"] {
        let mut matches: Vec<&PathBuf> = entries
            .iter()
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.starts_with(video_id) && p.extension().and_then(|e| e.to_str()) == Some(ext)
            })
            .collect();
        matches.sort();
        if let Some(first) = matches.first() {
            return Some((*first).clone());
        }
    }
    None
}

fn parse_caption_file(path: &Path) -> Result<String> {
    let raw = fs::read_to_string(path)?;
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "json3" => parse_json3_captions(&raw),
        "vtt" => Ok(parse_vtt_captions(&raw)),
        _ => Ok(strip_xml_tags(&raw)),
    }
}

fn parse_json3_captions(raw: &str) -> Result<String> {
    let payload: Value = serde_json::from_str(raw)?;
    let mut lines: Vec<String> = Vec::new();
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        for event in events {
            let Some(segs) = event.get("segs").and_then(Value::as_array) else {
                continue;
            };
            let joined: String = segs
                .iter()
                .filter_map(|s| s.get("utf8").and_then(Value::as_str))
                .collect();
            let line = joined
                .replace('\n', " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if line.is_empty() || lines.last().is_some_and(|prev| prev == &line) {
                continue;
            }
            lines.push(line);
        }
    }
    Ok(lines.join("\n").trim().to_string())
}

fn parse_vtt_captions(raw: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());
    let mut lines: Vec<String> = Vec::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed == "WEBVTT"
            || trimmed.contains("-->")
            || trimmed.starts_with("NOTE")
            || trimmed.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let cleaned = tag_re
            .replace_all(trimmed, "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.is_empty() || lines.last().is_some_and(|prev| prev == &cleaned) {
            continue;
        }
        lines.push(cleaned);
    }
    lines.join("\n").trim().to_string()
}

fn strip_xml_tags(raw: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());
    tag_re
        .replace_all(raw, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_youtube_hosts_strictly() {
        assert!(is_youtube_url("https://www.youtube.com/watch?v=abc123"));
        assert!(is_youtube_url("https://youtu.be/abc123"));
        assert!(!is_youtube_url("https://evil.com/youtube.com/watch?v=1"));
        assert!(!is_youtube_url("https://notyoutube.com/watch?v=1"));
    }
}
