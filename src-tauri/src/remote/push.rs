//! Re-export of [`ferryx_remote_push::push`].

pub use ferryx_remote_push::push::*;

#[cfg(test)]
#[allow(unused_imports)]
use std::time::Duration;

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
