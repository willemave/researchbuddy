//! Optional second look at citations (`SYNTHESIS_VERIFY_CITATIONS`): a fast model marks
//! statements that their cited passages do not support.

use anyhow::Result;
use serde::Deserialize;
use tracing::{info, warn};

use crate::llm::{build_citation_check_prompt, citation_check_schema, ModelTier};
use crate::pipeline::citations::{without_markers, SourceCatalog};
use crate::pipeline::synthesis::SynthesisCtx;
use crate::text::{format_source_cards, split_sentences};

pub const UNCONFIRMED_NOTE: &str = " *(citation not confirmed)*";

#[derive(Deserialize)]
struct CitationCheck {
    unsupported: Vec<usize>,
}

/// A cited sentence and where it ends in the report body.
struct Statement<'a> {
    text: &'a str,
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
    let numbered: Vec<String> = statements
        .iter()
        .enumerate()
        .map(|(idx, s)| format!("{}. {}", idx + 1, s.text))
        .collect();
    let mut cards = Vec::new();
    let mut listed: Vec<&str> = Vec::new();
    for id in statements.iter().flat_map(|s| &s.source_ids) {
        if let Some(card) = catalog.get(id).filter(|_| !listed.contains(&id.as_str())) {
            listed.push(id);
            cards.push(card.clone());
        }
    }
    let prompt = build_citation_check_prompt(&numbered.join("\n"), &format_source_cards(&cards));
    let check: CitationCheck = ctx
        .structured(
            "CitationCheck",
            prompt,
            citation_check_schema(),
            ModelTier::Fast,
        )
        .await?;
    Ok(check
        .unsupported
        .into_iter()
        .filter_map(|number| statements.get(number.checked_sub(1)?).map(|s| s.end))
        .collect())
}

fn cited_statements<'a>(body: &'a str, catalog: &SourceCatalog<'_>) -> Vec<Statement<'a>> {
    let mut statements: Vec<Statement<'a>> = Vec::new();
    let mut line_start = 0;
    for line in body.split_inclusive('\n') {
        let mut start = line_start;
        // Start of the sentence before this one, for citations written after the period.
        let mut previous: Option<usize> = None;
        for sentence in split_sentences(line) {
            let end = start + sentence.trim_end().len();
            let source_ids = catalog.ids_in(sentence);
            if !source_ids.is_empty() {
                let has_words = without_markers(sentence).chars().any(char::is_alphabetic);
                let from = if has_words {
                    start
                } else {
                    previous.unwrap_or(start)
                };
                statements.push(Statement {
                    text: body[from..end].trim(),
                    end,
                    source_ids,
                });
            }
            previous = Some(start);
            start += sentence.len();
        }
        line_start += line.len();
    }
    statements
}
