//! Raw C ABI definitions and wrappers for libghostty-vt.

// The declarations below name no library: `crates/ferryx-vt` owns the Ghostty build, and naming
// that crate here is what puts libghostty-vt on this library's link line.
use ferryx_vt as _;

pub mod constants;
pub mod ffi;
pub mod kitty;
pub mod search;
pub mod types;
