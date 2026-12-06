//! LLM runner trait, local coding-agent harness execution, JSON schemas, and prompt builders.

pub mod harness;
pub mod prompts;
pub mod schemas;

pub use harness::*;
pub use prompts::*;
pub use schemas::*;
