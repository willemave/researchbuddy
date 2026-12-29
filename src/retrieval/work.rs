//! Recognise different URLs of one underlying work, such as a paper's abstract page and its PDF.

use std::sync::OnceLock;

use regex::Regex;

use crate::providers::search::SearchHit;

const ARXIV: &str = "arxiv:";
const DOI: &str = "doi:";
const TITLE: &str = "title:";
/// Shorter titles ("Release notes") are shared by unrelated pages.
const MIN_TITLE_WORDS: usize = 5;

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

/// arXiv or DOI identifier named by a URL.
pub fn published_id(url: &str) -> Option<String> {
    static ARXIV_URL: OnceLock<Regex> = OnceLock::new();
    static DOI_URL: OnceLock<Regex> = OnceLock::new();
    static DOI_VIEW: OnceLock<Regex> = OnceLock::new();
    let url = url.to_ascii_lowercase().replace("%2f", "/");

    let arxiv = regex(
        &ARXIV_URL,
        r"^https?://(?:(?:www|export)\.)?(?:arxiv\.org|ar5iv\.org|ar5iv\.labs\.arxiv\.org|alphaxiv\.org)/(?:abs|pdf|html|overview)/(\d{4}\.\d{4,5}|[a-z-]+(?:\.[a-z]{2})?/\d{7})(?:v\d+)?(?:\.pdf)?/?(?:[?#]|$)",
    );
    if let Some(found) = arxiv.captures(&url) {
        return Some(format!("{ARXIV}{}", &found[1]));
    }

    let doi = regex(
        &DOI_URL,
        r"^https?://[^/]+/(?:[^#]*?[/=])?(10\.\d{4,9}/[^?#&]+)",
    );
    let mut id = doi.captures(&url)?[1].trim_end_matches('/').to_string();
    // Publishers add the view to the DOI: `/full`, `.full.pdf`, or a preprint version.
    let view = regex(
        &DOI_VIEW,
        r"(?:/(?:full|fulltext|abstract|pdf|epdf|html|meta)|\.(?:full|abstract|pdf|html|full-text))$",
    );
    while let Some(suffix) = view.find(&id) {
        id.truncate(suffix.start());
    }
    if let Some(arxiv_id) = id.strip_prefix("10.48550/arxiv.") {
        return Some(format!("{ARXIV}{arxiv_id}"));
    }
    if id.starts_with("10.1101/") {
        static PREPRINT_VERSION: OnceLock<Regex> = OnceLock::new();
        let version = regex(&PREPRINT_VERSION, r"v\d+$");
        id = version.replace(&id, "").into_owned();
    }
    Some(format!("{DOI}{id}"))
}

/// Everything besides the URL that identifies the work behind a search result.
pub(super) fn work_keys(hit: &SearchHit) -> Vec<String> {
    published_id(&hit.url)
        .into_iter()
        .chain(title_author_key(hit))
        .collect()
}

/// Needs the author too, because unrelated pages share titles. The month keeps the issues of a
/// column that reuses its title apart.
fn title_author_key(hit: &SearchHit) -> Option<String> {
    let words = |text: &str| -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let title = words(hit.title.as_deref()?);
    let first_author = hit.author.as_deref()?.split([',', ';', '&']).next()?;
    let author = words(first_author);
    if title.len() < MIN_TITLE_WORDS || author.is_empty() {
        return None;
    }
    let month = hit.published_date.as_deref().and_then(|d| d.get(..7));
    Some(format!(
        "{TITLE}{}|{}|{}",
        title.join("-"),
        author.join("-"),
        month.unwrap_or_default()
    ))
}

/// Label for a group of results. A title match names a work only when it joined several URLs.
pub(super) fn work_id(keys: &[String], versions: usize) -> Option<String> {
    let published = keys
        .iter()
        .find(|k| k.starts_with(ARXIV) || k.starts_with(DOI));
    let by_title = keys.iter().find(|k| versions > 1 && k.starts_with(TITLE));
    published.or(by_title).cloned()
}

/// How much of the work a version is likely to hold: page form first, then the text in hand.
pub(super) fn richness(hit: &SearchHit) -> (u8, usize) {
    let url = hit.url.to_ascii_lowercase();
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let has = |marks: &[&str]| marks.iter().any(|m| path.contains(m));
    let form = if has(&["/pdf", ".pdf", "/epdf"]) {
        2
    } else if has(&[
        "arxiv.org/html/",
        "ar5iv",
        "/full",
        "pmc.ncbi",
        "/pmc/articles/",
    ]) {
        3
    } else if has(&["/abs/", "/abstract", "//doi.org/"]) {
        0
    } else {
        1
    };
    (form, hit.markdown.as_ref().map_or(0, String::len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_of_one_paper_share_an_id() {
        for (id, urls) in [
            (
                "arxiv:2403.01234",
                &[
                    "https://arxiv.org/abs/2403.01234",
                    "https://www.arxiv.org/pdf/2403.01234v2.pdf",
                    "http://export.arxiv.org/html/2403.01234v1#S2",
                    "https://ar5iv.labs.arxiv.org/html/2403.01234",
                    "https://doi.org/10.48550/arXiv.2403.01234",
                ][..],
            ),
            (
                "doi:10.1101/2020.03.09.20033217",
                &[
                    "https://www.medrxiv.org/content/10.1101/2020.03.09.20033217v2.full.pdf",
                    "https://doi.org/10.1101%2F2020.03.09.20033217",
                    "https://www.medrxiv.org/content/10.1101/2020.03.09.20033217v1.full-text",
                ],
            ),
            (
                "doi:10.1371/journal.pone.0123456",
                &["https://journals.plos.org/plosone/article?id=10.1371/journal.pone.0123456"],
            ),
            (
                "doi:10.3389/fpsyg.2020.00001",
                &["https://www.frontiersin.org/articles/10.3389/fpsyg.2020.00001/full"],
            ),
        ] {
            for url in urls {
                assert_eq!(published_id(url).as_deref(), Some(id), "{url}");
            }
        }
        for url in [
            "https://arxiv.org/list/cs.AI/recent",
            "https://a.test/docs/10.15/release-notes",
            "https://a.test/v/10.1000",
        ] {
            assert_eq!(published_id(url), None, "{url}");
        }
    }
}
