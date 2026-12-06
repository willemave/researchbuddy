//! Filesystem layout and readable path helpers for runs and captured URLs.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use url::Url;

use crate::domain::RunPaths;

const RUN_PROMPT_SLUG_MAX_CHARS: usize = 64;
const SOURCE_STEM_MAX_CHARS: usize = 96;
const SOURCE_TITLE_SLUG_MAX_CHARS: usize = 56;
const SOURCE_URL_SLUG_MAX_CHARS: usize = 72;

pub fn build_run_dir_name(prompt: &str, run_id: &str, created_at: DateTime<Utc>) -> String {
    let timestamp = created_at.format("%Y-%m-%d_%H%M");
    let prompt_slug = slugify_path_part(prompt, RUN_PROMPT_SLUG_MAX_CHARS, "research-run");
    let run_suffix = slugify_path_part(run_id, 8, "run");
    format!("{timestamp}-{prompt_slug}_{run_suffix}")
}

pub fn build_run_paths(
    base_dir: &Path,
    run_id: &str,
    prompt: Option<&str>,
    created_at: Option<DateTime<Utc>>,
    run_dir_name: Option<&str>,
) -> Result<RunPaths> {
    let resolved_name = if let Some(name) = run_dir_name.filter(|s| !s.trim().is_empty()) {
        validate_run_dir_name(name)?
    } else if let (Some(p), Some(ts)) = (prompt, created_at) {
        build_run_dir_name(p, run_id, ts)
    } else {
        validate_run_dir_name(run_id)?
    };

    let run = base_dir.join(resolved_name);
    let html = run.join("html");
    let markdown = run.join("markdown");
    let lanes = run.join("lanes");
    let videos = run.join("videos");
    let transcripts = run.join("transcripts");
    let pdf = run.join("pdf");

    for dir in [&html, &markdown, &lanes, &videos, &transcripts, &pdf] {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;
    }

    Ok(RunPaths {
        run,
        html,
        markdown,
        lanes,
        videos,
        transcripts,
        pdf,
    })
}

pub fn url_to_filename(url: &str, suffix: &str, title: Option<&str>) -> String {
    let digest = short_sha256(url, 8);
    let stem = source_filename_stem(url, title);
    format!("{stem}_{digest}{suffix}")
}

/// Legacy filename format (`<sha256_16><suffix>`) for reading older Python run bundles.
pub fn legacy_url_to_filename(url: &str, suffix: &str) -> String {
    let digest = short_sha256(url, 16);
    format!("{digest}{suffix}")
}

pub fn find_url_artifact(
    dir: &Path,
    url: &str,
    suffix: &str,
    title: Option<&str>,
) -> Option<PathBuf> {
    let readable = dir.join(url_to_filename(url, suffix, title));
    if readable.exists() {
        return Some(readable);
    }
    let legacy = dir.join(legacy_url_to_filename(url, suffix));
    if legacy.exists() {
        return Some(legacy);
    }
    None
}

pub fn resolve_run_dir(
    stored_output_dir: &Path,
    run_id: &str,
    override_output_dir: Option<&Path>,
    storage_base_dir: Option<&Path>,
    db_path: Option<&Path>,
) -> PathBuf {
    let stored_name = stored_output_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(run_id);

    if let Some(override_dir) = override_output_dir {
        if let Some(override_name) = override_dir.file_name().and_then(|n| n.to_str()) {
            if override_name == run_id || override_name == stored_name {
                return override_dir.to_path_buf();
            }
        }
        return override_dir.join(stored_name);
    }

    if stored_output_dir.exists() {
        return stored_output_dir.to_path_buf();
    }

    let db_dir = db_path
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty());

    let mut candidates: Vec<PathBuf> = Vec::new();
    if stored_output_dir.is_relative() {
        if let Some(dir) = db_dir {
            candidates.push(dir.join(stored_output_dir));
        }
        if let Some(base) = storage_base_dir {
            if let Some(parent) = base.parent().filter(|p| !p.as_os_str().is_empty()) {
                candidates.push(parent.join(stored_output_dir));
            }
            candidates.push(base.join(stored_output_dir));
        }
    }
    if let Some(base) = storage_base_dir {
        candidates.push(base.join(stored_name));
        if stored_name != run_id {
            candidates.push(base.join(run_id));
        }
    }
    if let Some(dir) = db_dir {
        candidates.push(dir.join(stored_name));
        candidates.push(dir.join("storage").join(stored_name));
    }

    for candidate in candidates {
        if candidate.exists() {
            return candidate;
        }
    }

    if stored_output_dir.is_relative() {
        if let Some(dir) = db_dir {
            return dir.join(stored_output_dir);
        }
    }
    stored_output_dir.to_path_buf()
}

/// Resolve a stored artifact path (such as `markdown_path` or `log_path`), supporting
/// legacy v0.1.6 relative paths even when invoked from a different working directory.
pub fn resolve_stored_artifact_path(
    stored: &Path,
    run_dir: &Path,
    subdir: Option<&str>,
    db_path: Option<&Path>,
) -> Option<PathBuf> {
    if stored.exists() {
        return Some(stored.to_path_buf());
    }
    if stored.is_relative() {
        if let Some(db_dir) = db_path
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
        {
            let candidate = db_dir.join(stored);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        if let Some(parent) = run_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            let candidate = parent.join(stored);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    if let Some(name) = stored.file_name() {
        let candidate = match subdir {
            Some(sub) => run_dir.join(sub).join(name),
            None => run_dir.join(name),
        };
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

pub fn slugify(value: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in value.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts.join("-")
}

fn validate_run_dir_name(value: &str) -> Result<String> {
    let cleaned = value.trim();
    if cleaned.is_empty()
        || cleaned == "."
        || cleaned == ".."
        || cleaned.contains('/')
        || cleaned.contains('\\')
    {
        bail!("run_dir_name must be a single directory name");
    }
    Ok(cleaned.to_string())
}

fn short_sha256(value: &str, hex_len: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(hex_len);
    for byte in digest {
        if out.len() >= hex_len {
            break;
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out.truncate(hex_len);
    out
}

fn source_filename_stem(raw_url: &str, title: Option<&str>) -> String {
    let parsed = Url::parse(raw_url).ok();
    let domain_raw = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .map(|h| h.strip_prefix("www.").unwrap_or(h))
        .unwrap_or("");
    let domain_slug = slugify_path_part(domain_raw, SOURCE_URL_SLUG_MAX_CHARS, "source");

    if let Some(t) = title {
        let title_slug = slugify_path_part(t, SOURCE_TITLE_SLUG_MAX_CHARS, "");
        if !title_slug.is_empty() {
            return truncate_stem(&format!("{title_slug}_{domain_slug}"));
        }
    }

    if let Some(u) = parsed {
        let path_text = u.path().trim_matches('/');
        let path_slug = slugify_path_part(path_text, SOURCE_URL_SLUG_MAX_CHARS, "");
        if !path_slug.is_empty() {
            return truncate_stem(&format!("{domain_slug}_{path_slug}"));
        }
    }

    truncate_stem(&domain_slug)
}

fn truncate_stem(value: &str) -> String {
    let truncated: String = value.chars().take(SOURCE_STEM_MAX_CHARS).collect();
    let trimmed = truncated.trim_end_matches(['-', '_']);
    if trimmed.is_empty() {
        "source".to_string()
    } else {
        trimmed.to_string()
    }
}

fn slugify_path_part(value: &str, max_chars: usize, fallback: &str) -> String {
    let slug = slugify(value);
    if slug.is_empty() {
        return fallback.to_string();
    }
    let truncated: String = slug.chars().take(max_chars).collect();
    let trimmed = truncated.trim_end_matches('-');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn readable_run_dir_name_formats_timestamp_slug_and_suffix() {
        let ts = Utc.with_ymd_and_hms(2026, 12, 6, 16, 44, 0).unwrap();
        let name = build_run_dir_name("Best quiet dishwasher 2026!", "abcdef1234567890", ts);
        assert_eq!(name, "2026-12-06_1644-best-quiet-dishwasher-2026_abcdef12");
    }

    #[test]
    fn url_filename_uses_title_domain_and_hash() {
        let f = url_to_filename(
            "https://www.example.com/reviews/bosch-800",
            ".md",
            Some("Bosch 800 Long-Term Review"),
        );
        assert!(f.starts_with("bosch-800-long-term-review_example-com_"));
        assert!(f.ends_with(".md"));
    }

    #[test]
    fn rejects_path_traversal_in_run_dir_name() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(build_run_paths(tmp.path(), "abc", None, None, Some("../escape")).is_err());
    }
}
