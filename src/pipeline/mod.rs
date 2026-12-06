//! Research workflow pipeline: planning, refinement, synthesis, review orchestration, and follow-up.

pub mod followup;
pub mod planning;
pub mod refinement;
pub mod reporter;
pub mod review;
pub mod synthesis;

pub use followup::*;
pub use planning::*;
pub use refinement::*;
pub use reporter::*;
pub use review::*;
pub use synthesis::*;
