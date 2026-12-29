//! Normalized JSON Schemas for structured LLM outputs (strict object schemas for codex/claude).

use serde_json::{json, Value};

use crate::domain::{EvidenceType, ExecutionMode, QueryPurpose, RefinementStatus};

/// `x_queries` is how many X searches to plan. With 0 the plan has no such field.
pub fn lane_plan_schema(x_queries: usize) -> Value {
    let mut schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["lanes"],
        "properties": {
            "lanes": {
                "type": "array",
                "minItems": 3,
                "maxItems": 12,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "goal", "seed_queries", "url_budget", "execution_mode"],
                    "properties": {
                        "name": { "type": "string", "description": "Short lane name, e.g. 'Community Reviews'" },
                        "goal": { "type": "string", "description": "What this lane should discover" },
                        "seed_queries": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 10,
                            "items": search_query_schema()
                        },
                        "url_budget": { "type": ["integer", "null"], "minimum": 1 },
                        "execution_mode": {
                            "type": "string",
                            "enum": ExecutionMode::ALL.map(|mode| mode.as_str()),
                            "description": "dependent when a good second query needs facts from the first results"
                        }
                    }
                }
            }
        }
    });
    if x_queries > 0 {
        schema["required"] = json!(["lanes", "x_queries"]);
        schema["properties"]["x_queries"] = json!({
            "type": "array",
            "maxItems": x_queries,
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["query", "archive"],
                "properties": {
                    "query": { "type": "string", "description": "2-4 plain words that must all appear in a post" },
                    "archive": { "type": "boolean", "description": "Search all years instead of the last seven days" }
                }
            }
        });
    }
    schema
}

pub fn lane_refinement_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["status", "entities", "unresolved_claims", "queries"],
        "properties": {
            "status": {
                "type": "string",
                "enum": RefinementStatus::ALL.map(|status| status.as_str())
            },
            "entities": {
                "type": "array",
                "maxItems": 12,
                "items": { "type": "string" },
                "description": "Names, models, papers or people from the passages that matter for this lane"
            },
            "unresolved_claims": {
                "type": "array",
                "maxItems": 12,
                "items": { "type": "string" },
                "description": "Important claims that are disputed or rest on one source"
            },
            "queries": { "type": "array", "maxItems": 12, "items": search_query_schema() }
        }
    })
}

pub fn query_list_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["queries"],
        "properties": {
            "queries": { "type": "array", "maxItems": 12, "items": search_query_schema() }
        }
    })
}

pub fn lane_synthesis_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "claims", "conflicts", "sources", "gaps"],
        "properties": {
            "summary": { "type": "string", "description": "Concise synthesis of this lane's findings" },
            "claims": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["claim", "source_ids", "evidence_type", "caveat"],
                    "properties": {
                        "claim": { "type": "string", "description": "One specific, checkable statement, with its numbers, dates and conditions" },
                        "source_ids": source_ids_schema(),
                        "evidence_type": {
                            "type": "string",
                            "enum": EvidenceType::ALL.map(|kind| kind.as_str())
                        },
                        "caveat": { "type": ["string", "null"], "description": "Limit on when the claim holds" }
                    }
                }
            },
            "conflicts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["topic", "positions", "source_ids"],
                    "properties": {
                        "topic": { "type": "string" },
                        "positions": { "type": "array", "items": { "type": "string" }, "description": "What each side says, with its [S#] ids" },
                        "source_ids": source_ids_schema()
                    }
                }
            },
            "sources": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["source_id", "notes"],
                    "properties": {
                        "source_id": { "type": "string", "description": "Source ID from a source card, e.g. S12" },
                        "notes": { "type": "string", "description": "Why this source matters" }
                    }
                }
            },
            "gaps": { "type": "array", "items": { "type": "string" }, "description": "Questions the sources leave open" }
        }
    })
}

pub fn review_synthesis_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["executive_summary", "sections", "conflicts_and_caveats", "recommendation", "gaps"],
        "properties": {
            "executive_summary": { "type": "string", "description": "Direct answer in a few sentences, with [S#] citations" },
            "sections": {
                "type": "array",
                "minItems": 1,
                "maxItems": 8,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["heading", "body_markdown", "source_ids"],
                    "properties": {
                        "heading": { "type": "string" },
                        "body_markdown": { "type": "string", "description": "Section text without a heading. Cite as [S#] directly after each claim" },
                        "source_ids": source_ids_schema()
                    }
                }
            },
            "conflicts_and_caveats": { "type": "array", "items": { "type": "string" } },
            "recommendation": { "type": "string", "description": "Actionable conclusion, recommendation, or next step" },
            "gaps": { "type": "array", "items": { "type": "string" } }
        }
    })
}

pub fn citation_check_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["unsupported"],
        "properties": {
            "unsupported": {
                "type": "array",
                "items": { "type": "integer" },
                "description": "Numbers of the statements that no cited passage supports"
            }
        }
    })
}

fn search_query_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["query", "rationale", "purpose"],
        "properties": {
            "query": { "type": "string", "description": "Search query to send to search provider" },
            "rationale": { "type": "string", "description": "Why this query is useful" },
            "purpose": {
                "type": "string",
                "enum": QueryPurpose::ALL.map(|purpose| purpose.as_str()),
                "description": "Kind of evidence the query looks for"
            }
        }
    })
}

fn source_ids_schema() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Source IDs from the source cards, e.g. S12. Never URLs"
    })
}
