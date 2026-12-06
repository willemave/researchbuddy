//! Fast semantic/lexical dedupe and Maximal Marginal Relevance (MMR) ranking.
//!
//! Uses sparse L2-normalized word + bigram + character trigram vectors with IDF weighting
//! and protected-token material-delta guards so deduplication is instantaneous, deterministic,
//! and requires zero model downloads.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

fn protected_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:\d{2,4}[a-z0-9-]*|[a-z]+[0-9][a-z0-9-]*|vs|versus|compare|comparison|review|reviews|reddit|forum|blog|youtube|podcast|interview|problem|problems|issue|issues|complaint|complaints|failure|failures|reliability|durability|battery|noise|quiet|loud|warranty|return|new|old|latest|best|worst|near|local|cheap|premium|budget|under|over|with|without|for|against|not)\b",
        )
        .expect("valid protected token regex")
    })
}

pub fn normalize_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub fn has_material_delta(left: &str, right: &str) -> bool {
    let left_tokens = material_guard_tokens(left);
    let right_tokens = material_guard_tokens(right);
    left_tokens != right_tokens
}

fn material_guard_tokens(value: &str) -> HashSet<String> {
    let normalized = normalize_text(value);
    protected_token_re()
        .find_iter(&normalized)
        .map(|m| m.as_str().to_ascii_lowercase())
        .collect()
}

type SparseVec = HashMap<u64, f64>;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn extract_features(normalized: &str) -> HashMap<u64, f64> {
    let mut tf: HashMap<u64, f64> = HashMap::new();
    let words: Vec<&str> = normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();

    for w in &words {
        let key = fnv1a_64(format!("w:{w}").as_bytes());
        *tf.entry(key).or_insert(0.0) += 2.0;
    }
    for pair in words.windows(2) {
        let key = fnv1a_64(format!("b:{}_{}", pair[0], pair[1]).as_bytes());
        *tf.entry(key).or_insert(0.0) += 1.5;
    }

    // Character 3-grams catch morphological variants ("review"/"reviews", "quiet"/"quietest").
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() >= 3 {
        let mut buf = String::with_capacity(16);
        for tri in chars.windows(3) {
            buf.clear();
            buf.push_str("c:");
            buf.extend(tri);
            let key = fnv1a_64(buf.as_bytes());
            *tf.entry(key).or_insert(0.0) += 0.6;
        }
    }
    tf
}

fn build_tfidf_vectors(normalized_texts: &[String]) -> Vec<SparseVec> {
    let n = normalized_texts.len();
    if n == 0 {
        return Vec::new();
    }

    let raw_tfs: Vec<HashMap<u64, f64>> = normalized_texts
        .iter()
        .map(|t| extract_features(t))
        .collect();

    let mut df: HashMap<u64, usize> = HashMap::new();
    for tf in &raw_tfs {
        for &feat in tf.keys() {
            *df.entry(feat).or_insert(0) += 1;
        }
    }

    raw_tfs
        .into_iter()
        .map(|tf| {
            let mut vec: SparseVec = HashMap::with_capacity(tf.len());
            let mut norm_sq = 0.0;
            for (feat, freq) in tf {
                let doc_freq = *df.get(&feat).unwrap_or(&1) as f64;
                let idf = ((n as f64 + 1.0) / (doc_freq + 1.0)).ln() + 1.0;
                let w = (1.0 + freq.ln()) * idf;
                norm_sq += w * w;
                vec.insert(feat, w);
            }
            let norm = norm_sq.sqrt();
            if norm > 0.0 {
                for w in vec.values_mut() {
                    *w /= norm;
                }
            }
            vec
        })
        .collect()
}

fn sparse_cosine(a: &SparseVec, b: &SparseVec) -> f64 {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut sum = 0.0;
    for (k, &v) in small {
        if let Some(&other) = large.get(k) {
            sum += v * other;
        }
    }
    sum.clamp(0.0, 1.0)
}

pub fn cluster_texts_by_similarity(
    texts: &[String],
    similarity_threshold: f64,
    enabled: bool,
) -> Vec<Vec<usize>> {
    if texts.is_empty() {
        return Vec::new();
    }

    let normalized: Vec<String> = texts.iter().map(|t| normalize_text(t)).collect();
    let mut exact_order: Vec<String> = Vec::new();
    let mut exact_map: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, text) in normalized.iter().enumerate() {
        if !exact_map.contains_key(text) {
            exact_order.push(text.clone());
        }
        exact_map.entry(text.clone()).or_default().push(idx);
    }

    if !enabled || exact_order.len() <= 1 {
        return exact_order
            .into_iter()
            .filter_map(|k| exact_map.remove(&k))
            .collect();
    }

    let vectors = build_tfidf_vectors(&exact_order);
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    let mut rep_positions: Vec<usize> = Vec::new();

    for (pos, text) in exact_order.iter().enumerate() {
        let mut best_cluster: Option<usize> = None;
        let mut best_sim = -1.0_f64;

        for (cluster_idx, &rep_pos) in rep_positions.iter().enumerate() {
            let sim = sparse_cosine(&vectors[pos], &vectors[rep_pos]);
            if sim < similarity_threshold {
                continue;
            }
            if has_material_delta(text, &exact_order[rep_pos]) {
                continue;
            }
            if sim > best_sim {
                best_sim = sim;
                best_cluster = Some(cluster_idx);
            }
        }

        let target_indices = exact_map.get(text).cloned().unwrap_or_default();
        match best_cluster {
            Some(c_idx) => clusters[c_idx].extend(target_indices),
            None => {
                clusters.push(target_indices);
                rep_positions.push(pos);
            }
        }
    }

    for cluster in &mut clusters {
        cluster.sort_unstable();
    }
    clusters
}

pub fn dedupe_items_by_text<T, F, S>(
    items: Vec<T>,
    text_getter: F,
    similarity_threshold: f64,
    enabled: bool,
    utility_scorer: Option<S>,
    max_items: Option<usize>,
) -> Vec<T>
where
    F: Fn(&T) -> String,
    S: Fn(&T) -> f64,
{
    if items.len() <= 1 {
        return items;
    }

    let texts: Vec<String> = items.iter().map(&text_getter).collect();
    let clusters = cluster_texts_by_similarity(&texts, similarity_threshold, enabled);
    if clusters.is_empty() {
        return items;
    }

    let mut chosen_indices: Vec<usize> = clusters
        .into_iter()
        .filter_map(|cluster| {
            if let Some(ref scorer) = utility_scorer {
                cluster.into_iter().max_by(|&a, &b| {
                    scorer(&items[a])
                        .partial_cmp(&scorer(&items[b]))
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.cmp(&a))
                })
            } else {
                cluster.into_iter().min()
            }
        })
        .collect();

    chosen_indices.sort_unstable();
    let chosen_set: HashSet<usize> = chosen_indices.into_iter().collect();

    let mut out: Vec<T> = items
        .into_iter()
        .enumerate()
        .filter(|(idx, _)| chosen_set.contains(idx))
        .map(|(_, item)| item)
        .collect();

    if let Some(limit) = max_items {
        out.truncate(limit);
    }
    out
}

pub fn mmr_rank_texts(
    texts: &[String],
    relevance_scores: &[f64],
    lambda_mult: f64,
    enabled: bool,
) -> Vec<usize> {
    let n = texts.len();
    if n <= 1 {
        return (0..n).collect();
    }
    assert_eq!(n, relevance_scores.len());

    if !enabled {
        let mut idxs: Vec<usize> = (0..n).collect();
        idxs.sort_by(|&a, &b| {
            relevance_scores[b]
                .partial_cmp(&relevance_scores[a])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| texts[b].len().cmp(&texts[a].len()))
        });
        return idxs;
    }

    let normalized: Vec<String> = texts.iter().map(|t| normalize_text(t)).collect();
    let vectors = build_tfidf_vectors(&normalized);

    let max_rel = relevance_scores.iter().copied().fold(0.0_f64, f64::max);
    let scale = if max_rel > 0.0 { max_rel } else { 1.0 };
    let norm_rel: Vec<f64> = relevance_scores.iter().map(|&s| s / scale).collect();

    let mut selected: Vec<usize> = Vec::with_capacity(n);
    let mut remaining: Vec<usize> = (0..n).collect();

    while !remaining.is_empty() {
        let best_pos = if selected.is_empty() {
            remaining
                .iter()
                .enumerate()
                .max_by(|(_, &a), (_, &b)| {
                    norm_rel[a]
                        .partial_cmp(&norm_rel[b])
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| texts[a].len().cmp(&texts[b].len()))
                })
                .map(|(p, _)| p)
                .unwrap_or(0)
        } else {
            remaining
                .iter()
                .enumerate()
                .max_by(|(_, &a), (_, &b)| {
                    let score_a = mmr_score(a, &selected, &vectors, &norm_rel, lambda_mult);
                    let score_b = mmr_score(b, &selected, &vectors, &norm_rel, lambda_mult);
                    score_a
                        .partial_cmp(&score_b)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| {
                            norm_rel[a]
                                .partial_cmp(&norm_rel[b])
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                })
                .map(|(p, _)| p)
                .unwrap_or(0)
        };

        let chosen = remaining.swap_remove(best_pos);
        selected.push(chosen);
    }

    selected
}

fn mmr_score(
    idx: usize,
    selected: &[usize],
    vectors: &[SparseVec],
    norm_rel: &[f64],
    lambda_mult: f64,
) -> f64 {
    let novelty_penalty = selected
        .iter()
        .map(|&other| sparse_cosine(&vectors[idx], &vectors[other]))
        .fold(0.0_f64, f64::max);
    (lambda_mult * norm_rel[idx]) - ((1.0 - lambda_mult) * novelty_penalty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_distinct_models_and_years_during_dedupe() {
        assert!(has_material_delta(
            "bosch 800 dishwasher 2025",
            "bosch 800 dishwasher 2026"
        ));
        assert!(has_material_delta(
            "sony wh1000xm5 reddit",
            "sony wh1000xm5 youtube"
        ));
    }

    #[test]
    fn mmr_promotes_diverse_card_above_near_duplicate() {
        let texts = vec![
            "Bosch 800 dishwasher runs at 42 dB and dries plastics well with CrystalDry".into(),
            "Bosch 800 dishwasher runs at 42 dB and dries plastic dishes well using CrystalDry"
                .into(),
            "Miele G7000 AutoOpen drying reliability warranty service cost in US cities".into(),
        ];
        let scores = vec![90.0, 88.0, 82.0];
        let order = mmr_rank_texts(&texts, &scores, 0.65, true);
        assert_eq!(order[0], 0);
        assert_eq!(order[1], 2);
    }
}
