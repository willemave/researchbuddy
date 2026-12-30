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

/// Needs the author (with given name/initial) and publication month (`YYYY-MM`), so unrelated
/// pages or authors sharing a surname never collapse into one work.
fn title_author_key(hit: &SearchHit) -> Option<String> {
    let words = |text: &str| -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let title = words(hit.title.as_deref()?);
    let month = hit.published_date.as_deref().and_then(valid_year_month)?;
    let first_segment = hit.author.as_deref()?.split([';', '&']).next()?;
    let mut author = if let Some((left, right)) = first_segment.split_once(',') {
        let left_words = words(left);
        let right_words = words(right);
        if left_words.len() == 1 && !right_words.is_empty() {
            // `Last, First` format (e.g. `Smith, Ada`).
            vec![left_words[0].clone(), right_words[0].clone()]
        } else {
            // Comma-separated author list (e.g. `Ada Roe, Sam Poe`).
            left_words
        }
    } else {
        words(first_segment)
    };
    if title.len() < MIN_TITLE_WORDS || author.len() < 2 {
        return None;
    }
    author.sort_unstable();
    Some(format!(
        "{TITLE}{}|{}|{month}",
        title.join("-"),
        author.join("-")
    ))
}

fn valid_year_month(raw: &str) -> Option<&str> {
    let ym = raw.trim().get(..7)?;
    let b = ym.as_bytes();
    let is_digits = b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit);
    if !is_digits {
        return None;
    }
    let month: u8 = ym[5..7].parse().ok()?;
    (1..=12).contains(&month).then_some(ym)
}

pub(crate) fn is_published_key(key: &str) -> bool {
    key.starts_with(ARXIV) || key.starts_with(DOI)
}

pub(super) fn is_title_key(key: &str) -> bool {
    key.starts_with(TITLE)
}

/// Label for a group of results. A title match names a work only when it joined several URLs.
pub(super) fn work_id(keys: &[String], versions: usize) -> Option<String> {
    let published = keys.iter().find(|k| is_published_key(k));
    let by_title = keys.iter().find(|k| versions > 1 && is_title_key(k));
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

    #[test]
    fn title_author_key_requires_month_and_keeps_same_surname_authors_apart() {
        let hit = |author: &str, date: Option<&str>| SearchHit {
            url: "https://example.test/p".into(),
            title: Some("Five ways to grow tomatoes indoors".into()),
            author: Some(author.into()),
            published_date: date.map(str::to_owned),
            ..Default::default()
        };
        assert_eq!(title_author_key(&hit("Smith, Ada", None)), None);
        assert_eq!(title_author_key(&hit("Smith", Some("2026-03-01"))), None);
        let ada_last_first = title_author_key(&hit("Smith, Ada", Some("2026-03-01"))).unwrap();
        let ada_first_last = title_author_key(&hit("Ada Smith", Some("2026-03-19"))).unwrap();
        let bob = title_author_key(&hit("Smith, Bob", Some("2026-03-01"))).unwrap();
        assert_eq!(ada_last_first, ada_first_last);
        assert_ne!(ada_last_first, bob);
    }
}
