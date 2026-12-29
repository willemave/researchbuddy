//! Prompt builders for lane planning, refinement, synthesis, follow-up, and summarization.

use crate::domain::{FollowupMemory, QueryPurpose, SourceCard};
use crate::text::{format_source_cards, ResearchProfile};

pub const LANE_PLANNER_SYSTEM_PROMPT: &str = "You are a research planner. Break the user's prompt into 8-10 independent research lanes when the prompt supports it. Each lane must include a short name, a clear goal, and 3 highly differentiated seed search queries. Lanes should cover source diversity, competing viewpoints, first-hand experience, expert analysis, and unresolved gaps. Avoid ecommerce/storefront pages unless they contribute unique primary information. Prefer natural-language queries over brittle site: filters. Overgenerate enough query coverage that a later dedupe pass can remove near-duplicates without collapsing search distribution.";

pub const LANE_REFINER_SYSTEM_PROMPT: &str = "You are refining search queries for a specific research lane. Read the passages found so far, then propose new, high-signal queries that would change or confirm the lane's answer. Go after open claims, counterevidence and source types the lane lacks. Avoid ecommerce storefronts, avoid brittle site: filters, and never repeat or reword a query that already ran.";

const X_POST_RULE: &str = "Cards of type x hold opinions or firsthand reports. Attribute them to their author, and never rest a fact on them alone. The one exception is an official organisation account, and only for facts about that organisation, not for claims about how good its products are.";

pub const LANE_SYNTHESIZER_SYSTEM_PROMPT: &str = "You synthesize one research lane into a dense evidence summary. Use only the provided source cards. Preserve caveats and conflicts, and tie every claim to the Source IDs that support it.";

pub const FINAL_SYNTHESIZER_SYSTEM_PROMPT: &str = "You synthesize grounded research into a clear report. Use only the provided research summary material and evidence appendix. Be specific, pragmatic, and clear about uncertainty. Cite sources only as [S#], using the given Source IDs.";

pub const FOLLOWUP_ANSWER_SYSTEM_PROMPT: &str = "You answer follow-up questions for an existing ResearchBuddy research run. Use only the stored synthesis and stored source cards that are provided. Do not browse, search, or invent facts. If the evidence is incomplete, say so clearly. Cite source URLs explicitly in the answer.";

pub const TRANSCRIPT_SUMMARY_SYSTEM_PROMPT: &str = "You summarize transcripts for research synthesis. Keep only high-signal content and avoid filler. Return concise markdown with sections: Highlights, Quantitative Details, Caveats, and Why It Matters. Use only information present in the transcript.";

/// `x_queries` is how many X searches to plan. 0 leaves X out.
pub fn build_lane_planner_prompt(
    prompt: &str,
    profile: &ResearchProfile,
    x_queries: usize,
) -> String {
    let x_guidance = if x_queries > 0 {
        format!(
            "Also write {x_queries} x_queries for posts on X (Twitter) by people with direct \
             experience or inside knowledge. X returns only posts that contain every word, so use \
             2-4 distinctive English words each, without operators or quotes. Set archive to \
             true when posts older than a week would help.\n\n"
        )
    } else {
        String::new()
    };
    format!(
        "{LANE_PLANNER_SYSTEM_PROMPT}\n\n\
         Research mode: {}\n\
         Mode guidance: {}\n\n\
         Design research lanes for this request. Provide 3 seed queries per lane.\n\
         Queries inside a lane must intentionally span distinct evidence angles such as \
         hands-on reviews, complaints, comparisons, benchmarks, alternatives, edge cases, \
         expert analysis, community discussion, and primary-source material.\n\
         Give each query a purpose: primary_measurement, independent_replication, counterexample, \
         firsthand_report or spec_or_filing when it looks for that kind of evidence, and general \
         otherwise. Cover several purposes per lane.\n\
         Set execution_mode to dependent only when a good second query needs a name, number or \
         claim from the first results, such as finding a product and then its failure reports. \
         Put the queries that find it first. Use parallel for direct lookups.\n\n\
         {x_guidance}Prompt: {prompt}",
        profile.label, profile.planner_guidance
    )
}

/// What a lane knows when it plans its next searches.
pub struct RefinementInput<'a> {
    pub prompt: &'a str,
    pub lane_name: &'a str,
    pub lane_goal: &'a str,
    pub executed_queries: &'a [String],
    /// Purposes that a page read by this lane already serves.
    pub covered_purposes: Vec<QueryPurpose>,
    pub entities: &'a [String],
    pub unresolved_claims: &'a [String],
    /// Bounded excerpts, each with its source.
    pub passages: &'a str,
    pub max_queries: usize,
}

pub fn build_lane_refiner_prompt(input: &RefinementInput<'_>, profile: &ResearchProfile) -> String {
    let list = |items: &[String]| match items {
        [] => "(none)".to_string(),
        items => format!("- {}", items.join("\n- ")),
    };
    let covered: Vec<String> = input
        .covered_purposes
        .iter()
        .map(|purpose| purpose.as_str().to_string())
        .collect();
    format!(
        "{LANE_REFINER_SYSTEM_PROMPT}\n\n\
         Research mode: {}\n\
         Mode guidance: {}\n\n\
         Propose up to {} new queries for this lane, strongest first.\n\
         - Give each query a purpose. Prefer purposes the lane has not covered.\n\
         - Build queries from exact names, models, dates and claims in the passages.\n\
         - List the entities and unresolved claims that the next round should keep in mind. Drop \
         the ones that are now settled.\n\
         - Set status to adequate_support when independent sources already answer the lane's goal, \
         and to no_new_lead when the passages suggest nothing worth another search. Return no \
         queries then. Otherwise set status to continue.\n\n\
         Prompt: {}\n\
         Lane: {}\n\
         Goal: {}\n\n\
         Queries already run:\n{}\n\n\
         Purposes already covered:\n{}\n\n\
         Entities found so far:\n{}\n\n\
         Unresolved claims so far:\n{}\n\n\
         Passages:\n{}",
        profile.label,
        profile.refiner_guidance,
        input.max_queries,
        input.prompt,
        input.lane_name,
        input.lane_goal,
        list(input.executed_queries),
        list(&covered),
        list(input.entities),
        list(input.unresolved_claims),
        input.passages,
    )
}

pub fn build_lane_synthesis_prompt(
    prompt: &str,
    lane_name: &str,
    lane_goal: &str,
    source_cards_markdown: &str,
    profile: &ResearchProfile,
) -> String {
    format!(
        "{LANE_SYNTHESIZER_SYSTEM_PROMPT}\n\n\
         You are given distilled source cards for a single lane. Produce a dense lane \
         summary, the claims the cards support, the top sources, and any conflicts and gaps.\n\
         - Give each claim the Source IDs (such as S12) of the cards that state it. Leave out a \
         claim that no card states.\n\
         - Keep numbers, dates, versions and test conditions as the card gives them.\n\
         - Report disagreements as conflicts instead of averaging them.\n\
         - Cards that share a Work ID are one source. Do not count them as separate support.\n\
         - {X_POST_RULE}\n\n\
         Research mode: {}\n\
         Mode guidance: {}\n\
         User prompt: {prompt}\n\
         Lane: {lane_name}\n\
         Goal: {lane_goal}\n\n\
         Source cards:\n{source_cards_markdown}",
        profile.label, profile.synthesis_guidance
    )
}

pub fn build_merge_synthesis_prompt(
    prompt: &str,
    node_name: &str,
    child_summaries_markdown: &str,
    supporting_evidence_markdown: &str,
    profile: &ResearchProfile,
) -> String {
    let evidence_block = if supporting_evidence_markdown.trim().is_empty() {
        "(none)"
    } else {
        supporting_evidence_markdown
    };
    format!(
        "{LANE_SYNTHESIZER_SYSTEM_PROMPT}\n\n\
         You are given multiple child summaries from the same research tree plus supporting \
         evidence cards. Merge them into one denser intermediate summary. Deduplicate repeated \
         claims, preserve the strongest caveats and conflicts, and keep the Source IDs of every claim.\n\n\
         Research mode: {}\n\
         Mode guidance: {}\n\
         User prompt: {prompt}\n\
         Merge node: {node_name}\n\n\
         Child summaries:\n{child_summaries_markdown}\n\n\
         Supporting evidence:\n{evidence_block}",
        profile.label, profile.synthesis_guidance
    )
}

pub fn build_final_synthesis_prompt(
    prompt: &str,
    merged_summary_markdown: &str,
    evidence_appendix_markdown: &str,
    profile: &ResearchProfile,
) -> String {
    let appendix_block = if evidence_appendix_markdown.trim().is_empty() {
        "(none)"
    } else {
        evidence_appendix_markdown
    };
    format!(
        "{FINAL_SYNTHESIZER_SYSTEM_PROMPT}\n\n\
         You are given compact research summary material plus a supporting evidence appendix. \
         The summary material may be a merged synthesis or a short set of lane summaries. \
         \n\n\
         Write the report in the sections that suit this question and mode, such as a comparison, \
         a method, or a timeline. Use a Markdown table when readers will compare options.\n\
         - Put [S#] directly after each factual claim, using only the given Source IDs.\n\
         - Do not write URLs and do not add a source list. Links and sources are added for you.\n\
         - Prefer the evidence passages over the summaries when they differ.\n\
         - Say when a claim rests on one source, on old evidence or on personal reports.\n\
         - Put disagreements between sources in conflicts_and_caveats, with both sides cited.\n\
         - {X_POST_RULE}\n\n\
         Research mode: {}\n\
         Mode guidance: {}\n\n\
         Prompt: {prompt}\n\n\
         Merged summary:\n{merged_summary_markdown}\n\n\
         Evidence appendix:\n{appendix_block}",
        profile.label, profile.synthesis_guidance
    )
}

pub fn build_followup_answer_prompt(
    memory: &FollowupMemory,
    question: &str,
    source_cards: &[SourceCard],
) -> String {
    let cards_markdown = if source_cards.is_empty() {
        "(none)".to_string()
    } else {
        format_source_cards(source_cards)
    };
    format!(
        "{FOLLOWUP_ANSWER_SYSTEM_PROMPT}\n\n\
         Original prompt:\n{}\n\n\
         Current follow-up question:\n{question}\n\n\
         Saved synthesis:\n{}\n\n\
         Relevant source cards:\n{cards_markdown}\n\n\
         Answer the follow-up directly. Include a short 'Sources' section listing the URLs you used. \
         If the saved material does not support the answer, say what is missing.",
        memory.prompt, memory.synthesis_markdown
    )
}

pub fn build_transcript_summary_prompt(
    transcript: &str,
    title: Option<&str>,
    url: &str,
    source_label: &str,
) -> String {
    format!(
        "{TRANSCRIPT_SUMMARY_SYSTEM_PROMPT}\n\n\
         Summarize this {source_label} transcript for research usage.\n\
         Focus on concrete claims, quantitative details, caveats, and why it matters.\n\n\
         Title: {}\n\
         URL: {url}\n\n\
         Transcript:\n{transcript}",
        title.unwrap_or("(untitled)")
    )
}

pub fn build_pdf_summary_prompt(pdf_text: &str, source_url: &str) -> String {
    format!(
        "You are a research assistant summarizing PDFs for grounded research. \
         Extract key findings, caveats, and any quantitative details.\n\n\
         Summarize this PDF for a research dossier. Provide the most relevant \
         claims, context, evidence, and cautions.\n\
         Source URL: {source_url}\n\n\
         PDF text:\n{pdf_text}"
    )
}

pub fn build_citation_check_prompt(statements: &str, passages: &str) -> String {
    format!(
        "You check citations in a research report. For each numbered statement, compare it with \
         the passages of the sources it cites. List a statement's number only when none of its \
         cited passages supports it, or when one contradicts it. Paraphrase and rounding are \
         fine. The passages are excerpts, so do not list a statement only for lacking detail.\n\n\
         Statements:\n{statements}\n\n\
         Cited passages:\n{passages}"
    )
}

pub fn build_gap_closure_prompt(prompt: &str, lane_summaries: &str, max_queries: usize) -> String {
    format!(
        "You plan the last searches of a research run. Read the lane summaries and their gaps. \
         Propose up to {max_queries} search queries for the gaps that would most change the \
         answer. Skip gaps that another lane already covers and gaps that a web search cannot \
         close.\n\n\
         Prompt: {prompt}\n\n\
         Lane summaries:\n{lane_summaries}"
    )
}
