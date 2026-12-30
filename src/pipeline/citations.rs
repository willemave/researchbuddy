//! Turn `[S#]` markers into links and build `## Sources` from exactly the sources cited.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use regex::{Captures, Regex};

use crate::domain::SourceCard;
use crate::retrieval::canonical_url;

/// Full titles are in the source list, so the text only needs enough to recognize one.
const INLINE_TITLE_MAX_CHARS: usize = 48;

/// Every source of a run by its `S#` id. All URLs in a report come from here.
pub struct SourceCatalog<'a> {
    by_id: HashMap<&'a str, &'a SourceCard>,
    id_by_url: HashMap<String, &'a str>,
}

/// Report text whose links all resolve, plus what was removed to get there.
#[derive(Debug, Default)]
pub struct BoundReport {
    pub markdown: String,
    /// In order of first citation.
    pub cited_ids: Vec<String>,
    pub unknown_ids: BTreeSet<String>,
    pub removed_urls: BTreeSet<String>,
}

/// Number the sources `S1..Sn`. Cards for the same URL share an id.
pub fn assign_source_ids<'a>(cards: impl IntoIterator<Item = &'a mut SourceCard>) {
    let mut ids: HashMap<String, String> = HashMap::new();
    for card in cards {
        let next = format!("S{}", ids.len() + 1);
        let id = ids.entry(url_key(&card.url)).or_insert(next);
        card.source_id = Some(id.clone());
    }
}

impl<'a> SourceCatalog<'a> {
    pub fn new(cards: impl IntoIterator<Item = &'a SourceCard>) -> Self {
        let mut catalog = Self {
            by_id: HashMap::new(),
            id_by_url: HashMap::new(),
        };
        for card in cards {
            if let Some(id) = card.source_id.as_deref() {
                catalog.by_id.entry(id).or_insert(card);
                catalog.id_by_url.entry(url_key(&card.url)).or_insert(id);
            }
        }
        catalog
    }

    pub fn get(&self, id: &str) -> Option<&'a SourceCard> {
        self.by_id.get(id).copied()
    }

    /// The known ids among `ids`, normalized, without repeats.
    pub fn known_ids(&self, ids: &[String]) -> Vec<String> {
        let mut known = Vec::new();
        for id in ids.iter().flat_map(|raw| parse_ids(raw)) {
            if self.by_id.contains_key(id.as_str()) && !known.contains(&id) {
                known.push(id);
            }
        }
        known
    }

    /// Known ids cited in `text`, without repeats.
    pub fn ids_in(&self, text: &str) -> Vec<String> {
        let groups: Vec<String> = marker_group_re()
            .find_iter(text)
            .map(|found| found.as_str().to_string())
            .collect();
        self.known_ids(&groups)
    }

    fn id_for_url(&self, url: &str) -> Option<&'a str> {
        self.id_by_url.get(&url_key(url)).copied()
    }
}

pub(crate) fn without_markers(text: &str) -> String {
    marker_group_re().replace_all(text, "").into_owned()
}

/// Byte end of a leading citation marker group at the start of `text`, if present.
pub(crate) fn leading_markers_prefix(text: &str) -> Option<usize> {
    let found = marker_group_re().find(text)?;
    (found.start() == 0).then_some(found.end())
}

/// Normalize catalog URLs into `[S#]` markers and remove non-catalog URLs once, before optional
/// verification and final binding.
pub(crate) fn normalize_urls_to_markers(
    body: &str,
    catalog: &SourceCatalog<'_>,
) -> (String, BTreeSet<String>) {
    let mut removed = BTreeSet::new();
    let normalized = urls_to_markers(body, catalog, &mut removed);
    (normalized, removed)
}

/// Link every known `[S#]` in `body`, drop unknown ids and URLs outside the catalog, and
/// append the matching source list.
pub fn bind_and_verify_citations(body: &str, catalog: &SourceCatalog<'_>) -> BoundReport {
    let mut report = BoundReport::default();
    let with_markers = urls_to_markers(body, catalog, &mut report.removed_urls);
    let linked = marker_group_re().replace_all(&with_markers, |found: &Captures<'_>| {
        let mut links = Vec::new();
        for id in parse_ids(&found[0]) {
            let Some(card) = catalog.get(&id) else {
                report.unknown_ids.insert(id);
                continue;
            };
            links.push(link(card, INLINE_TITLE_MAX_CHARS));
            if !report.cited_ids.contains(&id) {
                report.cited_ids.push(id);
            }
        }
        if links.is_empty() {
            String::new()
        } else {
            format!("{}({})", &found[1], links.join(", "))
        }
    });
    report.markdown = linked.trim_end().to_string();
    let sources = render_sources(&report.cited_ids, catalog);
    if !sources.is_empty() {
        report.markdown.push_str("\n\n");
        report.markdown.push_str(&sources);
    }
    report
}

/// Replace catalog URLs with their `[S#]` marker and remove all others, so that every link in
/// the final text is written by `link`.
fn urls_to_markers(
    body: &str,
    catalog: &SourceCatalog<'_>,
    removed: &mut BTreeSet<String>,
) -> String {
    let mut marker = |url: &str| match catalog.id_for_url(url) {
        Some(id) => format!("[{id}]"),
        None => {
            removed.insert(url.to_string());
            String::new()
        }
    };
    let unlinked = markdown_link_re().replace_all(body, |found: &Captures<'_>| {
        let label = &found[1];
        let dest = found
            .get(2)
            .or_else(|| found.get(3))
            .map_or("", |m| m.as_str())
            .trim();
        let cite = marker(dest);
        // `[S3](url)` and `[https://…](url)` have no words worth keeping.
        if !parse_ids(label).is_empty() || label.contains("://") || label.starts_with("//") {
            cite
        } else if cite.is_empty() {
            label.to_string()
        } else {
            format!("{label} {cite}")
        }
    });
    let mut out = String::new();
    let mut rest = unlinked.as_ref();
    while let Some(found) = bare_url_re().find(rest) {
        let mut url = found
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"', '*', '_']);
        while url.ends_with(')') && url.matches(')').count() > url.matches('(').count() {
            url = &url[..url.len() - 1];
        }
        let end = found.start() + url.len();
        let (before, mut after) = (&rest[..found.start()], &rest[end..]);
        let cite = marker(url);
        let before = match (before.strip_suffix('<'), after.strip_prefix('>')) {
            (Some(inner), Some(tail)) => {
                after = tail;
                inner
            }
            _ => before,
        };
        // Do not leave empty brackets where a URL was removed.
        let before = match (
            cite.is_empty(),
            before.strip_suffix('('),
            after.strip_prefix(')'),
        ) {
            (true, Some(inner), Some(tail)) => {
                after = tail;
                inner.trim_end()
            }
            _ => before,
        };
        out.push_str(before);
        out.push_str(&cite);
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `## Sources`, one entry per work, in order of first citation.
fn render_sources(cited_ids: &[String], catalog: &SourceCatalog<'_>) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut works: BTreeMap<&str, Vec<&SourceCard>> = BTreeMap::new();
    for id in cited_ids {
        let Some(card) = catalog.get(id) else {
            continue;
        };
        let work = card.work_id.as_deref().unwrap_or(id);
        let versions = works.entry(work).or_default();
        if versions.is_empty() {
            order.push(work);
        }
        versions.push(card);
    }
    if order.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## Sources".to_string(), String::new()];
    for work in order {
        let versions = &works[work];
        let links: Vec<String> = versions.iter().map(|card| link(card, usize::MAX)).collect();
        let first = versions[0];
        let mut details = vec![first.source_kind.clone()];
        if let Some(date) = versions.iter().find_map(|c| c.published_date.as_deref()) {
            details.push(format!("published {}", date.get(..10).unwrap_or(date)));
        }
        let lanes: BTreeSet<&str> = versions.iter().flat_map(|c| c.discovery_lanes()).collect();
        let lanes: Vec<&str> = lanes.into_iter().collect();
        details.push(format!("found by {}", lanes.join(", ")));
        lines.push(format!("- {} ({})", links.join(", "), details.join("; ")));
    }
    lines.join("\n")
}

fn link(card: &SourceCard, max_title_chars: usize) -> String {
    let title = card
        .title
        .as_deref()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        // A `|` would end the cell when a table row cites this source.
        .map(|t| t.replace(['[', ']'], "").replace('|', "–"))
        // A title that is itself an address would be a second, different URL.
        .filter(|t| !t.is_empty() && !t.contains("://"))
        .unwrap_or_else(|| host(&card.url));
    let title = shorten(&title, max_title_chars);
    let url = card
        .url
        .replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('|', "%7C");
    format!("[{title}]({url})")
}

/// Cut at a space, with "…". Text without spaces is cut at the limit.
fn shorten(title: &str, max_chars: usize) -> String {
    let Some((end, _)) = title.char_indices().nth(max_chars) else {
        return title.to_string();
    };
    let head = &title[..end];
    let head = head.rsplit_once(' ').map_or(head, |(words, _)| words);
    format!("{}…", head.trim_end_matches([' ', ',', '-', ':', '|']))
}

fn host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "source".to_string())
}

fn url_key(url: &str) -> String {
    let decoded = url
        .replace("%28", "(")
        .replace("%29", ")")
        .replace("%7C", "|");
    canonical_url(&decoded).unwrap_or(decoded)
}

/// Ids in `S3`, `[S3]`, `[S1, S4]` or `[S2-S5]`. Empty when the text holds anything else.
fn parse_ids(text: &str) -> Vec<String> {
    const MAX_RANGE: u32 = 20;
    if !only_ids_re().is_match(text) {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for found in id_or_range_re().captures_iter(text) {
        let Ok(start) = found[1].parse::<u32>() else {
            continue;
        };
        let end = found
            .get(2)
            .and_then(|m| m.as_str().parse::<u32>().ok())
            .filter(|end| (start..=start.saturating_add(MAX_RANGE)).contains(end))
            .unwrap_or(start);
        ids.extend((start..=end).map(|n| format!("S{n}")));
    }
    ids
}

macro_rules! regex_fn {
    ($name:ident, $pattern:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| Regex::new($pattern).expect("valid citation regex"))
        }
    };
}

// One or more adjacent markers, such as `[S1][S2]` or `([S1], [S2])`, with the space before.
fn marker_group_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let marker = r"\[[Ss]\d+(?:\s*[-–,;&]\s*[Ss]\d+)*\]";
        let group = format!(r"{marker}(?:\s*[,;]?\s*{marker})*");
        Regex::new(&format!(r"([ \t]*)(?:\({group}\)|{group})")).expect("valid citation regex")
    })
}

regex_fn!(
    only_ids_re,
    r"^[\s\[\](),;&–Ss\d-]*[Ss]\d+[\s\[\](),;&–Ss\d-]*$"
);
regex_fn!(id_or_range_re, r"[Ss](\d+)(?:\s*[-–]\s*[Ss](\d+))?");
regex_fn!(
    markdown_link_re,
    r#"!?\[([^\[\]]*)\]\(\s*(?:<([^<>]+)>|((?:[^\s()<>]|\([^\s()]*\))+))(?:\s+(?:"[^"]*"|'[^']*'))?\s*\)"#
);
regex_fn!(bare_url_re, r"(?i)https?://[^\s<>\[\]]+");

#[cfg(test)]
mod tests {
    use super::*;

    fn card(url: &str, title: &str) -> SourceCard {
        SourceCard {
            lane_name: "Noise".into(),
            lane_goal: "g".into(),
            url: url.into(),
            title: Some(title.into()),
            source_query: None,
            source_kind: "web".into(),
            distilled_text: "t".into(),
            relevance_score: 50,
            discoveries: vec![],
            published_date: Some("2026-03-04T00:00:00Z".into()),
            work_id: None,
            source_id: None,
        }
    }

    fn cards() -> Vec<SourceCard> {
        let mut cards = vec![
            card("https://a.test/one", "One"),
            card("https://b.test/wiki/Two_(film)", "Two [film]"),
            card("https://a.test/one?utm_source=x", "One again"),
            card("https://c.test/three", "https://c.test/three"),
        ];
        assign_source_ids(&mut cards);
        cards
    }

    fn urls(text: &str) -> BTreeSet<String> {
        Regex::new(r"\]\((https?://[^)\s]+)\)|(https?://[^)\s]+)")
            .unwrap()
            .captures_iter(text)
            .map(|c| c.get(1).or(c.get(2)).unwrap().as_str().to_string())
            .collect()
    }

    #[test]
    fn numbers_sources_and_shares_ids_between_copies_of_a_url() {
        let ids: Vec<_> = cards().into_iter().map(|c| c.source_id.unwrap()).collect();
        assert_eq!(ids, ["S1", "S2", "S1", "S3"]);
    }

    #[test]
    fn body_links_and_source_list_always_match_the_catalog() {
        let cards = cards();
        let catalog = SourceCatalog::new(&cards);
        let body = "Quiet [S1][S2]. Loud (see [S9]). Mixed [S1, S7]. Ranged [S1-S3]. \
            Linked [the test](https://a.test/one#x) and [made up](https://fake.test/x). \
            Bare https://b.test/wiki/Two_(film), <https://c.test/three> and (https://fake.test/y). \
            Call main() as usual.";
        let report = bind_and_verify_citations(body, &catalog);
        let (text, sources) = report.markdown.split_once("\n\n## Sources").unwrap();
        assert_eq!(urls(text), urls(sources));
        assert_eq!(urls(text).len(), 3);
        assert_eq!(report.cited_ids, ["S1", "S2", "S3"]);
        assert_eq!(report.unknown_ids, ["S7", "S9"].map(String::from).into());
        assert_eq!(report.removed_urls.len(), 2);
        assert!(text.contains(
            "([One](https://a.test/one), [Two film](https://b.test/wiki/Two_%28film%29))"
        ));
        assert!(
            text.contains("made up.") && text.contains("main()"),
            "{text}"
        );
        assert!(
            !text.contains("[S") && !text.contains("fake.test"),
            "{text}"
        );
        assert!(sources.contains("published 2026-03-04"));
    }

    #[test]
    fn versions_of_one_work_share_a_source_entry() {
        let mut cards = cards();
        cards[0].work_id = Some("arxiv:1".into());
        cards[1].work_id = Some("arxiv:1".into());
        let report = bind_and_verify_citations("A [S1]. B [S2].", &SourceCatalog::new(&cards));
        let sources = report.markdown.split_once("## Sources").unwrap().1;
        assert_eq!(sources.lines().filter(|l| l.starts_with("- ")).count(), 1);
    }

    #[test]
    fn long_titles_are_short_in_text_and_full_in_the_source_list() {
        let title = "Taiwan Semiconductor Manufacturing Company Limited Third Quarter Report";
        let mut cards = vec![card("https://a.test/1", title)];
        assign_source_ids(&mut cards);
        let report = bind_and_verify_citations("Up 5% [S1].", &SourceCatalog::new(&cards));
        let (text, sources) = report.markdown.split_once("## Sources").unwrap();
        assert!(
            text.contains("[Taiwan Semiconductor Manufacturing Company…]"),
            "{text}"
        );
        assert!(sources.contains(title));
    }

    #[test]
    fn a_title_with_pipes_does_not_split_a_table_row() {
        let mut cards = vec![card(
            "https://a.test/1?q=a|b",
            "Best Dishwashers | Wirecutter",
        )];
        assign_source_ids(&mut cards);
        let table = "| Model | Noise |\n|---|---|\n| Bosch 800 | 42 dB [S1] |";
        let report = bind_and_verify_citations(table, &SourceCatalog::new(&cards));
        let row = report.markdown.lines().nth(2).unwrap();
        assert_eq!(row.matches('|').count(), 3, "{row}");
        assert!(row.contains("Best Dishwashers – Wirecutter"));
    }

    #[test]
    fn a_report_without_citations_has_no_source_list() {
        let cards = cards();
        let report = bind_and_verify_citations("Nothing cited.", &SourceCatalog::new(&cards));
        assert_eq!(report.markdown, "Nothing cited.");
    }

    #[test]
    fn strips_uppercase_scheme_relative_and_non_http_markdown_links() {
        let cards = cards();
        let catalog = SourceCatalog::new(&cards);
        let body = "Catalog [valid](HTTPS://a.test/one). \
            Bad [upper](HTTPS://evil.test/x), [proto](//evil.test/y), \
            [js](javascript:alert(1)), [mail](mailto:a@b.test), \
            bare HTTPS://evil.test/bare and <HTTP://evil.test/angle>.";
        let report = bind_and_verify_citations(body, &catalog);
        let (text, sources) = report.markdown.split_once("\n\n## Sources").unwrap();

        assert_eq!(report.cited_ids, ["S1"]);
        assert_eq!(
            report.removed_urls,
            [
                "HTTPS://evil.test/x",
                "//evil.test/y",
                "javascript:alert(1)",
                "mailto:a@b.test",
                "HTTPS://evil.test/bare",
                "HTTP://evil.test/angle",
            ]
            .map(String::from)
            .into()
        );
        // Visible link labels survive while uncataloged destinations are removed.
        for label in ["valid", "upper", "proto", "js", "mail"] {
            assert!(text.contains(label), "missing label {label} in {text}");
        }
        for bad in ["evil.test", "javascript:", "mailto:"] {
            assert!(
                !report.markdown.contains(bad),
                "leaked {bad} in {}",
                report.markdown
            );
        }
        // Independent check: every Markdown link destination in the output belongs to the catalog.
        let any_md_link = Regex::new(r"\]\(([^)]+)\)").unwrap();
        let catalog_urls: BTreeSet<String> = cards.iter().map(|c| url_key(&c.url)).collect();
        for cap in any_md_link.captures_iter(&report.markdown) {
            let dest = &cap[1];
            assert!(
                catalog_urls.contains(&url_key(dest)),
                "non-catalog destination survived: {dest}"
            );
        }
        assert_eq!(urls(text), urls(sources));
    }
}
