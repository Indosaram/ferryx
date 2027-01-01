//! Durable pane continuity: what the owner daemon keeps on disk so it can restore its panes
//! after it loses them.

pub mod announce;
pub(super) mod document_key;
pub mod generation;
mod listing;
pub(crate) use listing::end_processes;
pub(super) mod placement;
pub mod records;
pub mod recovery;
pub mod resume;
pub mod shell;
pub mod store;
pub mod view;
