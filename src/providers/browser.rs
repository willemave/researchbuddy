//! HTTP static fetch and lazy `chromiumoxide` browser fallback behind a clean trait.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures_util::StreamExt;
use tempfile::TempDir;
use tokio::sync::Mutex;

use crate::providers::challenge::html_challenge;

const MAX_STATIC_HTML_BYTES: usize = 8 * 1024 * 1024;

/// Final address and HTTP status of the page. Status 0 means Chrome did not report one.
const NAVIGATION_RESULT_JS: &str = "[location.href, \
     performance.getEntriesByType('navigation')[0]?.responseStatus ?? 0]";

const HEADFUL_RETRY_MARKERS: &[&str] = &[
    "access denied",
    "forbidden",
    "captcha",
    "robot",
    "cloudflare",
    "blocked",
    "too many requests",
    "err_http2_protocol_error",
    "err_access_denied",
    "err_blocked_by_client",
    "403",
    "429",
];

pub fn should_retry_with_browser(error_message: &str) -> bool {
    let lowered = error_message.to_ascii_lowercase();
    HEADFUL_RETRY_MARKERS.iter().any(|m| lowered.contains(m))
}

/// One page as fetched, before anyone decides whether it is evidence.
#[derive(Debug, Clone)]
pub struct FetchedHtml {
    pub html: String,
    /// `None` when the browser did not report one.
    pub status_code: Option<u16>,
    pub final_url: String,
}

impl FetchedHtml {
    /// The HTML, unless the server answered with an error status or a bot check.
    pub fn into_page_html(self) -> Result<String> {
        if let Some(code) = self.status_code.filter(|code| *code >= 400) {
            bail!("HTTP {code}");
        }
        if let Some(marker) = html_challenge(&self.html) {
            bail!("blocked by a bot check (\"{marker}\")");
        }
        Ok(self.html)
    }
}

#[async_trait]
pub trait BrowserFetcher: Send + Sync {
    async fn fetch_html(&self, url: &str, timeout_ms: u64, headful: bool) -> Result<FetchedHtml>;
    async fn close(&self);
}

#[derive(Clone, Copy)]
pub(crate) enum WindowMode<'a> {
    Hidden,
    Visible,
    /// Visible, with cookies and settings kept in this folder.
    Profile(&'a Path),
}

pub(crate) struct BrowserHandle {
    browser: Browser,
    handler: tokio::task::JoinHandle<()>,
    /// Deleted when the browser is dropped.
    _temporary_profile: Option<TempDir>,
}

impl BrowserHandle {
    pub(crate) fn is_alive(&self) -> bool {
        !self.handler.is_finished()
    }

    pub(crate) async fn new_page(&self, url: &str) -> Result<Page> {
        Ok(self.browser.new_page(url).await?)
    }

    /// Ask Chrome to quit, so it saves its profile. It is killed if it does not answer.
    pub(crate) async fn close(mut self) {
        let quit = async {
            let _ = self.browser.close().await;
            let _ = self.browser.wait().await;
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), quit).await;
        self.handler.abort();
    }
}

pub(crate) async fn launch_browser(mode: WindowMode<'_>) -> Result<BrowserHandle> {
    // Two browsers cannot share a profile, and a hidden and a visible one may be open together.
    let temporary_profile = match mode {
        WindowMode::Hidden | WindowMode::Visible => Some(TempDir::new()?),
        WindowMode::Profile(_) => None,
    };
    let mut builder = BrowserConfig::builder();
    match (mode, &temporary_profile) {
        (WindowMode::Profile(dir), _) => builder = builder.user_data_dir(dir),
        (_, Some(dir)) => builder = builder.user_data_dir(dir.path()),
        (_, None) => {}
    }
    if !matches!(mode, WindowMode::Hidden) {
        builder = builder.with_head();
    }
    let config = builder
        .build()
        .map_err(|e| anyhow!("failed to build browser config: {e}"))?;
    let (browser, mut handler) = Browser::launch(config)
        .await
        .context("failed to launch Chromium via chromiumoxide")?;
    let handler = tokio::spawn(async move {
        while let Some(evt) = handler.next().await {
            if evt.is_err() {
                break;
            }
        }
    });
    Ok(BrowserHandle {
        browser,
        handler,
        _temporary_profile: temporary_profile,
    })
}

/// Lazily launches headless (and optionally headful) Chromium via `chromiumoxide`
/// only when static HTTP fetch fails or returns thin/blocked content.
///
/// The mutex is only held during launch/health checks, allowing concurrent page fetches
/// across lanes, guaranteed tab cleanup, and automatic relaunch if Chromium exits.
pub struct LazyChromiumFetcher {
    headless: Mutex<Option<Arc<BrowserHandle>>>,
    headful: Mutex<Option<Arc<BrowserHandle>>>,
    allow_headful: bool,
}

impl LazyChromiumFetcher {
    pub fn new(allow_headful: bool) -> Self {
        Self {
            headless: Mutex::new(None),
            headful: Mutex::new(None),
            allow_headful,
        }
    }

    async fn get_or_launch(&self, headful: bool) -> Result<Arc<BrowserHandle>> {
        let slot = if headful {
            &self.headful
        } else {
            &self.headless
        };
        let mut guard = slot.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
            // Handler exited (browser crashed); drop and relaunch.
            *guard = None;
        }
        let mode = if headful {
            WindowMode::Visible
        } else {
            WindowMode::Hidden
        };
        let launched = Arc::new(launch_browser(mode).await?);
        *guard = Some(launched.clone());
        Ok(launched)
    }
}

#[async_trait]
impl BrowserFetcher for LazyChromiumFetcher {
    async fn fetch_html(&self, url: &str, timeout_ms: u64, headful: bool) -> Result<FetchedHtml> {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(anyhow!("only http(s) URLs are supported"));
        }
        if headful && !self.allow_headful {
            return Err(anyhow!("headful fallback disabled"));
        }

        let browser = self.get_or_launch(headful).await?;
        let timeout = Duration::from_millis(timeout_ms);
        let page = tokio::time::timeout(timeout, browser.new_page(url))
            .await
            .with_context(|| format!("browser page open timed out for {url}"))?
            .with_context(|| format!("failed to open browser page for {url}"))?;

        let fetched = async {
            let _ = tokio::time::timeout(
                Duration::from_millis(timeout_ms.min(8_000)),
                page.find_element("body"),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(750)).await;
            let (final_url, status) = tokio::time::timeout(timeout, async {
                page.evaluate(NAVIGATION_RESULT_JS)
                    .await?
                    .into_value::<(String, u16)>()
                    .map_err(anyhow::Error::from)
            })
            .await
            .with_context(|| format!("browser status read timed out for {url}"))?
            .with_context(|| format!("failed to read browser status for {url}"))?;
            // Chrome shows its own page, such as chrome-error://, when a load fails.
            if !final_url.starts_with("http") {
                bail!("browser could not load {url}");
            }
            let html = tokio::time::timeout(timeout, page.content())
                .await
                .with_context(|| format!("browser HTML read timed out for {url}"))?
                .with_context(|| format!("failed to read browser HTML for {url}"))?;
            Ok(FetchedHtml {
                html,
                status_code: (status > 0).then_some(status),
                final_url,
            })
        }
        .await;

        // Always close the tab even if content read failed or timed out.
        let _ = tokio::time::timeout(Duration::from_secs(3), page.close()).await;
        fetched
    }

    async fn close(&self) {
        for slot in [&self.headless, &self.headful] {
            let mut guard = slot.lock().await;
            if let Some(browser) = guard.take().and_then(Arc::into_inner) {
                browser.close().await;
            }
        }
    }
}

/// Fast static HTTP HTML fetch with content-type and byte-size bounds.
pub async fn fetch_static_html(
    client: &reqwest::Client,
    url: &str,
    timeout_ms: u64,
) -> Result<FetchedHtml> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(anyhow!("only http(s) URLs are supported"));
    }
    let response = client
        .get(url)
        .timeout(Duration::from_millis(timeout_ms))
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .send()
        .await
        .with_context(|| format!("HTTP fetch failed for {url}"))?;

    let status = response.status();
    let final_url = response.url().to_string();
    if !status.is_success() {
        return Err(anyhow!("HTTP {} fetching {}", status.as_u16(), url));
    }

    if let Some(ct) = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let lowered = ct.to_ascii_lowercase();
        let allowed = lowered.contains("text/")
            || lowered.contains("html")
            || lowered.contains("xml")
            || lowered.contains("json");
        if !allowed {
            bail!("unsupported content-type '{ct}' for HTML fetch");
        }
    }

    if let Some(len) = response.content_length() {
        if len as usize > MAX_STATIC_HTML_BYTES {
            bail!("HTML response too large ({len} bytes)");
        }
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let data = chunk.with_context(|| format!("failed reading HTTP body for {url}"))?;
        if bytes.len() + data.len() > MAX_STATIC_HTML_BYTES {
            bail!("HTML response exceeded {MAX_STATIC_HTML_BYTES} bytes for {url}");
        }
        bytes.extend_from_slice(&data);
    }

    Ok(FetchedHtml {
        html: String::from_utf8_lossy(&bytes).into_owned(),
        status_code: Some(status.as_u16()),
        final_url,
    })
}

pub fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .pool_max_idle_per_host(12)
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build shared HTTP client")
}
