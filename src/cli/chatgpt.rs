//! ChatGPT continuation URL builder.

use url::form_urlencoded;

const CHATGPT_CONTINUE_BASE_URL: &str = "https://chatgpt.com/?query=";
const CHATGPT_CONTINUE_PROMPT_PREFIX: &str =
    "Continue this conversation based on the summary below:\n\n";
const CHATGPT_CONTINUE_MAX_CHARS: usize = 2000;

pub fn build_chatgpt_continue_url(summary: &str) -> String {
    let cleaned = summary.trim();
    let base = if cleaned.is_empty() {
        "Continue this conversation."
    } else {
        cleaned
    };
    let clipped = if base.chars().count() <= CHATGPT_CONTINUE_MAX_CHARS {
        base.to_string()
    } else {
        let prefix: String = base
            .chars()
            .take(CHATGPT_CONTINUE_MAX_CHARS.saturating_sub(3))
            .collect();
        format!("{}...", prefix.trim_end())
    };
    let prompt = format!("{CHATGPT_CONTINUE_PROMPT_PREFIX}{clipped}");
    let encoded: String = form_urlencoded::byte_serialize(prompt.as_bytes()).collect();
    format!("{CHATGPT_CONTINUE_BASE_URL}{encoded}")
}
