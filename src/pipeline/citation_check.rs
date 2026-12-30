//! Optional second look at citations (`SYNTHESIS_VERIFY_CITATIONS`): a fast model marks
//! statements that their cited passages do not support.

use anyhow::Result;
use serde::Deserialize;
use tracing::{info, warn};

use crate::domain::SourceCard;
use crate::llm::{build_citation_check_prompt, citation_check_schema, ModelTier};
use crate::pipeline::citations::{leading_markers_prefix, without_markers, SourceCatalog};
use crate::pipeline::synthesis::SynthesisCtx;
use crate::text::{estimate_tokens, format_source_cards, split_sentences};

pub const UNCONFIRMED_NOTE: &str = " *(citation not confirmed)*";

#[derive(Deserialize)]
struct CitationCheck {
    unsupported: Vec<usize>,
}

/// A cited sentence and where it ends in the report body.
#[derive(Debug, PartialEq, Eq)]
struct Statement<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    source_ids: Vec<String>,
}

/// Mark unsupported statements in `body`. A failed check leaves the report as it was.
pub(crate) async fn flag_unsupported_citations(
    ctx: SynthesisCtx<'_>,
    body: String,
    catalog: &SourceCatalog<'_>,
) -> String {
    match find_unsupported(ctx, &body, catalog).await {
        Ok(mut ends) => {
            info!("Citation check marked {} statements", ends.len());
            ends.sort_unstable();
            ends.dedup();
            let mut marked = body;
            for end in ends.into_iter().rev() {
                marked.insert_str(end, UNCONFIRMED_NOTE);
            }
            marked
        }
        Err(err) => {
            warn!("Citation check failed, so citations are unchecked: {err:#}");
            body
        }
    }
}

async fn find_unsupported(
    ctx: SynthesisCtx<'_>,
    body: &str,
    catalog: &SourceCatalog<'_>,
) -> Result<Vec<usize>> {
    let statements = cited_statements(body, catalog);
    if statements.is_empty() {
        return Ok(Vec::new());
    }
    let hard_max = ctx.settings.synthesis_merge_hard_max_tokens;
    let batches = batch_statements(&statements, catalog, hard_max);
    let mut unsupported_ends = Vec::new();
    for batch in batches {
        let prompt = build_batch_prompt(&batch, catalog);
        let check: CitationCheck = ctx
            .structured(
                "CitationCheck",
                prompt,
                citation_check_schema(),
                ModelTier::Fast,
            )
            .await?;
        unsupported_ends.extend(
            check
                .unsupported
                .into_iter()
                .filter_map(|number| batch.get(number.checked_sub(1)?).map(|s| s.end)),
        );
    }
    Ok(unsupported_ends)
}

fn build_batch_prompt(batch: &[&Statement<'_>], catalog: &SourceCatalog<'_>) -> String {
    let numbered: Vec<String> = batch
        .iter()
        .enumerate()
        .map(|(idx, s)| format!("{}. {}", idx + 1, s.text))
        .collect();
    let mut cards: Vec<SourceCard> = Vec::new();
    let mut listed: Vec<&str> = Vec::new();
    for id in batch.iter().flat_map(|s| &s.source_ids) {
        if let Some(card) = catalog.get(id).filter(|_| !listed.contains(&id.as_str())) {
            listed.push(id);
            cards.push(card.clone());
        }
    }
    build_citation_check_prompt(&numbered.join("\n"), &format_source_cards(&cards))
}

/// Split statements into prompt batches that each fit inside `hard_max_tokens`.
fn batch_statements<'a>(
    statements: &'a [Statement<'a>],
    catalog: &SourceCatalog<'_>,
    hard_max_tokens: usize,
) -> Vec<Vec<&'a Statement<'a>>> {
    let mut batches: Vec<Vec<&'a Statement<'a>>> = Vec::new();
    let mut current: Vec<&'a Statement<'a>> = Vec::new();
    for stmt in statements {
        let mut candidate = current.clone();
        candidate.push(stmt);
        if estimate_tokens(&build_batch_prompt(&candidate, catalog)) <= hard_max_tokens {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            batches.push(std::mem::take(&mut current));
        }
        let single = vec![stmt];
        if estimate_tokens(&build_batch_prompt(&single, catalog)) <= hard_max_tokens {
            current = single;
        } else {
            warn!(
                "Skipping citation verification for one statement whose cited cards exceed the {} token limit",
                hard_max_tokens
            );
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn cited_statements<'a>(body: &'a str, catalog: &SourceCatalog<'_>) -> Vec<Statement<'a>> {
    let mut statements: Vec<Statement<'a>> = Vec::new();
    let mut line_start = 0;
    for line in body.split_inclusive('\n') {
        let mut start = line_start;
        // Byte start of the preceding statement on this line, for citations written after `. `.
        let mut previous_start: Option<usize> = None;
        for sentence in split_sentences(line) {
            let sentence_end = start + sentence.len();
            let mut rest_start = start;

            // Attach trailing markers that ended up at the start of the next sentence
            // (e.g., "First. [S1] Second. [S2]") back to the preceding statement.
            if let Some(prev) = previous_start {
                if let Some(prefix_len) = leading_markers_prefix(sentence) {
                    let prefix_end = start + prefix_len;
                    let leading_ids = catalog.ids_in(&body[start..prefix_end]);
                    if !leading_ids.is_empty() {
                        if let Some(last) = statements.last_mut().filter(|s| s.start == prev) {
                            last.end = prefix_end;
                            last.text = body[prev..prefix_end].trim();
                            for id in leading_ids {
                                if !last.source_ids.contains(&id) {
                                    last.source_ids.push(id);
                                }
                            }
                        } else {
                            statements.push(Statement {
                                text: body[prev..prefix_end].trim(),
                                start: prev,
                                end: prefix_end,
                                source_ids: leading_ids,
                            });
                        }
                    }
                    rest_start = prefix_end;
                }
            }

            let trimmed_rest = body[rest_start..sentence_end].trim_start();
            let cur_start = sentence_end - trimmed_rest.len();
            let cur_end = cur_start + trimmed_rest.trim_end().len();
            if cur_start < cur_end {
                let slice = &body[cur_start..cur_end];
                let source_ids = catalog.ids_in(slice);
                if !source_ids.is_empty() {
                    let has_words = without_markers(slice).chars().any(char::is_alphabetic);
                    let from = if has_words {
                        cur_start
                    } else {
                        previous_start.unwrap_or(cur_start)
                    };
                    statements.push(Statement {
                        text: body[from..cur_end].trim(),
                        start: from,
                        end: cur_end,
                        source_ids,
                    });
                }
                previous_start = Some(cur_start);
            }
            start = sentence_end;
        }
        line_start += line.len();
    }
    statements
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::citations::assign_source_ids;

    fn sample_cards() -> Vec<SourceCard> {
        let mut cards = vec![
            SourceCard {
                lane_name: "L".into(),
                lane_goal: "g".into(),
                url: "https://a.test/1".into(),
                title: Some("One".into()),
                source_query: None,
                source_kind: "web".into(),
                distilled_text: "Measured 42 dB. ".repeat(40),
                relevance_score: 90,
                discoveries: vec![],
                published_date: None,
                work_id: None,
                source_id: None,
            },
            SourceCard {
                lane_name: "L".into(),
                lane_goal: "g".into(),
                url: "https://b.test/2".into(),
                title: Some("Two".into()),
                source_query: None,
                source_kind: "web".into(),
                distilled_text: "Two year warranty. ".repeat(40),
                relevance_score: 90,
                discoveries: vec![],
                published_date: None,
                work_id: None,
                source_id: None,
            },
        ];
        assign_source_ids(&mut cards);
        cards
    }

    #[test]
    fn trailing_citations_attach_to_the_preceding_sentence() {
        let cards = sample_cards();
        let catalog = SourceCatalog::new(&cards);
        let body = "First. [S1] Second. [S2]";
        let statements = cited_statements(body, &catalog);
        let pairs: Vec<(&str, &[String])> = statements
            .iter()
            .map(|s| (s.text, s.source_ids.as_slice()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("First. [S1]", &["S1".to_string()][..]),
                ("Second. [S2]", &["S2".to_string()][..]),
            ]
        );
    }

    #[test]
    fn citation_check_splits_statements_into_bounded_batches() {
        let cards = sample_cards();
        let catalog = SourceCatalog::new(&cards);
        let body = "First. [S1] Second. [S2]";
        let statements = cited_statements(body, &catalog);
        let one_stmt_tokens = estimate_tokens(&build_batch_prompt(&[&statements[0]], &catalog));
        let both_tokens = estimate_tokens(&build_batch_prompt(
            &[&statements[0], &statements[1]],
            &catalog,
        ));
        assert!(both_tokens > one_stmt_tokens);
        let batches = batch_statements(&statements, &catalog, one_stmt_tokens + 5);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0][0].text, "First. [S1]");
        assert_eq!(batches[1][0].text, "Second. [S2]");
    }
}
