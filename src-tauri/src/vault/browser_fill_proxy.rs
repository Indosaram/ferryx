//! Host-side `browser_fill` proxy re-exporting [`ferryx_vault::browser_fill_proxy`] and
//! [`ferryx_browser_host::browser_cli::GuiBrowserFillProxy`].

pub use ferryx_browser_host::browser_cli::GuiBrowserFillProxy;
pub use ferryx_vault::browser_fill_proxy::*;

#[cfg(all(test, unix))]
mod tests;
