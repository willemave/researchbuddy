//! Token counting and conservative prompt budget estimation via `tiktoken-rs`.

use std::sync::OnceLock;

use tiktoken_rs::{o200k_base, CoreBPE};

const ESTIMATE_MARGIN: f64 = 0.10;
const ESTIMATE_FIXED_OVERHEAD: usize = 32;

fn bpe() -> &'static CoreBPE {
    static BPE: OnceLock<CoreBPE> = OnceLock::new();
    BPE.get_or_init(|| o200k_base().expect("failed to load o200k_base tokenizer"))
}

pub fn count_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    bpe().encode_with_special_tokens(text).len()
}

pub fn estimate_tokens(text: &str) -> usize {
    let raw = count_tokens(text);
    if raw == 0 {
        return 0;
    }
    let margin = (raw as f64 * ESTIMATE_MARGIN).ceil() as usize;
    raw + margin + ESTIMATE_FIXED_OVERHEAD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_zero_for_empty_and_adds_margin_otherwise() {
        assert_eq!(estimate_tokens(""), 0);
        let raw = count_tokens("Hello world, this is a token estimation check.");
        let est = estimate_tokens("Hello world, this is a token estimation check.");
        assert!(est > raw);
    }
}
