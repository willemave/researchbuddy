//! Search APIs used by the research lanes. Each provider shares its HTTP connection pool.
use anyhow::{bail, ensure, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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

#[derive(Clone)]
pub struct SearchProvider {
    client: Client,
    backend: SearchBackend,
    api_key: String,
    endpoint_override: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchHit {
    /// Original 1-based provider position when known.
    #[serde(default)]
    pub rank: Option<usize>,
    pub url: String,
    pub title: Option<String>,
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

impl SearchBackend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Exa { .. } => "exa",
            Self::Tavily { .. } => "tavily",
            Self::Firecrawl { .. } => "firecrawl",
        }
    }

    fn endpoint(&self) -> &'static str {
        match self {
            Self::Exa { .. } => "https://api.exa.ai/search",
            Self::Tavily { .. } => "https://api.tavily.com/search",
            Self::Firecrawl { .. } => "https://api.firecrawl.dev/v2/search",
        }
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
                    .map(|credits| credits * 0.008);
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
    pub fn from_settings(client: Client, settings: &crate::config::Settings) -> Result<Self> {
        use crate::domain::SearchProviderName;
        let provider = settings.effective_search_provider();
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
        };
        Ok(Self::new(
            client,
            backend,
            settings.search_provider_api_key(Some(provider)).into(),
        ))
    }

    pub fn new(client: Client, backend: SearchBackend, api_key: String) -> Self {
        Self {
            client,
            backend,
            api_key,
            endpoint_override: None,
        }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_override = Some(endpoint.into());
        self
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
        let endpoint = self
            .endpoint_override
            .as_deref()
            .unwrap_or_else(|| self.backend.endpoint());
        self.search_at(endpoint, query, limit, category).await
    }

    async fn search_at(
        &self,
        endpoint: &str,
        query: &str,
        limit: usize,
        category: Option<&str>,
    ) -> Result<SearchPage> {
        let provider = self.backend.name();
        ensure!(
            !self.api_key.trim().is_empty(),
            "{provider} API key is missing"
        );
        ensure!(!query.trim().is_empty(), "search query is empty");
        let (requested, body) = self.backend.payload(query, limit, category);
        ensure!(requested > 0, "search limit must be positive");
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(&self.api_key)
            .timeout(std::time::Duration::from_secs(60))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("{provider} search request failed"))?;
        if !response.status().is_success() {
            bail!("{provider} search returned HTTP {}", response.status());
        }
        let data = response
            .json()
            .await
            .with_context(|| format!("invalid {provider} search response"))?;
        self.backend.parse(query, requested, &data)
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
            let page = SearchProvider::new(client.clone(), backend, "test".into())
                .search_at(&server.uri(), "test", 10, None)
                .await
                .unwrap();
            assert_eq!(page.hits[0].markdown.as_deref(), Some(document));
        }
    }

    #[test]
    fn highlights_are_budgeted_and_stay_separate_from_fetched_documents() {
        let settings = crate::config::Settings::from_env_map(&std::collections::HashMap::from([
            ("SEARCH_PROVIDER".into(), "exa".into()),
            ("EXA_CONTENTS_MODE".into(), "highlights".into()),
            ("EXA_MAX_CHARACTERS".into(), "4000".into()),
        ]));
        let backend = SearchProvider::from_settings(Client::new(), &settings)
            .unwrap()
            .backend;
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
