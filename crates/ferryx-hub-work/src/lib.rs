//! The one place that decides how a piece of hub work moves, and the only writer of it.
//! `decide` is pure (no I/O, no clock); `store` writes its effects in one transaction.

pub mod crash_point;
pub mod decide;
pub mod effect;
pub mod limits;
pub mod model;
pub mod project;
pub mod rules;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod testkit;

pub use decide::decide;
pub use effect::{Change, DispatchMark, Effect};
pub use model::*;
pub use project::{
    owner_actions, project_lane, project_lane_status, project_run_state, OwnerAction,
};
