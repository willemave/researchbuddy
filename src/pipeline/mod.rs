//! Research workflow pipeline: planning, refinement, synthesis, review orchestration, and follow-up.

pub(crate) mod citation_check;
pub mod citations;
pub mod crawl;
pub(crate) mod evidence;
pub mod followup;
pub(crate) mod gap_closure;
pub mod lane;
pub mod planning;
pub mod refinement;
pub mod reporter;
pub mod review;
pub mod search_state;
pub mod synthesis;
pub mod telemetry;
pub(crate) mod x_lane;

pub use crate::providers::search::SearchLimiter;
pub use citations::*;
pub use followup::*;
pub use planning::*;
pub use refinement::*;
pub use reporter::*;
pub use review::*;
pub use synthesis::*;
