//! Pick the passages of a page that answer the question, on whole sentences and paragraphs.

use std::collections::{HashMap, HashSet};

use crate::text::distill::{is_noise, is_quantified, mentions_caveat};

/// Long paragraphs are split near this size so one of them cannot fill a whole source card.
const PASSAGE_TARGET_CHARS: usize = 600;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
/// The lane goal narrows the prompt, so its words count for less than the prompt's.
const GOAL_TERM_WEIGHT: f64 = 0.5;
const GAP_MARKER: &str = "[…]";

struct Passage {
    /// Nearest heading above the passage, so a kept passage still says what it is about.
    heading: Option<usize>,
    is_heading: bool,
    text: String,
}

/// The parts of `raw` most relevant to the prompt and lane goal, in page order.
pub fn distill_source_for_query(
    raw: &str,
    prompt: &str,
    lane_goal: &str,
    max_chars: usize,
) -> String {
    let passages = split_passages(raw, PASSAGE_TARGET_CHARS.min(max_chars / 2));
    let total: usize = passages.iter().map(|p| char_len(&p.text) + 2).sum();
    let chosen = if total <= max_chars {
        vec![true; passages.len()]
    } else {
        choose_passages(&passages, prompt, lane_goal, max_chars)
    };
    render(&passages, &chosen)
}

fn choose_passages(
    passages: &[Passage],
    prompt: &str,
    lane_goal: &str,
    max_chars: usize,
) -> Vec<bool> {
    let scores = bm25_scores(passages, prompt, lane_goal);
    let mut order: Vec<usize> = (0..passages.len())
        .filter(|&i| !passages[i].is_heading)
        .collect();
    // The sort is stable, so equal passages (including those with no match) keep page order.
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));

    let mut chosen = vec![false; passages.len()];
    let mut used = 0;
    for idx in order {
        let heading = passages[idx].heading.filter(|&h| !chosen[h]);
        let cost = |i: usize| char_len(&passages[i].text) + 2;
        // Every passage may need a gap marker before it.
        let needed = cost(idx) + heading.map_or(0, cost) + char_len(GAP_MARKER) + 2;
        if used + needed > max_chars {
            continue;
        }
        used += needed;
        chosen[idx] = true;
        if let Some(heading) = heading {
            chosen[heading] = true;
        }
    }
    chosen
}

fn render(passages: &[Passage], chosen: &[bool]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut skipped = false;
    for (passage, &keep) in passages.iter().zip(chosen) {
        if !keep {
            skipped = true;
            continue;
        }
        if skipped && !parts.is_empty() {
            parts.push(GAP_MARKER);
        }
        skipped = false;
        parts.push(&passage.text);
    }
    parts.join("\n\n")
}

fn split_passages(raw: &str, target_chars: usize) -> Vec<Passage> {
    let mut passages: Vec<Passage> = Vec::new();
    let mut seen = HashSet::new();
    let mut heading = None;
    for block in blocks(raw) {
        let is_heading = block.starts_with('#') && !block.contains('\n');
        for text in split_long_block(&block, target_chars) {
            if is_noise(&text) || !seen.insert(text.to_lowercase()) {
                continue;
            }
            if is_heading {
                heading = Some(passages.len());
            }
            passages.push(Passage {
                heading: heading.filter(|_| !is_heading),
                is_heading,
                text,
            });
        }
    }
    passages
}

/// Text separated by blank lines, with each Markdown heading on its own.
fn blocks(raw: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in raw.lines().map(str::trim_end) {
        let is_heading = line.starts_with('#');
        if (line.trim().is_empty() || is_heading) && !current.is_empty() {
            blocks.push(current.join("\n"));
            current.clear();
        }
        if is_heading {
            blocks.push(line.to_string());
        } else if !line.trim().is_empty() {
            current.push(line);
        }
    }
    if !current.is_empty() {
        blocks.push(current.join("\n"));
    }
    blocks
}

/// Split at line ends, then sentence ends, then spaces. Never inside a word.
fn split_long_block(block: &str, target_chars: usize) -> Vec<String> {
    if char_len(block) <= target_chars {
        return vec![block.trim().to_string()];
    }
    let mut pieces: Vec<&str> = Vec::new();
    for line in block.split_inclusive('\n') {
        for sentence in split_sentences(line) {
            if char_len(sentence) <= target_chars {
                pieces.push(sentence);
            } else {
                pieces.extend(sentence.split_inclusive(' '));
            }
        }
    }
    let mut out = Vec::new();
    let mut current = String::new();
    for piece in pieces {
        if !current.is_empty() && char_len(&current) + char_len(piece) > target_chars {
            out.push(current.trim().to_string());
            current.clear();
        }
        current.push_str(piece);
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

pub(crate) fn split_sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let next_is_space = chars.peek().is_some_and(|(_, c)| c.is_whitespace());
        let ends_sentence =
            matches!(ch, '。' | '！' | '？') || (matches!(ch, '.' | '!' | '?') && next_is_space);
        if ends_sentence {
            let end = idx + ch.len_utf8();
            out.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn bm25_scores(passages: &[Passage], prompt: &str, lane_goal: &str) -> Vec<f64> {
    let mut weights: HashMap<String, f64> = HashMap::new();
    for term in terms(lane_goal) {
        weights.insert(term, GOAL_TERM_WEIGHT);
    }
    for term in terms(prompt) {
        weights.insert(term, 1.0);
    }

    let docs: Vec<Vec<String>> = passages
        .iter()
        .map(|p| {
            let mut words = terms(&p.text);
            if let Some(heading) = p.heading {
                words.extend(terms(&passages[heading].text));
            }
            words
        })
        .collect();
    let count = docs.len().max(1) as f64;
    let average_len = docs.iter().map(Vec::len).sum::<usize>() as f64 / count;
    let mut containing: HashMap<&str, f64> = HashMap::new();
    for doc in &docs {
        for term in doc.iter().map(String::as_str).collect::<HashSet<_>>() {
            *containing.entry(term).or_default() += 1.0;
        }
    }

    passages
        .iter()
        .zip(&docs)
        .map(|(passage, doc)| {
            let mut frequency: HashMap<&str, f64> = HashMap::new();
            for term in doc {
                *frequency.entry(term).or_default() += 1.0;
            }
            let length_norm = 1.0 - BM25_B + BM25_B * doc.len() as f64 / average_len.max(1.0);
            // Sorted, because summing floats in map order would change ties between runs.
            let mut matched: Vec<(&str, f64)> = frequency
                .into_iter()
                .filter(|(term, _)| weights.contains_key(*term))
                .collect();
            matched.sort_by(|a, b| a.0.cmp(b.0));
            let relevance: f64 = matched
                .into_iter()
                .map(|(term, tf)| {
                    let df = containing[term];
                    let idf = (1.0 + (count - df + 0.5) / (df + 0.5)).ln();
                    weights[term] * idf * tf * (BM25_K1 + 1.0) / (tf + BM25_K1 * length_norm)
                })
                .sum();
            // Between equally relevant passages, prefer measurements and caveats.
            let mut boost = 1.0;
            if is_quantified(&passage.text) {
                boost += 0.15;
            }
            if mentions_caveat(&passage.text) {
                boost += 0.1;
            }
            relevance * boost
        })
        .collect()
}

/// Lowercase words with a light plural strip, so "bowls" matches "bowl".
fn terms(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2 || word.chars().any(|c| c.is_numeric()))
        .filter(|word| !STOP_WORDS.contains(word))
        .map(|word| match word.strip_suffix('s') {
            Some(stem) if stem.len() >= 3 && !stem.ends_with('s') => stem.to_string(),
            _ => word.to_string(),
        })
        .collect()
}

const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "are", "is", "of", "to", "in", "on", "at", "by", "an", "or", "it", "its",
    "as", "be", "with", "that", "this", "from", "was", "were", "what", "which", "how", "do",
    "does", "can", "you", "your", "we", "our", "their", "they", "has", "have", "had", "but", "not",
    "if", "than", "then", "about", "into", "will", "would", "should",
];

fn char_len(text: &str) -> usize {
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> String {
        let filler = "The company was founded in a small town and grew over many decades. ";
        format!(
            "# Dishwasher guide\n\n{}\n\n## Noise\n\nThe Bosch 800 measured 42 dB in the lab.\n\n## History\n\n{}\n\n## Racks\n\nWide bowls do not fit the lower rack, a common complaint.",
            filler.repeat(20),
            filler.repeat(3).replace("small", "large")
        )
    }

    #[test]
    fn keeps_the_passages_that_answer_the_question() {
        let noise = distill_source_for_query(&page(), "How loud is the Bosch 800 in dB?", "", 300);
        assert!(
            noise.contains("## Noise") && noise.contains("42 dB"),
            "{noise}"
        );
        let racks = distill_source_for_query(&page(), "Do bowls fit the lower rack?", "", 200);
        assert!(racks.contains("Wide bowls do not fit"), "{racks}");
        assert!(!racks.contains("42 dB"), "{racks}");
    }

    #[test]
    fn never_exceeds_the_limit_or_cuts_a_word() {
        let raw = page();
        let words: HashSet<&str> = raw.split_whitespace().collect();
        for max_chars in [80, 200, 700, 1500] {
            let out = distill_source_for_query(&raw, "Bosch 800 noise", "compare racks", max_chars);
            assert!(out.chars().count() <= max_chars, "{max_chars}: {out}");
            for word in out.split_whitespace().filter(|w| *w != GAP_MARKER) {
                assert!(words.contains(word), "cut word {word:?}");
            }
        }
        let one_line = "alpha beta gamma ".repeat(200);
        let out = distill_source_for_query(&one_line, "beta", "", 650);
        assert!(!out.is_empty() && out.ends_with(['a']));
    }

    #[test]
    fn short_pages_are_kept_whole_and_unmatched_pages_keep_their_opening() {
        assert_eq!(
            distill_source_for_query("One.\n\nTwo.", "x", "y", 100),
            "One.\n\nTwo."
        );
        let out = distill_source_for_query(&page(), "zebra", "giraffe", 700);
        assert!(out.contains("The company was founded"), "{out}");
    }
}
