#![recursion_limit = "512"]
#![allow(unused_imports)]

//! White-box suites of `ferryx-daemon`. Each `mod.rs` mirrors the module its suites test: that
//! module's items plus the imports it uses, so `super::*` and the re-exec test filters resolve as
//! they would inline.

#[path = "../remote_support/mod.rs"]
mod remote_support;

use remote_support::*;

mod daemon;
mod terminal;
