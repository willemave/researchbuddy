//! Text utilities: research profiles, tokenization, distillation, dedupe/MMR, and HTML-to-Markdown.

pub mod dedupe;
pub mod distill;
pub mod markdown;
pub mod passages;
pub mod profiles;
pub mod tokenize;

pub use dedupe::*;
pub use distill::*;
pub use markdown::*;
pub use passages::*;
pub use profiles::*;
pub use tokenize::*;
