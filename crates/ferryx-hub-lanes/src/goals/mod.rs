//! Supervisor goal contracts: a per-lane goal with ID'd requirements, the evidence Ferryx can
//! vouch for, and the ledger of who drove each turn. Lanes without a contract row are never
//! touched here.
pub mod assess;
pub mod converge;
pub mod evidence;
/// Worker instruction framing shared by unified completion.
pub mod loop_driver;
pub mod prompts;
pub mod revision;
pub mod turns;

pub use ferryx_hub_policy::goals::*;
