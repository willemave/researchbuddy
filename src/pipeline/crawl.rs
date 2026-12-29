//! Read one page: try each reader in cost order and store the first full text.

use std::fs;
use std::time::Instant;

use anyhow::{anyhow, Result};
use serde::Serialize;
use tracing::warn;

use crate::domain::UrlTask;
use crate::pipeline::review::RunCtx;
use crate::providers::browser::{fetch_static_html, should_retry_with_browser, FetchedHtml};
use crate::providers::challenge::text_challenge;
use crate::providers::media::{fetch_custom_content, CustomContent};
use crate::storage::url_to_filename;
use crate::text::{html_to_markdown, ExtractionStrategy};

const THIN_MARKDOWN_THRESHOLD_CHARS: usize = 300;
pub const PROVIDER_EXCERPT_LABEL: &str = "[Excerpt from search provider]";

/// How the stored text was obtained, in the order readers are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PageReader {
    /// Reddit, Hacker News, YouTube or PDF.
    Adapter,
    /// Full text that came with the search result.
    ProviderInline,
    StaticHttp,
    /// The search provider's URL-to-content API.
    ProviderContents,
    Browser,
    /// Only the search result's snippet. Not the page itself.
    SearchExcerpt,
}

pub(crate) struct PageRead {
    /// The reader and text length, or `None` when no reader got any text.
    pub(crate) page: Option<StoredPage>,
    pub(crate) failed_readers: Vec<String>,
    pub(crate) latency_ms: u64,
}

pub(crate) struct StoredPage {
    pub(crate) reader: PageReader,
    pub(crate) extraction: Option<&'static str>,
    pub(crate) chars: usize,
}

struct PageText {
    reader: PageReader,
    markdown: String,
    html: Option<String>,
    strategy: Option<ExtractionStrategy>,
}

impl PageText {
    fn new(reader: PageReader, markdown: String) -> Self {
        Self {
            reader,
            markdown,
            html: None,
            strategy: None,
        }
    }

    fn from_html(reader: PageReader, html: String, task: &UrlTask) -> Result<Self> {
        let extracted = html_to_markdown(&html, &task.url)?;
        Ok(Self {
            reader,
            markdown: extracted.markdown,
            html: Some(html),
            strategy: Some(extracted.strategy),
        })
    }

    fn is_thin(&self) -> bool {
        self.strategy == Some(ExtractionStrategy::Metadata)
            || self.markdown.chars().count() < THIN_MARKDOWN_THRESHOLD_CHARS
    }
}

/// Thin results so far, and why other readers failed.
#[derive(Default)]
struct Attempts {
    best_thin: Option<PageText>,
    failed: Vec<String>,
}

impl Attempts {
    /// Returns the page when it is full text. Keeps the longest thin one as a fallback.
    fn accept(&mut self, name: &str, attempt: Result<PageText>) -> Option<PageText> {
        match attempt {
            Ok(page) if !page.is_thin() => return Some(page),
            Ok(page) => {
                self.failed.push(format!("{name}: little text"));
                let longer = self
                    .best_thin
                    .as_ref()
                    .is_none_or(|best| page.markdown.len() > best.markdown.len());
                if longer {
                    self.best_thin = Some(page);
                }
            }
            Err(err) => self.failed.push(format!("{name}: {err:#}")),
        }
        None
    }
}

pub(crate) async fn read_page(ctx: &RunCtx<'_>, task: &UrlTask) -> PageRead {
    let started = Instant::now();
    let mut attempts = Attempts::default();

    let mut page = None;
    if let Some(custom) = read_with_adapter(ctx, task).await {
        page = Some(custom);
    } else if let Some(inline) = read_provider_inline(task, &mut attempts) {
        page = Some(inline);
    } else if let Some(fetched) = read_from_web(ctx, task, &mut attempts).await {
        page = Some(fetched);
    }
    let page = page
        .or(attempts.best_thin.take())
        .or_else(|| read_excerpt(task, &mut attempts));

    let stored = match page {
        Some(page) => store_page(ctx, task, &page)
            .map(|()| StoredPage {
                reader: page.reader,
                extraction: page.strategy.map(|s| s.as_str()),
                chars: page.markdown.chars().count(),
            })
            .map_err(|err| attempts.failed.push(format!("save: {err:#}")))
            .ok(),
        None => None,
    };
    if stored.is_none() {
        let reason = if attempts.failed.is_empty() {
            "fetch returned no usable content".to_string()
        } else {
            attempts.failed.join("; ")
        };
        warn!("Failed url: {} ({reason})", task.url);
        if let Err(err) = ctx
            .deps
            .storage
            .mark_url_failed(ctx.run_id, &task.url, &reason)
        {
            warn!("could not record the failure of {}: {err:#}", task.url);
        }
    }
    ctx.deps.reporter.on_url_done(stored.is_some());

    PageRead {
        page: stored,
        failed_readers: attempts.failed,
        latency_ms: started.elapsed().as_millis() as u64,
    }
}

async fn read_with_adapter(ctx: &RunCtx<'_>, task: &UrlTask) -> Option<PageText> {
    let CustomContent {
        html,
        markdown,
        source,
        usage,
        model_name,
    } = fetch_custom_content(
        &task.url,
        &ctx.deps.http_client,
        &ctx.deps.settings,
        ctx.deps.llm.as_ref(),
        &ctx.run_paths.videos,
        &ctx.run_paths.transcripts,
        &ctx.run_paths.pdf,
    )
    .await?;
    ctx.usage.add_source(source, 1);
    if let Some(usage) = usage {
        ctx.usage.add_llm(&usage, model_name.as_deref());
    }
    Some(PageText {
        html: Some(html),
        ..PageText::new(PageReader::Adapter, markdown)
    })
}

/// Provider text is used even when short: the provider already read the page.
fn read_provider_inline(task: &UrlTask, attempts: &mut Attempts) -> Option<PageText> {
    let non_empty = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    };
    let html = non_empty(&task.provider_html);
    let page = if let Some(markdown) = non_empty(&task.provider_markdown) {
        PageText {
            html,
            ..PageText::new(PageReader::ProviderInline, markdown)
        }
    } else {
        PageText::from_html(PageReader::ProviderInline, html?, task).ok()?
    };
    if let Some(marker) = text_challenge(&page.markdown) {
        attempts
            .failed
            .push(format!("search result text: bot check (\"{marker}\")"));
        return None;
    }
    Some(page)
}

/// Static HTTP, then the provider's content API, then Chromium.
async fn read_from_web(
    ctx: &RunCtx<'_>,
    task: &UrlTask,
    attempts: &mut Attempts,
) -> Option<PageText> {
    let fetched = read_static(ctx, task).await;
    if let Some(page) = attempts.accept("http", fetched) {
        return Some(page);
    }
    let provider = &ctx.deps.search_provider;
    if provider.returns_page_text() {
        let contents = read_provider_contents(ctx, task).await;
        if let Some(page) = attempts.accept(provider.name(), contents) {
            return Some(page);
        }
    }
    let rendered = read_with_browser(ctx, task).await;
    attempts.accept("browser", rendered)
}

async fn read_static(ctx: &RunCtx<'_>, task: &UrlTask) -> Result<PageText> {
    let timeout_ms = ctx.request.navigation_timeout_ms;
    let html = fetch_static_html(&ctx.deps.http_client, &task.url, timeout_ms)
        .await?
        .into_page_html()?;
    PageText::from_html(PageReader::StaticHttp, html, task)
}

async fn read_provider_contents(ctx: &RunCtx<'_>, task: &UrlTask) -> Result<PageText> {
    let _permit = ctx.deps.search_limiter.acquire().await;
    let provider = &ctx.deps.search_provider;
    let content = provider.fetch_url_content(&task.url).await?;
    ctx.usage.add_content_fetch(provider.name(), &content.usage);
    let markdown = content
        .markdown
        .ok_or_else(|| anyhow!("no text for this page"))?;
    if let Some(marker) = text_challenge(&markdown) {
        return Err(anyhow!("bot check (\"{marker}\")"));
    }
    Ok(PageText::new(PageReader::ProviderContents, markdown))
}

async fn read_with_browser(ctx: &RunCtx<'_>, task: &UrlTask) -> Result<PageText> {
    let timeout_ms = ctx.request.navigation_timeout_ms;
    let open_page = async |headful| {
        let fetched = ctx.deps.browser.fetch_html(&task.url, timeout_ms, headful);
        fetched.await.and_then(FetchedHtml::into_page_html)
    };
    // Some sites block hidden browsers only, by status or with a bot check. A visible window is
    // tried once. If the site still asks for a check, the read fails.
    let html = match open_page(false).await {
        Err(err) if ctx.request.headful && should_retry_with_browser(&err.to_string()) => {
            open_page(true).await?
        }
        other => other?,
    };
    PageText::from_html(PageReader::Browser, html, task)
}

fn read_excerpt(task: &UrlTask, attempts: &mut Attempts) -> Option<PageText> {
    let excerpt = task.provider_snippet.as_deref()?.trim();
    if excerpt.is_empty() || !excerpt.chars().any(char::is_alphanumeric) {
        return None;
    }
    if let Some(marker) = text_challenge(excerpt) {
        attempts
            .failed
            .push(format!("search excerpt: bot check (\"{marker}\")"));
        return None;
    }
    Some(PageText::new(
        PageReader::SearchExcerpt,
        format!("{PROVIDER_EXCERPT_LABEL}\n\n{excerpt}"),
    ))
}

fn store_page(ctx: &RunCtx<'_>, task: &UrlTask, page: &PageText) -> Result<()> {
    let title = task.title.as_deref();
    let html_path = match &page.html {
        Some(html) => {
            let path = ctx
                .run_paths
                .html
                .join(url_to_filename(&task.url, ".html", title));
            fs::write(&path, html)?;
            Some(path)
        }
        None => None,
    };
    let md_path = ctx
        .run_paths
        .markdown
        .join(url_to_filename(&task.url, ".md", title));
    fs::write(&md_path, &page.markdown)?;
    // The text is on disk, so a failed status update does not lose the page.
    if let Err(err) =
        ctx.deps
            .storage
            .mark_url_fetched(ctx.run_id, &task.url, html_path.as_deref(), &md_path)
    {
        warn!("could not record the fetch of {}: {err:#}", task.url);
    }
    match page.reader {
        // Counted with its own source name when the adapter ran.
        PageReader::Adapter => {}
        PageReader::ProviderInline => {
            let provider = task.provider_name.as_deref().unwrap_or("search");
            ctx.usage.add_source(provider, 1);
        }
        PageReader::ProviderContents => {
            ctx.usage.add_source(ctx.deps.search_provider.name(), 1);
        }
        PageReader::StaticHttp | PageReader::Browser | PageReader::SearchExcerpt => {
            ctx.usage.add_source("web", 1);
        }
    }
    Ok(())
}
