//! Search APIs used by the research lanes. Each provider shares its HTTP connection pool.
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Settings;
use crate::domain::SearchProviderName;

mod chrome;
mod limiter;

pub use chrome::{ChromeSearch, SearchWindow, ACCURACY_NOTE};
pub use limiter::*;

/// One search per 8 seconds, about the pace of a person reading result pages.
const CHROME_MAX_QPS: f64 = 1.0 / 8.0;

const TAVILY_USD_PER_CREDIT: f64 = 0.008;

#[derive(Clone)]
pub enum SearchBackend {
    Exa {
        search_type: String,
        user_location: String,
        highlight_characters: Option<usize>,
    },
    Tavily {
        depth: String,
        topic: String,
        auto_parameters: bool,
        max_results: usize,
    },
    Firecrawl {
        country: String,
        location: Option<String>,
    },
}

/// A search API with a key.
#[derive(Clone)]
pub struct ApiSearch {
    client: Client,
    backend: SearchBackend,
    api_key: String,
    base_url: String,
}

/// Where web searches run.
#[derive(Clone)]
pub enum SearchProvider {
    Api(ApiSearch),
    /// Google in a visible Chrome window.
    Chrome(Arc<ChromeSearch>),
}

/// One call to a keyless or native search (Reddit, Hacker News). A page may have no hits.
#[derive(Debug)]
pub struct SearchAttempt {
    pub provider: &'static str,
    pub query: String,
    pub result: Result<SearchPage>,
    pub latency_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchHit {
    /// Original 1-based provider position when known.
    #[serde(default)]
    pub rank: Option<usize>,
    pub url: String,
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    pub published_date: Option<String>,
    pub snippet: Option<String>,
    pub markdown: Option<String>,
    pub html: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchUsage {
    pub requested_results: usize,
    pub returned_results: usize,
    pub reported_usd: Option<f64>,
    pub reported_credits: Option<f64>,
    pub estimated_usd: Option<f64>,
    pub estimated_credits: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchPage {
    pub provider: String,
    pub query: String,
    pub hits: Vec<SearchHit>,
    pub usage: SearchUsage,
}

/// Text of one page read through the provider. `markdown` is `None` when it had none.
#[derive(Clone, Debug)]
pub struct UrlContent {
    pub markdown: Option<String>,
    pub usage: SearchUsage,
}

impl SearchBackend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Exa { .. } => "exa",
            Self::Tavily { .. } => "tavily",
            Self::Firecrawl { .. } => "firecrawl",
        }
    }

    fn base_url(&self) -> &'static str {
        match self {
            Self::Exa { .. } => "https://api.exa.ai",
            Self::Tavily { .. } => "https://api.tavily.com",
            Self::Firecrawl { .. } => "https://api.firecrawl.dev/v2",
        }
    }

    fn content_request(&self, url: &str) -> (&'static str, Value) {
        match self {
            Self::Exa { .. } => ("/contents", json!({"urls":[url],"text":true})),
            Self::Tavily { .. } => (
                "/extract",
                json!({"urls":[url],"format":"markdown","include_usage":true}),
            ),
            Self::Firecrawl { .. } => (
                "/scrape",
                json!({"url":url,"formats":["markdown"],"onlyMainContent":true}),
            ),
        }
    }

    fn parse_content(&self, data: &Value) -> UrlContent {
        let mut usage = SearchUsage {
            requested_results: 1,
            ..Default::default()
        };
        let text = match self {
            Self::Exa { .. } => {
                usage.reported_usd = data.pointer("/costDollars/total").and_then(Value::as_f64);
                data.pointer("/results/0/text")
            }
            Self::Tavily { .. } => {
                usage.reported_credits = data.pointer("/usage/credits").and_then(Value::as_f64);
                data.pointer("/results/0/raw_content")
            }
            Self::Firecrawl { .. } => {
                let page_status = data
                    .pointer("/data/metadata/statusCode")
                    .and_then(Value::as_u64);
                if page_status.is_some_and(|code| code >= 400) {
                    None
                } else {
                    data.pointer("/data/markdown")
                }
            }
        };
        let markdown = text
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        usage.returned_results = usize::from(markdown.is_some());
        // List prices: Exa $1 per 1,000 pages; Tavily 1 credit per 5 pages; Firecrawl 1 credit.
        if markdown.is_some() {
            match self {
                Self::Exa { .. } if usage.reported_usd.is_none() => {
                    usage.estimated_usd = Some(0.001)
                }
                Self::Tavily { .. } if usage.reported_credits.is_none() => {
                    usage.estimated_credits = Some(0.2)
                }
                Self::Firecrawl { .. } => usage.estimated_credits = Some(1.0),
                _ => {}
            }
        }
        if matches!(self, Self::Tavily { .. }) {
            usage.estimated_usd = usage
                .reported_credits
                .or(usage.estimated_credits)
                .map(|credits| credits * TAVILY_USD_PER_CREDIT);
        }
        UrlContent { markdown, usage }
    }

    fn payload(&self, query: &str, limit: usize, category: Option<&str>) -> (usize, Value) {
        let limit = limit.min(100);
        match self {
            Self::Exa {
                search_type,
                user_location,
                highlight_characters,
            } => {
                let contents = match highlight_characters {
                    Some(n) => json!({"highlights":{"maxCharacters":n}}),
                    None => json!({"text":true}),
                };
                let mut body = json!({"query":query,"numResults":limit,"userLocation":user_location,"type":search_type,"contents":contents});
                if let Some(cat) = category.map(str::trim).filter(|s| !s.is_empty()) {
                    body["category"] = json!(cat);
                }
                (limit, body)
            }
            Self::Tavily {
                depth,
                topic,
                auto_parameters,
                max_results,
            } => {
                let limit = limit.min(*max_results).min(20);
                (
                    limit,
                    json!({"query":query,"max_results":limit,"search_depth":depth,"topic":topic,
                    "auto_parameters":auto_parameters,"include_raw_content":true,"include_usage":true}),
                )
            }
            Self::Firecrawl { country, location } => {
                let mut body = json!({"query":query,"limit":limit,"country":country,"sources":["web"],"scrapeOptions":{"formats":["markdown"]}});
                if let Some(location) = location {
                    body["location"] = json!(location);
                }
                (limit, body)
            }
        }
    }

    fn parse(&self, query: &str, requested: usize, data: &Value) -> Result<SearchPage> {
        let mut usage = SearchUsage {
            requested_results: requested,
            ..Default::default()
        };
        let empty_web = json!([]);
        let items = match self {
            Self::Exa { search_type, .. } => {
                usage.reported_usd = data.pointer("/costDollars/total").and_then(Value::as_f64);
                if usage.reported_usd.is_none() {
                    let base = match search_type.as_str() {
                        "lite" | "instant" => Some(0.004),
                        "auto" | "fast" => Some(0.007),
                        "deep" | "deep-lite" => Some(0.012),
                        "deep-reasoning" => Some(0.015),
                        _ => None,
                    };
                    usage.estimated_usd =
                        base.map(|cost| cost + requested.saturating_sub(10) as f64 * 0.001);
                }
                data.get("results")
            }
            Self::Tavily { depth, .. } => {
                usage.reported_credits = data.pointer("/usage/credits").and_then(Value::as_f64);
                if usage.reported_credits.is_none() {
                    usage.estimated_credits = match depth.as_str() {
                        "advanced" => Some(2.0),
                        "basic" | "fast" | "ultra-fast" => Some(1.0),
                        _ => None,
                    };
                }
                usage.estimated_usd = usage
                    .reported_credits
                    .or(usage.estimated_credits)
                    .map(|credits| credits * TAVILY_USD_PER_CREDIT);
                data.get("results")
            }
            Self::Firecrawl { .. } => {
                ensure!(
                    data.get("success") != Some(&Value::Bool(false)),
                    "Firecrawl reported an unsuccessful search"
                );
                usage.reported_credits = data.get("creditsUsed").and_then(Value::as_f64);
                data.pointer("/data/web")
                    .or_else(|| data.get("web"))
                    .or_else(|| {
                        (data.get("success").and_then(Value::as_bool) == Some(true)
                            && data.get("data").is_some_and(Value::is_object))
                        .then_some(&empty_web)
                    })
            }
        }
        .and_then(Value::as_array)
        .with_context(|| format!("{} response missing results list", self.name()))?;
        usage.returned_results = items.len();
        if matches!(self, Self::Firecrawl { .. }) && usage.reported_credits.is_none() {
            usage.estimated_credits = Some((items.len().div_ceil(10) * 2 + items.len()) as f64);
        }
        let hits = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let string = |field: &str| {
                    item.get(field)?
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let url = string("url")?;
                let failed_scrape = matches!(self, Self::Firecrawl { .. })
                    && item
                        .pointer("/metadata/statusCode")
                        .and_then(Value::as_u64)
                        .is_some_and(|code| !(200..300).contains(&code));
                let (snippet, markdown) = match self {
                    Self::Exa { .. } => {
                        let excerpts = item
                            .get("highlights")
                            .and_then(Value::as_array)
                            .map(|parts| {
                                parts
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .filter(|text| !text.trim().is_empty());
                        (excerpts, string("text"))
                    }
                    Self::Tavily { .. } => (string("content"), string("raw_content")),
                    Self::Firecrawl { .. } => (string("description"), string("markdown")),
                };
                Some(SearchHit {
                    rank: Some(index + 1),
                    url,
                    title: string("title"),
                    author: string("author"),
                    published_date: string("publishedDate").or_else(|| string("published_date")),
                    snippet,
                    markdown: if failed_scrape { None } else { markdown },
                    html: if failed_scrape { None } else { string("html") },
                })
            })
            .collect();
        Ok(SearchPage {
            provider: self.name().into(),
            query: query.into(),
            hits,
            usage,
        })
    }
}

impl SearchProvider {
    pub fn from_settings(client: Client, settings: &Settings) -> Result<Self> {
        let provider = settings.ready_search_provider()?;
        let backend = match provider {
            SearchProviderName::Exa => SearchBackend::Exa {
                search_type: settings.exa_search_type.clone(),
                user_location: settings.exa_user_location.clone(),
                highlight_characters: match settings.exa_contents_mode.trim() {
                    "highlights" => Some(settings.exa_max_characters),
                    "text" => None,
                    other => {
                        bail!("unknown EXA_CONTENTS_MODE {other:?}, expected text or highlights")
                    }
                },
            },
            SearchProviderName::Tavily => SearchBackend::Tavily {
                depth: settings.tavily_search_depth.clone(),
                topic: settings.tavily_topic.clone(),
                auto_parameters: settings.tavily_auto_parameters,
                max_results: settings.tavily_max_results,
            },
            SearchProviderName::Firecrawl => SearchBackend::Firecrawl {
                country: settings.firecrawl_country.clone(),
                location: settings.firecrawl_location.clone(),
            },
            SearchProviderName::Chrome => {
                let chrome = ChromeSearch::with_profile(settings.chrome_profile_dir());
                return Ok(Self::Chrome(Arc::new(chrome)));
            }
        };
        let api_key = settings.search_provider_api_key(provider);
        Ok(Self::Api(ApiSearch::new(client, backend, api_key.into())))
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Api(api) => api.backend.name(),
            Self::Chrome(_) => SearchProviderName::Chrome.as_str(),
        }
    }

    pub fn is_browser(&self) -> bool {
        matches!(self, Self::Chrome(_))
    }

    /// Whether the provider can also return the text of a page.
    pub fn returns_page_text(&self) -> bool {
        !self.is_browser()
    }

    pub fn supports_categories(&self) -> bool {
        matches!(self, Self::Api(api) if matches!(api.backend, SearchBackend::Exa { .. }))
    }

    /// Whether long `OR` suffixes help. Google treats them as part of the question.
    pub fn supports_query_suffix(&self) -> bool {
        !self.is_browser()
    }

    pub fn limiter(&self) -> SearchLimiter {
        match self {
            Self::Api(_) => SearchLimiter::default(),
            Self::Chrome(_) => SearchLimiter::new(1, CHROME_MAX_QPS),
        }
    }

    /// Searches the lanes may share. `other_searches` run outside the lanes: they are on top of
    /// an API's budget, but Chrome's limit covers the whole run.
    pub fn lane_query_budget(&self, settings: &Settings, other_searches: usize) -> usize {
        match self {
            Self::Api(_) => settings.search_query_budget,
            Self::Chrome(_) => settings
                .chrome_search_query_budget
                .saturating_sub(other_searches),
        }
    }

    /// Warnings for the top of the report.
    pub fn report_notes(&self) -> Vec<String> {
        match self {
            Self::Api(_) => Vec::new(),
            Self::Chrome(chrome) => chrome.report_notes(),
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<SearchPage> {
        self.search_with_category(query, limit, None).await
    }

    pub async fn search_with_category(
        &self,
        query: &str,
        limit: usize,
        category: Option<&str>,
    ) -> Result<SearchPage> {
        ensure!(!query.trim().is_empty(), "search query is empty");
        match self {
            Self::Api(api) => api.search(query, limit, category).await,
            Self::Chrome(chrome) => chrome.search(query, limit).await,
        }
    }

    /// Read one page through the provider. Fails when it does not return page text.
    pub async fn fetch_url_content(&self, url: &str) -> Result<UrlContent> {
        match self {
            Self::Api(api) => api.fetch_url_content(url).await,
            Self::Chrome(_) => bail!("browser searches return no page text"),
        }
    }

    pub async fn close(&self) {
        if let Self::Chrome(chrome) = self {
            chrome.close().await;
        }
    }
}

impl ApiSearch {
    pub fn new(client: Client, backend: SearchBackend, api_key: String) -> Self {
        let base_url = backend.base_url().to_string();
        Self {
            client,
            backend,
            api_key,
            base_url,
        }
    }

    /// Send every call (search and content) to another host, for offline tests.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        category: Option<&str>,
    ) -> Result<SearchPage> {
        let (requested, body) = self.backend.payload(query, limit, category);
        ensure!(requested > 0, "search limit must be positive");
        let data = self.post("/search", &body).await?;
        self.backend.parse(query, requested, &data)
    }

    /// Read one page through the provider's URL-to-content API.
    async fn fetch_url_content(&self, url: &str) -> Result<UrlContent> {
        let (path, body) = self.backend.content_request(url);
        let data = self.post(path, &body).await?;
        Ok(self.backend.parse_content(&data))
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let provider = self.backend.name();
        ensure!(
            !self.api_key.trim().is_empty(),
            "{provider} API key is missing"
        );
        let response = self
            .client
            .post(format!("{}{path}", self.base_url.trim_end_matches('/')))
            .bearer_auth(&self.api_key)
            .timeout(std::time::Duration::from_secs(60))
            .json(body)
            .send()
            .await
            .with_context(|| format!("{provider} {path} request failed"))?;
        if !response.status().is_success() {
            bail!("{provider} {path} returned HTTP {}", response.status());
        }
        response
            .json()
            .await
            .with_context(|| format!("invalid {provider} {path} response"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sends_provider_requests_and_decodes_responses_over_http() {
        use wiremock::{
            matchers::{body_partial_json, header, method},
            Mock, MockServer, ResponseTemplate,
        };
        let client = Client::new();
        let cases = [
            (
                SearchBackend::Exa {
                    search_type: "lite".into(),
                    user_location: "US".into(),
                    highlight_characters: None,
                },
                json!({"type":"lite","numResults":10,"contents":{"text":true}}),
                json!({"results":[{"url":"https://paper.test","text":"Exa document"}]}),
                "Exa document",
            ),
            (
                SearchBackend::Tavily {
                    depth: "basic".into(),
                    topic: "general".into(),
                    auto_parameters: false,
                    max_results: 5,
                },
                json!({"search_depth":"basic","max_results":5,"include_usage":true}),
                json!({"results":[{"url":"https://paper.test","raw_content":"Tavily document"}]}),
                "Tavily document",
            ),
            (
                SearchBackend::Firecrawl {
                    country: "US".into(),
                    location: None,
                },
                json!({"limit":10,"sources":["web"],"scrapeOptions":{"formats":["markdown"]}}),
                json!({"success":true,"data":{"web":[{"url":"https://paper.test","markdown":"Firecrawl document"}]}}),
                "Firecrawl document",
            ),
        ];
        for (backend, body, response, document) in cases {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(header("Authorization", "Bearer test"))
                .and(body_partial_json(json!({"query":"test"})))
                .and(body_partial_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(&server)
                .await;
            let page = ApiSearch::new(client.clone(), backend, "test".into())
                .with_base_url(server.uri())
                .search("test", 10, None)
                .await
                .unwrap();
            assert_eq!(page.hits[0].markdown.as_deref(), Some(document));
        }
    }

    #[tokio::test]
    async fn reads_one_page_through_each_provider_and_prices_it() {
        use wiremock::{
            matchers::{body_partial_json, header, method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let url = "https://paper.test/a";
        let firecrawl = || SearchBackend::Firecrawl {
            country: "US".into(),
            location: None,
        };
        let cases = [
            (
                SearchBackend::Exa {
                    search_type: "auto".into(),
                    user_location: "US".into(),
                    highlight_characters: None,
                },
                "/contents",
                json!({"urls":[url],"text":true}),
                json!({"costDollars":{"total":0.002},"results":[{"text":" Exa page "}]}),
                (Some("Exa page"), Some(0.002), None),
            ),
            (
                SearchBackend::Tavily {
                    depth: "basic".into(),
                    topic: "general".into(),
                    auto_parameters: false,
                    max_results: 5,
                },
                "/extract",
                json!({"urls":[url],"format":"markdown"}),
                json!({"results":[{"raw_content":"Tavily page"}],"usage":{"credits":1}}),
                (Some("Tavily page"), Some(0.008), Some(1.0)),
            ),
            (
                firecrawl(),
                "/scrape",
                json!({"url":url,"formats":["markdown"]}),
                json!({"data":{"markdown":"Firecrawl page","metadata":{"statusCode":200}}}),
                (Some("Firecrawl page"), None, Some(1.0)),
            ),
            (
                firecrawl(),
                "/scrape",
                json!({"url":url}),
                json!({"data":{"markdown":"Not found","metadata":{"statusCode":404}}}),
                (None, None, None),
            ),
        ];
        for (backend, route, body, response, (text, usd, credits)) in cases {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(route))
                .and(header("Authorization", "Bearer test"))
                .and(body_partial_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(&server)
                .await;
            let content = ApiSearch::new(Client::new(), backend, "test".into())
                .with_base_url(server.uri())
                .fetch_url_content(url)
                .await
                .unwrap();
            assert_eq!(content.markdown.as_deref(), text);
            let usage = content.usage;
            assert_eq!(usage.reported_usd.or(usage.estimated_usd), usd);
            assert_eq!(usage.reported_credits.or(usage.estimated_credits), credits);
        }
    }

    #[test]
    fn highlights_are_budgeted_and_stay_separate_from_fetched_documents() {
        let settings = crate::config::Settings::from_env_map(&std::collections::HashMap::from([
            ("SEARCH_PROVIDER".into(), "exa".into()),
            ("EXA_API_KEY".into(), "test-key".into()),
            ("EXA_CONTENTS_MODE".into(), "highlights".into()),
            ("EXA_MAX_CHARACTERS".into(), "4000".into()),
        ]));
        let provider = SearchProvider::from_settings(Client::new(), &settings).unwrap();
        let SearchProvider::Api(ApiSearch { backend, .. }) = provider else {
            panic!("exa is an API");
        };
        let (_, payload) = backend.payload("q", 10, None);
        assert_eq!(
            payload["contents"],
            json!({"highlights":{"maxCharacters":4000}})
        );
        let page = backend
            .parse(
                "q",
                10,
                &json!({"results":[{"url":"https://paper.test","highlights":["a","b"]}]}),
            )
            .unwrap();
        assert_eq!(page.hits[0].snippet.as_deref(), Some("a\nb"));
        assert!(page.hits[0].markdown.is_none());
    }

    #[test]
    fn exa_prefers_reported_cost_and_accounts_for_extra_results() {
        let backend = SearchBackend::Exa {
            search_type: "auto".into(),
            user_location: "US".into(),
            highlight_characters: None,
        };
        let response = json!({"costDollars":{"total":0.019},"results":[{"url":"https://x.test","text":"Document"}]});
        let page = backend.parse("one", 20, &response).unwrap();
        assert_eq!(page.usage.reported_usd, Some(0.019));
        assert_eq!(page.usage.estimated_usd, None);
        assert_eq!(page.hits[0].markdown.as_deref(), Some("Document"));
        let estimate = backend.parse("two", 20, &json!({"results":[]})).unwrap();
        assert!((estimate.usage.estimated_usd.unwrap() - 0.017).abs() < 1e-9);
        assert!(backend.parse("bad", 1, &json!({})).is_err());

        let (_, with_cat) = backend.payload("sleep meta-analysis", 10, Some("publication"));
        assert_eq!(with_cat["category"], "publication");
        let (_, without_cat) = backend.payload("sleep meta-analysis", 10, None);
        assert!(without_cat.get("category").is_none());
    }

    #[test]
    fn tavily_snippets_remain_excerpts_and_firecrawl_preserves_rank() {
        let tavily = SearchBackend::Tavily {
            depth: "basic".into(),
            topic: "general".into(),
            auto_parameters: false,
            max_results: 20,
        };
        let page = tavily.parse("test",2,&json!({"usage":{"credits":2},"results":[{"url":"https://a.test","content":"excerpt"}]})).unwrap();
        assert_eq!(page.usage.reported_credits, Some(2.0));
        assert_eq!(page.hits[0].snippet.as_deref(), Some("excerpt"));
        assert!(page.hits[0].markdown.is_none());
        let firecrawl = SearchBackend::Firecrawl {
            country: "US".into(),
            location: None,
        };
        let page = firecrawl.parse("test",2,&json!({"success":true,"creditsUsed":4,"data":{"web":[{"position":1},{"position":2,"url":"https://a.test","markdown":"Not found","metadata":{"statusCode":404}},{"position":3,"url":"https://b.test"}]}})).unwrap();
        assert_eq!(page.hits[0].url, "https://a.test");
        assert_eq!(page.hits[0].rank, Some(2));
        assert!(page.hits[0].markdown.is_none());
        assert_eq!(page.usage.reported_credits, Some(4.0));
        assert!(firecrawl
            .parse("none", 2, &json!({"success":true,"data":{}}))
            .unwrap()
            .hits
            .is_empty());
        assert!(firecrawl
            .parse("bad", 2, &json!({"success":true,"data":{"web":42}}))
            .is_err());
    }
}
