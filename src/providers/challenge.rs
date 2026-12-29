//! Recognize bot checks and block pages, so they are treated as failed reads, not evidence.

use scraper::{Html, Selector};

/// Block pages are short. A longer page that mentions a CAPTCHA is normally an article about one.
const MAX_CHALLENGE_TEXT_CHARS: usize = 1_500;

const TITLE_MARKERS: &[&str] = &[
    "just a moment",
    "attention required",
    "access denied",
    "access to this page has been denied",
    "security checkpoint",
    "security check",
    "are you a robot",
    "are you human",
    "robot check",
    "human verification",
    "bot verification",
    "403 forbidden",
    "pardon our interruption",
    "temporarily unavailable",
];

const TEXT_MARKERS: &[&str] = &[
    "verify you are human",
    "verify you are a human",
    "verify that you are human",
    "verifying you are human",
    "confirm you are human",
    "are you a robot",
    "you are not a robot",
    "you're not a robot",
    "unusual traffic from your computer network",
    "enable javascript and cookies to continue",
    "checking your browser before accessing",
    "you don't have permission to access",
    "you have been blocked",
    "complete the captcha",
    "solve the captcha",
    "press & hold to confirm",
];

/// Why this HTML is a block page, or `None` when it looks like real content.
pub fn html_challenge(html: &str) -> Option<&'static str> {
    let document = Html::parse_document(html);
    let text = visible_text(&document);
    html_challenge_doc(&document, &text)
}

/// Same check when the caller has already parsed the document and extracted its visible text.
pub fn html_challenge_doc(document: &Html, visible: &str) -> Option<&'static str> {
    if visible.chars().count() > MAX_CHALLENGE_TEXT_CHARS {
        return None;
    }
    let title = Selector::parse("title")
        .ok()
        .and_then(|selector| document.select(&selector).next())
        .map(|el| el.text().collect::<String>())
        .unwrap_or_default();
    find_marker(&title, TITLE_MARKERS).or_else(|| find_marker(visible, TEXT_MARKERS))
}

/// Same check for text a search provider returned for a page.
pub fn text_challenge(text: &str) -> Option<&'static str> {
    if text.chars().count() > MAX_CHALLENGE_TEXT_CHARS {
        return None;
    }
    let first_line = text
        .lines()
        .map(|line| line.trim_start_matches(['#', ' ']).trim())
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    TITLE_MARKERS
        .iter()
        .copied()
        .find(|marker| first_line.to_lowercase().starts_with(marker))
        .or_else(|| find_marker(text, TEXT_MARKERS))
}

/// Text a reader would see: the body without scripts, styles and templates.
pub fn visible_text(document: &Html) -> String {
    let mut out = String::new();
    for node in document.tree.root().descendants() {
        let Some(text) = node.value().as_text() else {
            continue;
        };
        let hidden = node.ancestors().any(|ancestor| {
            ancestor.value().as_element().is_some_and(|el| {
                matches!(
                    el.name(),
                    "head" | "script" | "style" | "noscript" | "template" | "svg"
                )
            })
        });
        if hidden {
            continue;
        }
        for word in text.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out
}

fn find_marker(text: &str, markers: &[&'static str]) -> Option<&'static str> {
    let lowered = text.to_lowercase().replace('\u{2019}', "'");
    markers.iter().copied().find(|m| lowered.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_block_pages_but_not_articles_about_them() {
        let cloudflare =
            "<html><head><title>Just a moment...</title></head><body>Checking</body></html>";
        assert_eq!(html_challenge(cloudflare), Some("just a moment"));
        let google =
            "<body>Our systems have detected unusual traffic from your computer network.</body>";
        assert!(html_challenge(google).is_some());

        let article = format!(
            "<html><head><title>Access denied: how bot checks work</title></head><body><p>{}</p></body></html>",
            "Sites ask you to verify you are human before showing a page. ".repeat(60)
        );
        assert_eq!(html_challenge(&article), None);
        assert_eq!(html_challenge("<title>Bosch 800</title><p>42 dB</p>"), None);
    }

    #[test]
    fn ignores_markers_inside_scripts() {
        let html =
            "<body><script>const m = 'verify you are human'</script><p>Open 9 to 5</p></body>";
        assert_eq!(html_challenge(html), None);
    }

    #[test]
    fn detects_block_text_from_a_provider() {
        assert!(text_challenge("# Access Denied\n\nReference #18.2").is_some());
        assert!(text_challenge("Measured access times; none were denied.").is_none());
    }
}
