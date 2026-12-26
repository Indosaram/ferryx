//! Platform-local native browser adapters (plan C4, tasks T7a/b/c).
//!
//! macOS capture stays in `browser::snapshot_source`; Windows and Linux add their
//! memory-backed capture here behind the shared `BrowserSnapshotSource` trait.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;
