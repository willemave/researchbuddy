//! Native Rust HTML-to-Markdown pipeline using `dom_smoothie`, `html-to-markdown-rs`,
//! and `scraper` metadata rescue with optional query-relevance pruning.

use std::collections::HashSet;

use anyhow::{anyhow, Context, Result};
use dom_smoothie::Readability;
use html_to_markdown_rs::convert;
use scraper::{Html, Selector};

#[derive(Debug, Clone)]
pub struct ExtractedMarkdown {
    pub markdown: String,
    pub strategy: &'static str,
}

pub fn html_to_markdown(
    html: &str,
    url: &str,
    user_query: Option<&str>,
) -> Result<ExtractedMarkdown> {
    let candidate = extract_best_candidate(html, url)?;
    let pruned = prune_markdown(&candidate.markdown, user_query);
    let final_md = if pruned.trim().len() >= 120 {
        pruned
    } else {
        candidate.markdown
    };
    Ok(ExtractedMarkdown {
        markdown: final_md,
        strategy: candidate.strategy,
    })
}

pub fn extract_best_candidate(html: &str, url: &str) -> Result<ExtractedMarkdown> {
    if let Ok(md) = extract_readability_markdown(html, url) {
        if !md.trim().is_empty() {
            return Ok(ExtractedMarkdown {
                markdown: md,
                strategy: "readability",
            });
        }
    }

    if let Some(md) = extract_metadata_markdown(html, url) {
        return Ok(ExtractedMarkdown {
            markdown: md,
            strategy: "metadata",
        });
    }

    // Last-resort body conversion
    if let Ok(conv) = convert(html, None) {
        let text = conv.content.unwrap_or_default();
        if !text.trim().is_empty() {
            return Ok(ExtractedMarkdown {
                markdown: text,
                strategy: "raw-convert",
            });
        }
    }

    Err(anyhow!("could not extract readable markdown for {url}"))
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

/// Light query-aware paragraph filtering for very long pages (keeps structure + relevant blocks).
fn prune_markdown(markdown: &str, user_query: Option<&str>) -> String {
    let trimmed = markdown.trim();
    if trimmed.len() <= 12_000 {
        return trimmed.to_string();
    }
    let Some(query) = user_query.map(str::trim).filter(|q| !q.is_empty()) else {
        return trimmed.to_string();
    };

    let query_terms: HashSet<String> = query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 3)
        .map(ToOwned::to_owned)
        .collect();
    if query_terms.is_empty() {
        return trimmed.to_string();
    }

    let blocks: Vec<&str> = trimmed.split("\n\n").collect();
    let mut kept = Vec::new();
    for (idx, block) in blocks.iter().enumerate() {
        let is_heading = block.trim_start().starts_with('#');
        if idx < 3 || is_heading {
            kept.push(*block);
            continue;
        }
        let lowered = block.to_ascii_lowercase();
        let hits = query_terms
            .iter()
            .filter(|t| lowered.contains(t.as_str()))
            .count();
        if hits > 0 {
            kept.push(*block);
        }
    }
    kept.join("\n\n")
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
        let out = html_to_markdown(html, "https://example.com/bosch-800", None).unwrap();
        assert!(out.markdown.contains("42 dB"));
        assert!(out.markdown.contains("CrystalDry"));
    }
}
