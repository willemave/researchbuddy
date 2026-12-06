//! PDF download, pure-Rust text extraction (`pdf-extract`), and LLM summarization.

use std::fs;
use std::path::Path;
use std::time::Duration;

use futures_util::StreamExt;
use tracing::warn;
use url::Url;

use crate::config::Settings;
use crate::llm::{build_pdf_summary_prompt, LlmRequest, LlmRunner, ModelTier};
use crate::providers::media::CustomContent;
use crate::storage::url_to_filename;
use crate::text::clip_chars;

pub fn is_pdf_url(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .is_some_and(|u| u.path().to_ascii_lowercase().ends_with(".pdf"))
}

pub async fn fetch_pdf_content(
    url: &str,
    client: &reqwest::Client,
    settings: &Settings,
    llm: &dyn LlmRunner,
    pdf_dir: &Path,
) -> Option<CustomContent> {
    let resp = match client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            warn!(
                "PDF download failed with HTTP {} for {url}",
                r.status().as_u16()
            );
            return None;
        }
        Err(err) => {
            warn!("PDF download failed for {url}: {err}");
            return None;
        }
    };

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.contains("application/pdf") && !is_pdf_url(url) {
        return None;
    }

    if let Some(len) = resp.content_length() {
        if len as usize > settings.pdf_max_bytes {
            warn!("PDF too large ({len} bytes): {url}");
            return None;
        }
    }

    let mut owned_bytes: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(data) = chunk else {
            warn!("PDF stream failed for {url}");
            return None;
        };
        if owned_bytes.len() + data.len() > settings.pdf_max_bytes {
            warn!("PDF exceeded max bytes ({}): {url}", settings.pdf_max_bytes);
            return None;
        }
        owned_bytes.extend_from_slice(&data);
    }

    if fs::create_dir_all(pdf_dir).is_ok() {
        let pdf_path = pdf_dir.join(url_to_filename(url, ".pdf", None));
        let _ = fs::write(&pdf_path, &owned_bytes);
    }

    let extracted = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(&owned_bytes))
            .ok()
            .and_then(|r| r.ok())
    })
    .await
    .ok()
    .flatten()?;

    let cleaned = extracted.trim();
    if cleaned.is_empty() {
        return None;
    }

    let llm_input = clip_chars(cleaned, settings.pdf_input_max_chars);
    let (summary, usage) = match llm
        .run(
            LlmRequest::text(
                build_pdf_summary_prompt(&llm_input, url),
                Some(settings.pdf_model_name.clone()),
            )
            .with_tier(ModelTier::Fast),
        )
        .await
    {
        Ok(resp) if !resp.message.trim().is_empty() => {
            (resp.message.trim().to_string(), Some(resp.usage))
        }
        Ok(_) => (clip_chars(cleaned, settings.pdf_summary_max_chars), None),
        Err(err) => {
            warn!("PDF LLM summarization failed for {url}: {err}");
            (clip_chars(cleaned, settings.pdf_summary_max_chars), None)
        }
    };

    let clipped = clip_chars(&summary, settings.pdf_summary_max_chars);
    let markdown = format!("# PDF Summary\nURL: {url}\n\n{clipped}")
        .trim()
        .to_string();
    let html = format!("<pre>{markdown}</pre>");
    Some(CustomContent {
        html,
        markdown,
        source: "pdf",
        usage,
        model_name: Some(settings.pdf_model_name.clone()),
    })
}
