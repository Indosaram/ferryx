//! Pure, cross-platform, FFI-free verification kernels for Ferryx.
//!
//! This crate intentionally carries ZERO Tauri, Tokio, WGPU, OS-dialog, or
//! platform-specific FFI dependencies so its state machines, framing codecs,
//! ring-buffer math, and path-jail logic can be compiled and formally verified
//! (e.g. with Kani) on any target.

pub mod framing;
pub mod handover;
pub mod protocol_kernels;
pub mod ring_buffer;
pub mod worktree_jail;

#[cfg(kani)]
mod kani_proofs;
