//! Podcast discovery, Apple/RSS/HTML audio resolution, download, and transcription.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tracing::warn;
use url::Url;

use crate::domain::{PodcastEpisode, PodcastTranscript};
use crate::providers::media::audio::transcribe_audio_file;
use crate::providers::search::SearchHit;
use crate::storage::slugify;

const PODCAST_DOMAINS: &[&str] = &[
    "podcasts.apple.com",
    "open.spotify.com",
    "overcast.fm",
    "pca.st",
    "podbean.com",
    "buzzsprout.com",
    "simplecast.com",
    "libsyn.com",
    "megaphone.fm",
    "acast.com",
    "transistor.fm",
    "captivate.fm",
    "plinkhq.com",
    "podscan.fm",
];

const TRANSCRIBABLE_PODCAST_HOSTS: &[&str] = &[
    "podcasts.apple.com",
    "pod.wave.co",
    "podscan.fm",
    "plinkhq.com",
    "buzzsprout.com",
    "podbean.com",
    "simplecast.com",
    "libsyn.com",
    "megaphone.fm",
    "acast.com",
    "transistor.fm",
    "captivate.fm",
    "fireside.fm",
];

const PODCAST_MARKERS: &[&str] = &["episode", "interview", "show notes", "podcast"];
const AUDIO_SUFFIXES: &[&str] = &[".mp3", ".m4a", ".aac", ".wav", ".ogg"];
const EPISODE_PATH_MARKERS: &[&str] = &["/episode/", "/episodes/", "/ep/", "/e/"];
const STOPWORDS: &[&str] = &[
    "the", "and", "of", "a", "an", "to", "in", "on", "for", "with",
];

#[derive(Debug, Clone)]
pub struct PodcastAudioSource {
    pub audio_url: String,
    pub title: Option<String>,
}

const MAX_PODCAST_AUDIO_BYTES: usize = 250 * 1024 * 1024;

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub fn is_podcast_url(raw_url: &str, title: Option<&str>) -> bool {
    if let Ok(u) = Url::parse(raw_url) {
        if let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) {
            if PODCAST_DOMAINS
                .iter()
                .any(|d| host_matches_domain(&host, d))
            {
                return true;
            }
        }
    }
    if is_direct_audio_url(raw_url) {
        return true;
    }
    let lowered_title = title.unwrap_or("").to_ascii_lowercase();
    PODCAST_MARKERS.iter().any(|m| lowered_title.contains(m))
}

pub fn is_transcribable_podcast_url(raw_url: &str) -> bool {
    if is_direct_audio_url(raw_url) {
        return true;
    }
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();

    if host_matches_domain(&host, "podcasts.apple.com") {
        return extract_apple_episode_id(&parsed).is_some();
    }
    if host_matches_domain(&host, "pod.wave.co") {
        return path.starts_with("/podcast/") && path.matches('/').count() >= 3;
    }
    if !TRANSCRIBABLE_PODCAST_HOSTS
        .iter()
        .any(|d| host_matches_domain(&host, d))
    {
        return false;
    }
    EPISODE_PATH_MARKERS.iter().any(|m| path.contains(m))
}

pub async fn select_podcast_episodes(
    client: &reqwest::Client,
    hits: &[SearchHit],
    max_episodes: usize,
) -> Vec<PodcastEpisode> {
    if max_episodes == 0 {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut seen_urls = HashSet::new();
    for hit in hits {
        let url = hit.url.trim();
        if url.is_empty() || !is_podcast_url(url, hit.title.as_deref()) {
            continue;
        }
        if seen_urls.insert(url.to_string()) {
            candidates.push(PodcastEpisode {
                url: url.to_string(),
                title: hit.title.clone(),
                audio_url: None,
            });
        }
    }

    let mut episodes = Vec::new();
    let mut seen_audio = HashSet::new();
    let probe_limit = candidates.len().min((max_episodes * 4).max(max_episodes));
    for candidate in candidates.into_iter().take(probe_limit) {
        if let Ok(resolved) = resolve_podcast_audio_source(client, &candidate.url).await {
            if seen_audio.insert(resolved.audio_url.clone()) {
                episodes.push(PodcastEpisode {
                    url: candidate.url,
                    title: candidate.title.or(resolved.title),
                    audio_url: Some(resolved.audio_url),
                });
                if episodes.len() >= max_episodes {
                    break;
                }
            }
        }
    }
    episodes
}

pub async fn transcribe_podcast_episodes_with_timeout(
    client: &reqwest::Client,
    episodes: &[PodcastEpisode],
    audio_dir: &Path,
    transcript_dir: &Path,
    model_name: &str,
    timeout_secs: u64,
) -> Vec<PodcastTranscript> {
    if episodes.is_empty() {
        return Vec::new();
    }
    let fut = transcribe_podcast_episodes(client, episodes, audio_dir, transcript_dir, model_name);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await {
        Ok(list) => list,
        Err(_) => {
            warn!("Podcast ingestion timed out after {timeout_secs}s");
            Vec::new()
        }
    }
}

pub async fn transcribe_podcast_episodes(
    client: &reqwest::Client,
    episodes: &[PodcastEpisode],
    audio_dir: &Path,
    transcript_dir: &Path,
    model_name: &str,
) -> Vec<PodcastTranscript> {
    let _ = fs::create_dir_all(transcript_dir);
    let mut transcripts = Vec::new();
    for episode in episodes {
        match extract_podcast_transcript(client, episode, audio_dir, transcript_dir, model_name)
            .await
        {
            Ok((tid, resolved_title, text)) => {
                let path = transcript_dir.join(format!("{tid}.txt"));
                let _ = fs::write(&path, &text);
                transcripts.push(PodcastTranscript {
                    url: episode.url.clone(),
                    title: episode.title.clone().or(resolved_title),
                    transcript: text,
                });
            }
            Err(err) => {
                warn!("Skipping podcast episode {}: {err}", episode.url);
            }
        }
    }
    transcripts
}

pub async fn extract_podcast_transcript(
    client: &reqwest::Client,
    episode: &PodcastEpisode,
    audio_dir: &Path,
    _transcript_dir: &Path,
    model_name: &str,
) -> Result<(String, Option<String>, String)> {
    fs::create_dir_all(audio_dir)?;
    let resolved = if let Some(ref audio_url) = episode.audio_url {
        PodcastAudioSource {
            audio_url: audio_url.clone(),
            title: episode.title.clone(),
        }
    } else {
        resolve_podcast_audio_source(client, &episode.url).await?
    };

    let audio_path = download_audio_file(
        client,
        &resolved.audio_url,
        audio_dir,
        resolved.title.as_deref(),
    )
    .await?;
    let transcript = transcribe_audio_file(&audio_path, model_name).await?;
    let stem = audio_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("podcast")
        .to_string();
    Ok((stem, resolved.title, transcript))
}

pub async fn resolve_podcast_audio_source(
    client: &reqwest::Client,
    episode_url: &str,
) -> Result<PodcastAudioSource> {
    if is_direct_audio_url(episode_url) {
        return Ok(PodcastAudioSource {
            audio_url: episode_url.to_string(),
            title: title_from_url(episode_url),
        });
    }

    if let Some(apple) = resolve_apple_podcast_episode(client, episode_url).await? {
        return Ok(apple);
    }

    if let Some(html_res) = resolve_audio_from_html_page(client, episode_url).await? {
        return Ok(html_res);
    }

    bail!("podcast URL is not a supported episode or direct audio source")
}

async fn resolve_apple_podcast_episode(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<Option<PodcastAudioSource>> {
    let parsed = Url::parse(raw_url)?;
    let show_id = extract_apple_show_id(&parsed);
    let episode_id = extract_apple_episode_id(&parsed);
    let (Some(show_id), Some(episode_id)) = (show_id, episode_id) else {
        return Ok(None);
    };

    let lookup_url =
        format!("https://itunes.apple.com/lookup?id={show_id}&entity=podcastEpisode&limit=200");
    let resp = client
        .get(&lookup_url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("Apple Podcasts lookup failed")?
        .error_for_status()?;
    let payload: Value = resp.json().await?;

    let mut feed_url: Option<String> = None;
    let mut episode_title: Option<String> = None;

    if let Some(results) = payload.get("results").and_then(Value::as_array) {
        for item in results {
            if feed_url.is_none() && item.get("kind").and_then(Value::as_str) == Some("podcast") {
                feed_url = item
                    .get("feedUrl")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            if item.get("kind").and_then(Value::as_str) == Some("podcast-episode") {
                let tid = item
                    .get("trackId")
                    .map(|v| v.to_string().trim_matches('"').to_string())
                    .unwrap_or_default();
                if tid == episode_id {
                    episode_title = item
                        .get("trackName")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
            }
        }
    }

    let (Some(feed_url), Some(title)) = (feed_url, episode_title) else {
        bail!("Apple Podcasts URL did not resolve to an RSS episode");
    };

    let audio_url = resolve_audio_url_from_rss(client, &feed_url, &title)
        .await
        .ok_or_else(|| anyhow!("Apple Podcasts RSS feed did not expose an audio enclosure"))?;

    Ok(Some(PodcastAudioSource {
        audio_url,
        title: Some(title),
    }))
}

async fn resolve_audio_from_html_page(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<Option<PodcastAudioSource>> {
    let resp = client
        .get(raw_url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("podcast page fetch failed")?
        .error_for_status()?;
    let page_url = resp.url().clone();
    let body = resp.text().await?;
    let title = extract_html_title(&body);

    if let (Some(rss_url), Some(ref t)) = (extract_rss_url_from_html(&body, &page_url), &title) {
        if let Some(audio_url) = resolve_audio_url_from_rss(client, &rss_url, t).await {
            return Ok(Some(PodcastAudioSource { audio_url, title }));
        }
    }

    if let Some(audio_url) = extract_audio_url_from_html(&body, &page_url) {
        return Ok(Some(PodcastAudioSource { audio_url, title }));
    }

    Ok(None)
}

async fn resolve_audio_url_from_rss(
    client: &reqwest::Client,
    feed_url: &str,
    episode_title: &str,
) -> Option<String> {
    let xml = client
        .get(feed_url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()?;

    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(true);

    let mut in_item = false;
    let mut in_title = false;
    let mut current_title: Option<String> = None;
    let mut current_audio: Option<String> = None;

    let target_norm = normalize_title(episode_title);
    let target_tokens: HashSet<String> = tokenize_title(episode_title).into_iter().collect();
    let mut best_audio: Option<String> = None;
    let mut best_score = 0usize;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "item" {
                    in_item = true;
                    current_title = None;
                    current_audio = None;
                } else if in_item && name == "title" {
                    in_title = true;
                } else if in_item && name == "enclosure" && current_audio.is_none() {
                    current_audio = extract_enclosure_url(e);
                }
            }
            Ok(Event::Empty(ref e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if in_item && name == "enclosure" && current_audio.is_none() {
                    current_audio = extract_enclosure_url(e);
                }
            }
            Ok(Event::Text(ref e)) if in_item && in_title => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        current_title.get_or_insert_with(String::new).push_str(s);
                    }
                }
            }
            Ok(Event::CData(ref e)) if in_item && in_title => {
                let s = String::from_utf8_lossy(e.as_ref());
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    current_title
                        .get_or_insert_with(String::new)
                        .push_str(trimmed);
                }
            }
            Ok(Event::End(ref e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "title" {
                    in_title = false;
                } else if name == "item" {
                    if let (Some(ref item_title), Some(ref audio)) =
                        (&current_title, &current_audio)
                    {
                        if normalize_title(item_title) == target_norm {
                            return Some(audio.clone());
                        }
                        let item_tokens: HashSet<String> =
                            tokenize_title(item_title).into_iter().collect();
                        let score = item_tokens.intersection(&target_tokens).count();
                        if score > best_score {
                            best_score = score;
                            best_audio = Some(audio.clone());
                        }
                    }
                    in_item = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let min_score = match target_tokens.len() {
        0 => 0,
        1..=2 => target_tokens.len(),
        n => (n / 2).max(2),
    };
    if best_score >= min_score {
        best_audio
    } else {
        None
    }
}

fn extract_enclosure_url(e: &quick_xml::events::BytesStart<'_>) -> Option<String> {
    let mut href = None;
    let mut media_type = String::new();
    for attr in e.attributes().flatten() {
        let key = String::from_utf8_lossy(attr.key.local_name().as_ref()).to_ascii_lowercase();
        let val = String::from_utf8_lossy(&attr.value).to_string();
        if key == "url" || key == "href" {
            href = Some(val);
        } else if key == "type" {
            media_type = val.to_ascii_lowercase();
        }
    }
    let u = href?;
    if media_type.contains("audio") || is_direct_audio_url(&u) {
        Some(u)
    } else {
        None
    }
}

async fn download_audio_file(
    client: &reqwest::Client,
    audio_url: &str,
    output_dir: &Path,
    title: Option<&str>,
) -> Result<PathBuf> {
    let stem = {
        let raw = title
            .map(ToOwned::to_owned)
            .or_else(|| title_from_url(audio_url))
            .unwrap_or_else(|| "podcast-audio".to_string());
        let s = slugify(&raw);
        let clipped: String = s.chars().take(80).collect();
        if clipped.is_empty() {
            "podcast-audio".to_string()
        } else {
            clipped
        }
    };
    let suffix = audio_suffix_from_url(audio_url);
    let mut hasher = Sha256::new();
    hasher.update(audio_url.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    let target = output_dir.join(format!("{}-{stem}{suffix}", &digest[..12]));
    if target.exists() && fs::metadata(&target).map(|m| m.len()).unwrap_or(0) > 0 {
        return Ok(target);
    }

    let part = output_dir.join(format!("{}-{stem}{suffix}.part", &digest[..12]));
    let resp = client
        .get(audio_url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .context("podcast audio download failed")?
        .error_for_status()?;

    fs::create_dir_all(output_dir)?;
    let write_res: Result<usize> = async {
        let mut file = tokio::fs::File::create(&part).await?;
        let mut stream = resp.bytes_stream();
        let mut bytes_written = 0usize;
        while let Some(chunk) = stream.next().await {
            let data = chunk?;
            if data.is_empty() {
                continue;
            }
            bytes_written += data.len();
            if bytes_written > MAX_PODCAST_AUDIO_BYTES {
                bail!(
                    "podcast audio exceeds maximum allowed size ({MAX_PODCAST_AUDIO_BYTES} bytes)"
                );
            }
            file.write_all(&data).await?;
        }
        file.flush().await?;
        Ok(bytes_written)
    }
    .await;

    match write_res {
        Ok(n) if n > 0 => {}
        Ok(_) => {
            let _ = fs::remove_file(&part);
            bail!("podcast download produced an empty audio file");
        }
        Err(err) => {
            let _ = fs::remove_file(&part);
            return Err(err);
        }
    }
    fs::rename(&part, &target)?;
    Ok(target)
}

fn is_direct_audio_url(raw_url: &str) -> bool {
    Url::parse(raw_url).ok().is_some_and(|u| {
        let p = u.path().to_ascii_lowercase();
        AUDIO_SUFFIXES.iter().any(|s| p.ends_with(s))
    })
}

fn audio_suffix_from_url(raw_url: &str) -> &'static str {
    if let Ok(u) = Url::parse(raw_url) {
        let p = u.path().to_ascii_lowercase();
        for s in AUDIO_SUFFIXES {
            if p.ends_with(s) {
                return s;
            }
        }
    }
    ".mp3"
}

fn extract_apple_show_id(parsed: &Url) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"/id(\d+)").expect("valid regex"));
    re.captures(parsed.path())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn extract_apple_episode_id(parsed: &Url) -> Option<String> {
    parsed
        .query_pairs()
        .find(|(k, _)| k == "i")
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
}

fn extract_html_title(body: &str) -> Option<String> {
    static META_RE: OnceLock<Regex> = OnceLock::new();
    static TITLE_RE: OnceLock<Regex> = OnceLock::new();
    let meta_re = META_RE.get_or_init(|| {
        Regex::new(r#"(?i)<meta[^>]+property=["']og:title["'][^>]+content=["']([^"']+)["']"#)
            .unwrap()
    });
    if let Some(cap) = meta_re.captures(body).and_then(|c| c.get(1)) {
        let t = cap.as_str().trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let title_re = TITLE_RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());
    title_re
        .captures(body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
}

fn extract_rss_url_from_html(body: &str, page_url: &Url) -> Option<String> {
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static RSS_RE: OnceLock<Regex> = OnceLock::new();
    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)<link[^>]+type=["']application/(?:rss|atom)\+xml["'][^>]+href=["']([^"']+)["']"#,
        )
        .unwrap()
    });
    if let Some(href) = link_re.captures(body).and_then(|c| c.get(1)) {
        return page_url.join(href.as_str()).ok().map(|u| u.to_string());
    }
    let rss_re = RSS_RE
        .get_or_init(|| Regex::new(r#"(?i)https?://[^\s"'<>]+?\.rss(?:\?[^\s"'<>]*)?"#).unwrap());
    rss_re
        .find(body)
        .and_then(|m| page_url.join(m.as_str()).ok())
        .map(|u| u.to_string())
}

fn extract_audio_url_from_html(body: &str, page_url: &Url) -> Option<String> {
    static AUDIO_RE: OnceLock<Regex> = OnceLock::new();
    let cleaned = body
        .replace("\\/", "/")
        .replace("\\u002F", "/")
        .replace("\\u0026", "&");
    let re = AUDIO_RE.get_or_init(|| {
        Regex::new(r#"(?i)https?://[^\s"'<>]+?\.(?:mp3|m4a|aac|wav|ogg)(?:\?[^\s"'<>]*)?"#).unwrap()
    });
    re.find(&cleaned)
        .and_then(|m| page_url.join(m.as_str()).ok())
        .map(|u| u.to_string())
        .filter(|u| is_direct_audio_url(u))
}

fn tokenize_title(title: &str) -> Vec<String> {
    title
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty() && !STOPWORDS.contains(t))
        .map(ToOwned::to_owned)
        .collect()
}

fn normalize_title(title: &str) -> String {
    tokenize_title(title).join(" ")
}

fn title_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let stem = Path::new(parsed.path()).file_stem()?.to_str()?;
    let cleaned = stem.replace(['-', '_'], " ").trim().to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}
