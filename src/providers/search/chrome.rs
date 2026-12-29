//! Google search in a visible Chrome window, for people without a search API key.
//!
//! It never solves or disguises anything: when Google asks for a human check, searching waits for
//! the user, and stops for the rest of the run if nobody clears it.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chromiumoxide::Page;
use scraper::{ElementRef, Html, Selector};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use url::Url;

use super::{SearchHit, SearchPage, SearchUsage};
use crate::providers::browser::{launch_browser, BrowserHandle, FetchedHtml, WindowMode};
use crate::providers::challenge::{html_challenge_doc, visible_text};
use crate::retrieval::canonical_url;

const GOOGLE: &str = "https://www.google.com";
const RESULTS_TIMEOUT: Duration = Duration::from_secs(12);
const HUMAN_CHECK_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const NO_RESULTS_NOTICES: &[&str] = &["did not match any documents", "no results found for"];

pub const ACCURACY_NOTE: &str = "> **Browser-mode report.** Searches ran in Google Chrome instead of a search API, so this report is less accurate: it used fewer searches, and pages that could not be opened directly had no provider text to fall back on. For better results, set up an API key with `researchbuddy setup`.";

/// The one browser tab that searches run in.
#[async_trait]
pub trait SearchWindow: Send + Sync {
    /// An error means that the window cannot be used any more.
    async fn open(&self, url: &str) -> Result<()>;
    async fn current(&self) -> Result<FetchedHtml>;
    async fn bring_to_front(&self) -> Result<()>;
    async fn close(&self);
}

/// What the tab shows now.
enum Screen {
    Results(Vec<SearchHit>),
    NeedsHuman,
    /// Still loading, or a page this parser does not know.
    Unrecognized,
    Unreadable,
}

pub struct ChromeSearch {
    window: Arc<dyn SearchWindow>,
    /// Why no later search in the run is sent.
    stopped: OnceLock<String>,
    /// Why the first failed search failed.
    first_failure: OnceLock<String>,
    human_check_timeout: Duration,
}

impl ChromeSearch {
    pub fn new(window: Arc<dyn SearchWindow>) -> Self {
        Self {
            window,
            stopped: OnceLock::new(),
            first_failure: OnceLock::new(),
            human_check_timeout: HUMAN_CHECK_TIMEOUT,
        }
    }

    /// A shorter wait, for tests.
    pub fn with_human_check_timeout(mut self, timeout: Duration) -> Self {
        self.human_check_timeout = timeout;
        self
    }

    pub fn with_profile(profile_dir: PathBuf) -> Self {
        Self::new(Arc::new(ChromeWindow {
            profile_dir,
            tab: Mutex::new(None),
        }))
    }

    /// Notes for the top of the report.
    pub fn report_notes(&self) -> Vec<String> {
        let partial = self.first_failure.get().map(|reason| {
            format!("> **Partial run.** Some web searches failed or did not run: {reason}. This report uses only what the other searches and sources found.")
        });
        partial
            .into_iter()
            .chain([ACCURACY_NOTE.to_string()])
            .collect()
    }

    pub async fn close(&self) {
        self.window.close().await;
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<SearchPage> {
        if let Some(reason) = self.stopped.get() {
            bail!("search stopped: {reason}");
        }
        let result = self.run_search(query, limit).await;
        if let Err(err) = &result {
            self.first_failure.get_or_init(|| err.to_string());
        }
        result
    }

    /// Fail this search and every later one in the run.
    fn stop(&self, reason: String) -> anyhow::Error {
        anyhow!("{}", self.stopped.get_or_init(|| reason))
    }

    async fn run_search(&self, query: &str, limit: usize) -> Result<SearchPage> {
        let url =
            Url::parse_with_params(&format!("{GOOGLE}/search"), [("q", query), ("hl", "en")])?;
        if let Err(err) = self.window.open(url.as_str()).await {
            warn!("the search window failed: {err:#}");
            return Err(self.stop(err.to_string()));
        }

        let results_deadline = Instant::now() + RESULTS_TIMEOUT;
        let mut human_deadline: Option<Instant> = None;
        let mut logged_cleared = false;
        loop {
            let active_deadline = human_deadline.unwrap_or(results_deadline);
            if Instant::now() >= active_deadline {
                break;
            }
            let screen = match self.window.current().await {
                Ok(page) => read_screen(&page),
                // The tab cannot be read while it moves to another page.
                Err(err) => {
                    debug!("could not read the search window: {err:#}");
                    Screen::Unreadable
                }
            };
            if Instant::now() >= active_deadline {
                break;
            }
            match screen {
                Screen::Results(mut hits) => {
                    hits.truncate(limit);
                    return Ok(result_page(query, limit, hits));
                }
                Screen::NeedsHuman if human_deadline.is_none() => {
                    human_deadline = Some(Instant::now() + self.human_check_timeout);
                    warn!("Google is asking for a human check. Please clear it in the Chrome window within 3 minutes. Searches are paused.");
                    if let Err(err) = self.window.bring_to_front().await {
                        warn!("could not bring the Chrome window forward: {err:#}");
                    }
                }
                // After the check, Google still has to load the results; keep the original human
                // deadline intact so blank or alternating screens cannot extend or bypass it.
                Screen::Unrecognized if human_deadline.is_some() && !logged_cleared => {
                    logged_cleared = true;
                    info!("Human check cleared, waiting for results");
                }
                Screen::NeedsHuman | Screen::Unrecognized | Screen::Unreadable => {}
            }
            let active_deadline = human_deadline.unwrap_or(results_deadline);
            if Instant::now() >= active_deadline {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        if human_deadline.is_some() {
            return Err(self.stop("Google's human check was not cleared within 3 minutes".into()));
        }
        bail!("no result links found on Google's page, and no \"no results\" notice: its layout may have changed")
    }
}

fn result_page(query: &str, limit: usize, hits: Vec<SearchHit>) -> SearchPage {
    SearchPage {
        provider: "chrome".into(),
        query: query.into(),
        usage: SearchUsage {
            requested_results: limit,
            returned_results: hits.len(),
            reported_usd: Some(0.0),
            ..Default::default()
        },
        hits,
    }
}

fn is_google_web_search_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let site = host.strip_prefix("www.").unwrap_or(host);
    let is_google_web = matches!(
        site.strip_prefix("google.").map(|c| c.split_once('.')),
        Some(None | Some(("co" | "com", _)))
    );
    matches!(url.scheme(), "http" | "https") && is_google_web && url.path() == "/search"
}

fn read_screen(page: &FetchedHtml) -> Screen {
    let url = Url::parse(&page.final_url).ok();
    let is_check = url.as_ref().is_some_and(|url| {
        url.path().starts_with("/sorry") || url.host_str() == Some("consent.google.com")
    });
    if is_check {
        return Screen::NeedsHuman;
    }
    let document = Html::parse_document(&page.html);
    let visible = visible_text(&document);
    if html_challenge_doc(&document, &visible).is_some() {
        return Screen::NeedsHuman;
    }
    if !url.as_ref().is_some_and(is_google_web_search_url) {
        return Screen::Unrecognized;
    }
    let hits = organic_results(&document);
    let text = visible.to_lowercase();
    if hits.is_empty() && !NO_RESULTS_NOTICES.iter().any(|n| text.contains(n)) {
        return Screen::Unrecognized;
    }
    Screen::Results(hits)
}

/// Links that wrap a heading, in page order. Google's class names change often, but a result has
/// always been a linked heading.
fn organic_results(document: &Html) -> Vec<SearchHit> {
    let link = Selector::parse("a[href]").expect("valid selector");
    let heading = Selector::parse("h3, [role='heading']").expect("valid selector");
    let mut seen = std::collections::HashSet::new();
    let mut hits = Vec::new();
    for anchor in document.select(&link) {
        let Some(title) = anchor.select(&heading).next().map(text_of) else {
            continue;
        };
        let target = anchor.value().attr("href").and_then(result_url);
        let Some(url) = target.filter(|_| !title.is_empty() && !is_ad(anchor)) else {
            continue;
        };
        if !canonical_url(&url).is_some_and(|key| seen.insert(key)) {
            continue;
        }
        hits.push(SearchHit {
            rank: Some(hits.len() + 1),
            snippet: snippet_for(anchor, &link, &heading),
            title: Some(title),
            url,
            ..Default::default()
        });
    }
    hits
}

/// Google's search services in any country, but not its publishing sites such as
/// `cloud.google.com`, and not `google.github.io`.
fn is_google_search_host(host: &str) -> bool {
    const SERVICES: &[&str] = &[
        "www",
        "maps",
        "news",
        "scholar",
        "translate",
        "accounts",
        "support",
        "policies",
    ];
    let site = match host.split_once('.') {
        Some((service, rest)) if SERVICES.contains(&service) => rest,
        _ => host,
    };
    let country = site.strip_prefix("google.").map(|c| c.split_once('.'));
    // google.com, google.de, google.co.uk and google.com.br.
    matches!(country, Some(None | Some(("co" | "com", _))))
        || host.ends_with("googleusercontent.com")
        || host.ends_with("googleadservices.com")
}

/// The page a result points to, or `None` for links into Google's search services.
fn result_url(href: &str) -> Option<String> {
    let url = Url::parse(GOOGLE).ok()?.join(href).ok()?;
    let is_google = |url: &Url| url.host_str().is_none_or(is_google_search_host);
    let target = if is_google(&url) && url.path() == "/url" {
        let (_, target) = url
            .query_pairs()
            .find(|(key, _)| key == "q" || key == "url")?;
        Url::parse(&target).ok()?
    } else {
        url
    };
    (matches!(target.scheme(), "http" | "https") && !is_google(&target)).then(|| target.into())
}

fn is_ad(anchor: ElementRef<'_>) -> bool {
    anchor
        .ancestors()
        .filter_map(ElementRef::wrap)
        .chain([anchor])
        .any(|el| {
            let el = el.value();
            matches!(el.id(), Some("tads" | "tadsb" | "bottomads"))
                || el.attr("data-text-ad").is_some()
                || matches!(el.attr("aria-label"), Some("Ads" | "Sponsored"))
        })
}

fn is_snippet_boundary(el: ElementRef<'_>) -> bool {
    let value = el.value();
    matches!(value.name(), "body" | "html" | "main")
        || matches!(value.id(), Some("search" | "rso" | "main" | "center_col"))
}

/// Text beside the link, from the largest block that holds no other result.
fn snippet_for(anchor: ElementRef<'_>, link: &Selector, heading: &Selector) -> Option<String> {
    const MAX_CHARS: usize = 500;
    let block = anchor
        .ancestors()
        .filter_map(ElementRef::wrap)
        .take_while(|block| {
            if is_snippet_boundary(*block) {
                return false;
            }
            let results = block
                .select(link)
                .filter(|a| a.select(heading).next().is_some());
            results.count() == 1
        })
        .last()?;
    let all = text_of(block);
    let rest = all.replacen(&text_of(anchor), "", 1);
    let snippet: String = rest.trim().chars().take(MAX_CHARS).collect();
    (!snippet.is_empty()).then_some(snippet)
}

fn text_of(element: ElementRef<'_>) -> String {
    let mut words = Vec::new();
    for node in element.descendants() {
        let Some(text) = node.value().as_text() else {
            continue;
        };
        let hidden = node.ancestors().any(|ancestor| {
            ancestor.value().as_element().is_some_and(|el| {
                matches!(
                    el.name(),
                    "script" | "style" | "noscript" | "template" | "svg"
                )
            })
        });
        if !hidden {
            words.extend(text.split_whitespace());
        }
    }
    words.join(" ")
}

struct ChromeWindow {
    profile_dir: PathBuf,
    tab: Mutex<Option<(BrowserHandle, Page)>>,
}

impl ChromeWindow {
    /// Load the address in the open tab, or in a new one when `tab` has none that works.
    async fn load(&self, tab: &mut Option<(BrowserHandle, Page)>, url: &str) -> Result<()> {
        if tab.as_ref().is_none_or(|(browser, _)| !browser.is_alive()) {
            std::fs::create_dir_all(&self.profile_dir)
                .with_context(|| format!("could not create {}", self.profile_dir.display()))?;
            let browser = launch_browser(WindowMode::Profile(&self.profile_dir))
                .await
                .context("Chrome did not start with ResearchBuddy's profile. Another run or a leftover Chrome window may be using it")?;
            let page = browser.new_page("about:blank").await?;
            *tab = Some((browser, page));
        }
        let (_, page) = tab.as_ref().expect("the tab was just opened");
        tokio::time::timeout(Duration::from_secs(30), page.goto(url))
            .await
            .context("Google did not load within 30 seconds")?
            .context("Chrome could not open Google")?;
        Ok(())
    }

    /// The open tab, or an error before the first `open`.
    async fn page(&self) -> Result<Page> {
        let tab = self.tab.lock().await;
        let page = tab.as_ref().map(|(_, page)| page.clone());
        page.ok_or_else(|| anyhow!("the search window is not open"))
    }
}

#[async_trait]
impl SearchWindow for ChromeWindow {
    async fn open(&self, url: &str) -> Result<()> {
        let mut tab = self.tab.lock().await;
        let was_open = tab.is_some();
        match self.load(&mut tab, url).await {
            // Chrome keeps running when the user closes the tab, so start over once.
            Err(err) if was_open => {
                info!("Reopening the search window: {err:#}");
                if let Some((browser, _)) = tab.take() {
                    browser.close().await;
                }
                self.load(&mut tab, url).await
            }
            result => result,
        }
    }

    async fn current(&self) -> Result<FetchedHtml> {
        let page = self.page().await?;
        Ok(FetchedHtml {
            final_url: page.url().await?.unwrap_or_default(),
            html: page.content().await?,
            status_code: None,
        })
    }

    async fn bring_to_front(&self) -> Result<()> {
        self.page().await?.bring_to_front().await?;
        Ok(())
    }

    async fn close(&self) {
        if let Some((browser, _)) = self.tab.lock().await.take() {
            browser.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};

    const RESULTS: &str = r##"<html><body>
      <div id="tads"><a href="https://ad.test/"><h3>Buy now</h3></a></div>
      <div id="search">
        <div class="x1"><a href="/url?q=https://a.test/page%3Fid%3D1&amp;sa=U"><h3>First result</h3></a><div>Measured 42 dB.</div></div>
        <div class="x1"><a href="https://b.test/"><div role="heading">Second result</div></a><span>Owners agree.</span></div>
        <div class="x1"><a href="https://b.test/#top"><h3>Second result again</h3></a></div>
        <div><a href="https://maps.google.com/x"><h3>Map</h3></a></div>
        <div><a href="https://support.google.co.uk/x"><h3>Help</h3></a></div>
        <div><a href="https://cloud.google.com/run"><h3>Google's own docs</h3></a></div>
        <div><a href="https://google.github.io/styleguide"><h3>Style guide</h3></a></div>
        <a href="https://c.test/">A link without a heading</a>
      </div></body></html>"##;
    const CHECK: &str = "<html><body>Please show you're not a robot</body></html>";

    /// Shows each screen once, then keeps showing the last one.
    struct FakeWindow {
        screens: std::sync::Mutex<VecDeque<(&'static str, &'static str)>>,
        opened: std::sync::Mutex<Vec<String>>,
        brought_forward: AtomicBool,
    }

    #[async_trait]
    impl SearchWindow for FakeWindow {
        async fn open(&self, url: &str) -> Result<()> {
            self.opened.lock().unwrap().push(url.to_string());
            anyhow::ensure!(!self.screens.lock().unwrap().is_empty(), "profile in use");
            Ok(())
        }
        async fn current(&self) -> Result<FetchedHtml> {
            let mut screens = self.screens.lock().unwrap();
            let (path, html) = screens[0];
            if screens.len() > 1 {
                screens.pop_front();
            }
            Ok(FetchedHtml {
                html: html.into(),
                status_code: None,
                final_url: format!("{GOOGLE}{path}"),
            })
        }
        async fn bring_to_front(&self) -> Result<()> {
            self.brought_forward.store(true, Ordering::Relaxed);
            Ok(())
        }
        async fn close(&self) {}
    }

    fn chrome(screens: &[(&'static str, &'static str)]) -> (ChromeSearch, Arc<FakeWindow>) {
        let window = Arc::new(FakeWindow {
            screens: std::sync::Mutex::new(screens.iter().copied().collect()),
            opened: std::sync::Mutex::default(),
            brought_forward: AtomicBool::new(false),
        });
        (ChromeSearch::new(window.clone()), window)
    }

    #[tokio::test(start_paused = true)]
    async fn reads_organic_links_in_page_order() {
        let (chrome, window) = chrome(&[("/search", "<html></html>"), ("/search", RESULTS)]);
        let page = chrome.search("quiet dishwasher", 10).await.unwrap();
        let found: Vec<_> = page
            .hits
            .iter()
            .map(|h| {
                (
                    h.url.as_str(),
                    h.title.as_deref().unwrap(),
                    h.snippet.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                (
                    "https://a.test/page?id=1",
                    "First result",
                    Some("Measured 42 dB.")
                ),
                ("https://b.test/", "Second result", Some("Owners agree.")),
                ("https://cloud.google.com/run", "Google's own docs", None),
                ("https://google.github.io/styleguide", "Style guide", None),
            ]
        );
        assert_eq!(
            window.opened.lock().unwrap()[0],
            "https://www.google.com/search?q=quiet+dishwasher&hl=en"
        );
        assert_eq!(chrome.report_notes(), [ACCURACY_NOTE]);
    }

    #[tokio::test(start_paused = true)]
    async fn tells_no_results_from_an_unknown_layout() {
        let none = "<html><body>Your search - zxqv - did not match any documents.</body></html>";
        let (chrome_none, _) = chrome(&[("/search", none)]);
        assert!(chrome_none
            .search("zxqv", 10)
            .await
            .unwrap()
            .hits
            .is_empty());

        let changed = "<html><body><a href='https://a.test/'>No headings here</a></body></html>";
        let (chrome_changed, _) = chrome(&[("/search", changed)]);
        let err = chrome_changed.search("q", 10).await.unwrap_err();
        assert!(err.to_string().contains("layout"), "{err}");
        assert!(chrome_changed.report_notes()[0].contains("layout"));
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_the_user_to_clear_a_human_check() {
        let mut screens = vec![("/sorry/index", CHECK); 100];
        screens.extend([("/search", "<html></html>"), ("/search", RESULTS)]);
        let (chrome, window) = chrome(&screens);
        assert_eq!(chrome.search("q", 10).await.unwrap().hits.len(), 4);
        assert!(window.brought_forward.load(Ordering::Relaxed));
        assert_eq!(chrome.report_notes(), [ACCURACY_NOTE]);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_searching_when_nobody_clears_the_check() {
        let (chrome, window) = chrome(&[("/sorry/index", CHECK)]);
        let started = Instant::now();
        assert!(chrome.search("one", 10).await.is_err());
        assert_eq!(started.elapsed().as_secs(), HUMAN_CHECK_TIMEOUT.as_secs());
        assert!(chrome.search("two", 10).await.is_err());
        assert_eq!(window.opened.lock().unwrap().len(), 1);
        let notes = chrome.report_notes();
        assert!(notes[0].contains("human check"), "{notes:?}");
        assert_eq!(notes[1], ACCURACY_NOTE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_that_cannot_open_ends_searching_and_is_reported() {
        let (chrome, window) = chrome(&[]);
        assert!(chrome.search("one", 10).await.is_err());
        assert!(chrome.search("two", 10).await.is_err());
        assert_eq!(window.opened.lock().unwrap().len(), 1);
        assert!(chrome.report_notes()[0].contains("profile in use"));
    }

    #[tokio::test(start_paused = true)]
    async fn alternating_check_and_blank_screens_never_extend_or_bypass_human_deadline() {
        let mut screens = Vec::new();
        for _ in 0..250 {
            screens.push(("/sorry/index", CHECK));
            screens.push(("/search", "<html></html>"));
        }
        let (chrome, window) = chrome(&screens);
        let started = Instant::now();
        let err = chrome.search("one", 10).await.unwrap_err();
        assert!(err.to_string().contains("human check"), "{err}");
        assert_eq!(started.elapsed().as_secs(), HUMAN_CHECK_TIMEOUT.as_secs());
        // The stop latch must block any subsequent query from opening a tab.
        assert!(chrome.search("two", 10).await.is_err());
        assert_eq!(window.opened.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn blank_screen_after_human_check_still_stops_searching_on_timeout() {
        let (chrome, window) = chrome(&[("/sorry/index", CHECK), ("/search", "<html></html>")]);
        let started = Instant::now();
        let err = chrome.search("one", 10).await.unwrap_err();
        assert!(err.to_string().contains("human check"), "{err}");
        assert_eq!(started.elapsed().as_secs(), HUMAN_CHECK_TIMEOUT.as_secs());
        assert!(chrome.search("two", 10).await.is_err());
        assert_eq!(window.opened.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_page_with_linked_headings_is_not_accepted_as_google_results() {
        struct UnrelatedWindow;
        #[async_trait]
        impl SearchWindow for UnrelatedWindow {
            async fn open(&self, _url: &str) -> Result<()> {
                Ok(())
            }
            async fn current(&self) -> Result<FetchedHtml> {
                Ok(FetchedHtml {
                    html: RESULTS.into(),
                    status_code: Some(200),
                    final_url: "https://example.com/news".into(),
                })
            }
            async fn bring_to_front(&self) -> Result<()> {
                Ok(())
            }
            async fn close(&self) {}
        }
        let chrome = ChromeSearch::new(Arc::new(UnrelatedWindow));
        let err = chrome.search("q", 10).await.unwrap_err();
        assert!(err.to_string().contains("layout"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn results_returned_after_deadline_expiry_are_rejected() {
        struct SlowWindow;
        #[async_trait]
        impl SearchWindow for SlowWindow {
            async fn open(&self, _url: &str) -> Result<()> {
                Ok(())
            }
            async fn current(&self) -> Result<FetchedHtml> {
                tokio::time::sleep(RESULTS_TIMEOUT + Duration::from_secs(1)).await;
                Ok(FetchedHtml {
                    html: RESULTS.into(),
                    status_code: Some(200),
                    final_url: format!("{GOOGLE}/search?q=q"),
                })
            }
            async fn bring_to_front(&self) -> Result<()> {
                Ok(())
            }
            async fn close(&self) {}
        }
        let chrome = ChromeSearch::new(Arc::new(SlowWindow));
        assert!(chrome.search("q", 10).await.is_err());
    }

    #[test]
    fn single_result_page_snippet_does_not_leak_script_or_body_text() {
        let html = r#"<html><body><script>window.secret = 1;</script><div id="rso"><div class="g"><a href="https://a.test/"><h3>Only result</h3></a><p>Clean snippet.</p></div></div><footer>Footer</footer></body></html>"#;
        let doc = Html::parse_document(html);
        let hits = organic_results(&doc);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet.as_deref(), Some("Clean snippet."));

        let bare = r#"<html><body><script>window.secret = 1;</script><a href="https://a.test/"><h3>Bare</h3></a></body></html>"#;
        let bare_hits = organic_results(&Html::parse_document(bare));
        assert_eq!(bare_hits.len(), 1);
        assert_eq!(bare_hits[0].snippet, None);
    }
}
