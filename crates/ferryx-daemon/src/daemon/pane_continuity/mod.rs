//! Durable pane continuity: what the owner daemon keeps on disk so it can restore its panes
//! after it loses them.

pub mod generation;
mod listing;
pub mod records;
pub mod recovery;
pub mod resume;
pub mod shell;
pub mod store;
pub mod view;
