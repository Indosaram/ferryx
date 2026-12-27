//! Viewer-side audio, cursor framing and synchronous clipboard adapters.
//!
//! Implementation lives in `ferryx_rd_viewer::media`.

pub use ferryx_rd_viewer::media::*;

#[cfg(test)]
pub(crate) mod tests {
    pub use ferryx_rd_viewer::media::test_support::*;
}
