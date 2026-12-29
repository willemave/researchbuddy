//! Offline settings and dependencies shared by the integration tests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use wiremock::MockServer;

use researchbuddy::config::Settings;
use researchbuddy::llm::LlmRunner;
use researchbuddy::pipeline::{NoopReporter, ReviewDeps, SearchLimiter};
use researchbuddy::providers::browser::{build_http_client, BrowserFetcher, FetchedHtml};
use researchbuddy::providers::search::{ApiSearch, SearchBackend, SearchProvider};
use researchbuddy::storage::Storage;

struct NoopBrowser;

#[async_trait]
impl BrowserFetcher for NoopBrowser {
    async fn fetch_html(
        &self,
        _url: &str,
        _timeout_ms: u64,
        _headful: bool,
    ) -> Result<FetchedHtml> {
        anyhow::bail!("browser disabled in unit test")
    }
    async fn close(&self) {}
}

/// Settings with every live source turned off.
pub fn offline_settings(home: &Path, overrides: &[(&str, &str)]) -> Settings {
    let home = home.to_string_lossy();
    let mut env: HashMap<String, String> = [
        ("RESEARCHBUDDY_HOME", home.as_ref()),
        ("EXA_API_KEY", "test-key"),
        ("YOUTUBE_MAX_VIDEOS", "0"),
        ("PODCAST_MAX_EPISODES", "0"),
        ("REDDIT_SEARCH_ENABLED", "false"),
        ("HN_SEARCH_ENABLED", "false"),
        ("X_LANE_SIZE", "off"),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .into();
    env.extend(
        overrides
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    Settings::from_env_map(&env)
}

/// Dependencies whose Exa calls all go to `exa`, with no browser.
pub fn offline_deps(settings: &Settings, llm: Arc<dyn LlmRunner>, exa: &MockServer) -> ReviewDeps {
    let http_client = build_http_client().unwrap();
    let search_provider = ApiSearch::new(
        http_client.clone(),
        SearchBackend::Exa {
            search_type: "auto".into(),
            user_location: "US".into(),
            highlight_characters: None,
        },
        "test-key".into(),
    )
    .with_base_url(exa.uri());
    ReviewDeps {
        settings: settings.clone(),
        storage: Storage::new(settings.database_path.clone()),
        llm,
        search_provider: Arc::new(SearchProvider::Api(search_provider)),
        search_limiter: Arc::new(SearchLimiter::default()),
        http_client,
        browser: Arc::new(NoopBrowser),
        x_client: None,
        reporter: Arc::new(NoopReporter),
    }
}
