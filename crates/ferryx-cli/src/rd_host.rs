//! `ferryx rd-host`: the remote desktop host as a subcommand of the app image.
//!
//! The host used to ship as `ferryx-rd-host`, a second executable. macOS grants
//! Screen Recording per code identity, so a second image is a second permission
//! the owner has to grant, and an ad-hoc signed build is a new identity on every
//! rebuild — which is how duplicate `ferryx-rd-host` rows pile up in System
//! Settings. Running the host in the app image keeps that grant on one identity.
//!
//! What still needs its own process is the Windows secure desktop: a LocalSystem
//! service supervising a SYSTEM worker on `WinSta0\\Winlogon`, because a process
//! inside the logged-on session loses DXGI access when Windows leaves
//! `WinSta0\\Default`. That service now launches this same image with
//! `rd-host --service-run`, so the privilege boundary is a process, not a
//! product.

/// Runs the host front end with arguments that exclude `ferryx rd-host`.
pub fn run<I, S>(args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    ferryx_rd_host::standalone::run(args)
}
