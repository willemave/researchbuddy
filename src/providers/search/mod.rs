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
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchHit {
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

    fn payload(&self, query: &str, limit: usize) -> (usize, Value) {
        let limit = limit.min(100);
        match self {
            Self::Exa {
                search_type,
                user_location,
            } => (
                limit,
                json!({
                    "query":query, "numResults":limit, "userLocation":user_location,
                    "type":search_type, "contents":{"text":{"maxCharacters":20000}}
                }),
            ),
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
                data.get("results")
            }
            Self::Firecrawl { .. } => {
                ensure!(
                    data.get("success") != Some(&Value::Bool(false)),
                    "Firecrawl reported an unsuccessful search"
                );
                usage.reported_credits = data.get("creditsUsed").and_then(Value::as_f64);
                data.pointer("/data/web").or_else(|| data.get("web"))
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
            .filter_map(|item| {
                let string = |field: &str| {
                    item.get(field)?
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let url = string("url")?;
                let (snippet, markdown) = match self {
                    Self::Exa { .. } => (None, string("text")),
                    Self::Tavily { .. } => (string("content"), string("raw_content")),
                    Self::Firecrawl { .. } => (string("description"), string("markdown")),
                };
                Some(SearchHit {
                    url,
                    title: string("title"),
                    published_date: string("publishedDate").or_else(|| string("published_date")),
                    snippet,
                    markdown,
                    html: string("html"),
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
    pub fn new(client: Client, backend: SearchBackend, api_key: String) -> Self {
        Self {
            client,
            backend,
            api_key,
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<SearchPage> {
        let provider = self.backend.name();
        ensure!(
            !self.api_key.trim().is_empty(),
            "{provider} API key is missing"
        );
        ensure!(!query.trim().is_empty(), "search query is empty");
        let (requested, body) = self.backend.payload(query, limit);
        ensure!(requested > 0, "search limit must be positive");
        let response = self
            .client
            .post(self.backend.endpoint())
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

    #[test]
    fn exa_prefers_reported_cost_and_accounts_for_extra_results() {
        let backend = SearchBackend::Exa {
            search_type: "auto".into(),
            user_location: "US".into(),
        };
        let response = json!({"costDollars":{"total":0.019},"results":[{"url":"https://x.test","text":"Document"}]});
        let page = backend.parse("one", 20, &response).unwrap();
        assert_eq!(page.usage.reported_usd, Some(0.019));
        assert_eq!(page.usage.estimated_usd, None);
        assert_eq!(page.hits[0].markdown.as_deref(), Some("Document"));
        let estimate = backend.parse("two", 20, &json!({"results":[]})).unwrap();
        assert!((estimate.usage.estimated_usd.unwrap() - 0.017).abs() < 1e-9);
        assert!(backend.parse("bad", 1, &json!({})).is_err());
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
        let page = firecrawl.parse("test",2,&json!({"success":true,"creditsUsed":4,"data":{"web":[{"position":1,"url":"https://a.test"},{"position":2,"url":"https://b.test"}]}})).unwrap();
        assert_eq!(page.hits[0].url, "https://a.test");
        assert_eq!(page.usage.reported_credits, Some(4.0));
    }
}
