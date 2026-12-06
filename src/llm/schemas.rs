//! Normalized JSON Schemas for structured LLM outputs (strict object schemas for codex/claude).

use serde_json::{json, Value};

pub fn lane_plan_schema() -> Value {
    json!({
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
                    "required": ["name", "goal", "seed_queries", "url_budget"],
                    "properties": {
                        "name": { "type": "string", "description": "Short lane name, e.g. 'Community Reviews'" },
                        "goal": { "type": "string", "description": "What this lane should discover" },
                        "seed_queries": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 10,
                            "items": search_query_schema()
                        },
                        "url_budget": { "type": ["integer", "null"], "minimum": 1 }
                    }
                }
            }
        }
    })
}

pub fn lane_refinement_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["queries"],
        "properties": {
            "queries": {
                "type": "array",
                "minItems": 1,
                "maxItems": 12,
                "items": search_query_schema()
            }
        }
    })
}

pub fn lane_synthesis_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "key_findings", "sources", "gaps"],
        "properties": {
            "summary": { "type": "string", "description": "Concise synthesis of this lane's findings" },
            "key_findings": { "type": "array", "items": { "type": "string" } },
            "sources": { "type": "array", "items": source_digest_schema() },
            "gaps": { "type": "array", "items": { "type": "string" } }
        }
    })
}

pub fn review_synthesis_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "key_findings", "recommendation", "sources", "gaps"],
        "properties": {
            "summary": { "type": "string", "description": "Concise synthesis of findings" },
            "key_findings": { "type": "array", "items": { "type": "string" } },
            "recommendation": { "type": "string", "description": "Actionable conclusion, recommendation, or next step" },
            "sources": { "type": "array", "items": source_digest_schema() },
            "gaps": { "type": "array", "items": { "type": "string" } }
        }
    })
}

fn search_query_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["query", "rationale"],
        "properties": {
            "query": { "type": "string", "description": "Search query to send to search provider" },
            "rationale": { "type": "string", "description": "Why this query is useful" }
        }
    })
}

fn source_digest_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["url", "title", "notes"],
        "properties": {
            "url": { "type": "string" },
            "title": { "type": ["string", "null"] },
            "notes": { "type": "string", "description": "Short notes about why this source matters" }
        }
    })
}
