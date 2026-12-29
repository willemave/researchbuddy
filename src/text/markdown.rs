//! Native Rust HTML-to-Markdown pipeline using `dom_smoothie`, `html-to-markdown-rs`,
//! and `scraper` metadata rescue.

use anyhow::{anyhow, Context, Result};
use dom_smoothie::Readability;
use html_to_markdown_rs::convert;
use scraper::{Html, Selector};

use crate::providers::challenge::visible_text;

/// Pages with less visible text than this have nothing for a second extractor to find.
const MIN_VISIBLE_WORDS_FOR_FALLBACK: usize = 150;
/// Readability kept too little when it has under this share of the visible words.
const THIN_SHARE_OF_VISIBLE_WORDS: f64 = 0.3;

/// Which extractor produced the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractionStrategy {
    Readability,
    Trafilatura,
    /// The whole body, menus included.
    RawConvert,
    /// Only the page's title and description.
    Metadata,
}

impl ExtractionStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Readability => "readability",
            Self::Trafilatura => "trafilatura",
            Self::RawConvert => "raw-convert",
            Self::Metadata => "metadata",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtractedMarkdown {
    pub markdown: String,
    pub strategy: ExtractionStrategy,
}

/// The whole readable page. Passages are picked later, per question.
pub fn html_to_markdown(html: &str, url: &str) -> Result<ExtractedMarkdown> {
    let readable = extract_readability_markdown(html, url).unwrap_or_default();
    let visible_words = word_count(&visible_text(&Html::parse_document(html)));
    let enough_words = if visible_words < MIN_VISIBLE_WORDS_FOR_FALLBACK {
        1
    } else {
        (visible_words as f64 * THIN_SHARE_OF_VISIBLE_WORDS) as usize
    };
    if word_count(&readable) >= enough_words {
        return Ok(ExtractedMarkdown {
            markdown: readable,
            strategy: ExtractionStrategy::Readability,
        });
    }

    // Readability missed most of the page, which happens on list, table and forum layouts.
    let recovered = extract_trafilatura_markdown(html).unwrap_or_default();
    if word_count(&recovered) > word_count(&readable) {
        return Ok(ExtractedMarkdown {
            markdown: recovered,
            strategy: ExtractionStrategy::Trafilatura,
        });
    }
    if !readable.is_empty() {
        return Ok(ExtractedMarkdown {
            markdown: readable,
            strategy: ExtractionStrategy::Readability,
        });
    }

    if let Some(markdown) = extract_metadata_markdown(html, url) {
        return Ok(ExtractedMarkdown {
            markdown,
            strategy: ExtractionStrategy::Metadata,
        });
    }
    let body = convert(html, None)
        .ok()
        .and_then(|conversion| conversion.content)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| anyhow!("could not extract readable markdown for {url}"))?;
    Ok(ExtractedMarkdown {
        markdown: body,
        strategy: ExtractionStrategy::RawConvert,
    })
}

fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .count()
}

fn extract_trafilatura_markdown(html: &str) -> Result<String> {
    let options = trafilatura::Options::default()
        .with_fallback(true)
        .with_links(true);
    let extracted = trafilatura::extract(html, &options)?;
    let conversion = convert(&extracted.content_html, None)?;
    Ok(conversion.content.unwrap_or_default().trim().to_string())
}

fn extract_readability_markdown(html: &str, url: &str) -> Result<String> {
    let mut readability = Readability::new(html, Some(url), None)
        .with_context(|| format!("readability init failed for {url}"))?;
    let article = readability
        .parse()
        .with_context(|| format!("readability parse failed for {url}"))?;
    let extracted_html = article.content.to_string();
    let conversion = convert(&extracted_html, None)
        .with_context(|| format!("html-to-markdown conversion failed for {url}"))?;
    Ok(conversion.content.unwrap_or_default().trim().to_string())
}

pub fn extract_metadata_markdown(html: &str, url: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let title_selector = Selector::parse("title").ok()?;
    let meta_selector = Selector::parse("meta").ok()?;

    let title = document
        .select(&title_selector)
        .next()
        .map(|value| value.text().collect::<String>().trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| select_meta_content(&document, &meta_selector, "property", "og:title"))
        .or_else(|| select_meta_content(&document, &meta_selector, "name", "twitter:title"));

    let description = select_meta_content(&document, &meta_selector, "name", "description")
        .or_else(|| select_meta_content(&document, &meta_selector, "property", "og:description"))
        .or_else(|| select_meta_content(&document, &meta_selector, "name", "twitter:description"));

    let site_name = select_meta_content(&document, &meta_selector, "property", "og:site_name");

    if title.is_none() && description.is_none() {
        return None;
    }

    let mut markdown = String::new();
    if let Some(value) = title {
        markdown.push_str("# ");
        markdown.push_str(value.trim());
        markdown.push_str("\n\n");
    }
    if let Some(value) = description {
        markdown.push_str(value.trim());
        markdown.push_str("\n\n");
    }
    if let Some(value) = site_name {
        markdown.push_str("Site: ");
        markdown.push_str(value.trim());
        markdown.push_str("\n\n");
    }
    markdown.push_str("Source: ");
    markdown.push_str(url);
    markdown.push('\n');
    Some(markdown)
}

fn select_meta_content(
    document: &Html,
    selector: &Selector,
    attr_name: &str,
    attr_value: &str,
) -> Option<String> {
    document.select(selector).find_map(|element| {
        if element.value().attr(attr_name)? != attr_value {
            return None;
        }
        element
            .value()
            .attr("content")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_article_html_to_clean_markdown() {
        let html = r#"
            <html><head><title>Bosch 800 Review</title></head>
            <body>
                <nav><a href="/">Home</a> <a href="/shop">Shop</a></nav>
                <article>
                    <h1>Bosch 800 Long-Term Review</h1>
                    <p>After two years of daily cycles, the Bosch 800 remains remarkably quiet at 42 dB and dries plastic containers reliably using CrystalDry.</p>
                    <p>However, the third rack fits flat utensils best and tall bowls take patience on the lower tines.</p>
                </article>
                <footer>Copyright 2026</footer>
            </body></html>
        "#;
        let out = html_to_markdown(html, "https://example.com/bosch-800").unwrap();
        assert!(out.markdown.contains("42 dB"));
        assert!(out.markdown.contains("CrystalDry"));
    }

    #[test]
    fn recovers_text_that_readability_drops_and_keeps_long_pages_whole() {
        let rows: String = (0..60)
            .map(|i| format!("<div><span><a href='/w{i}'>Wine {i} Volnay</a></span> <b>{i} USD at auction</b></div>"))
            .collect();
        let html = format!("<html><head><title>Lots</title></head><body><article><p>Lots open today.</p></article><section>{rows}</section></body></html>");
        let out = html_to_markdown(&html, "https://example.com/lots").unwrap();
        assert!(out.markdown.contains("59 USD at auction"), "{out:?}");

        let paragraphs: String = (0..200)
            .map(|i| {
                format!(
                    "<p>Paragraph {i} describes one more unrelated detail of the long report.</p>"
                )
            })
            .collect();
        let html =
            format!("<html><body><article><h1>Report</h1>{paragraphs}</article></body></html>");
        let out = html_to_markdown(&html, "https://example.com/report").unwrap();
        assert!(out.markdown.contains("Paragraph 199 "));
    }
}
