//! Canonical browser tool catalog: identifiers, scopes and platform support (C2).

use std::fmt;
use std::str::FromStr;

use serde::{Serialize, Serializer};

use super::protocol::AuthorityError;

/// Authority scope of a tool. Eval is never implied by Interact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Scope {
    Read,
    Interact,
    Eval,
    Native,
    File,
    Vault,
}

/// Per-origin grant scope held by a local controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GrantScope {
    Read,
    Interact,
    Eval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Platform {
    MacOs,
    Windows,
    Linux,
    Other,
}

impl Platform {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Platforms on which a tool is actually implemented in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum PlatformSupport {
    AllPlatforms,
    DesktopOnly { reason: &'static str },
}

/// Typed refusal for a tool that is not implemented on the running platform.
/// Callers must surface this instead of fabricating success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unsupported {
    pub tool: ToolId,
    pub platform: Platform,
    pub reason: &'static str,
}

macro_rules! tool_ids {
    ($($variant:ident => $name:literal,)+) => {
        /// Canonical tool identifier shared by every ingress and by tools/list.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ToolId {
            $($variant,)+
        }

        impl ToolId {
            pub const ALL: &'static [ToolId] = &[$(ToolId::$variant,)+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(ToolId::$variant => $name,)+
                }
            }
        }
    };
}

tool_ids! {
    VaultList => "vault.credentials.list_for_page",
    VaultRequestUse => "vault.credential.request_use",
    VaultFill => "vault.credential.fill",
    VaultTotp => "vault.totp.fill",
    VaultGeneratePassword => "vault.password.generate",
    List => "browser.list",
    ProfilesList => "browser.profiles.list",
    Identify => "browser.identify",
    Snapshot => "browser.snapshot",
    GetState => "browser.get_state",
    Console => "browser.console",
    Wait => "browser.wait",
    Read => "browser.read",
    DialogList => "browser.dialog.list",
    DownloadList => "browser.download.list",
    CookiesRead => "browser.cookies.read",
    StorageRead => "browser.storage.read",
    ViewerSubscribe => "browser.viewer.subscribe",
    ViewerUnsubscribe => "browser.viewer.unsubscribe",
    Open => "browser.open",
    Navigate => "browser.navigate",
    Back => "browser.back",
    Forward => "browser.forward",
    Reload => "browser.reload",
    Close => "browser.close",
    Act => "browser.act",
    Highlight => "browser.highlight",
    DialogRespond => "browser.dialog.respond",
    DialogPolicy => "browser.dialog.policy",
    DownloadCancel => "browser.download.cancel",
    CookiesWrite => "browser.cookies.write",
    StorageWrite => "browser.storage.write",
    DriverClaim => "browser.driver.claim",
    DriverRelease => "browser.driver.release",
    DriverHeartbeat => "browser.driver.heartbeat",
    TabLease => "browser.lease",
    RemoteAttach => "browser.remote.attach",
    Eval => "browser.eval",
    WaitFunction => "browser.wait_function",
    Focus => "browser.focus",
    TabActivate => "browser.tab.activate",
    NativeInput => "browser.native_input",
    RequestHelp => "browser.request_help",
    Screenshot => "browser.screenshot",
    Pdf => "browser.pdf",
    Upload => "browser.upload",
    StateExport => "browser.state.export",
    StateImport => "browser.state.import",
    DownloadStart => "browser.download.start",
    ExtensionsRead => "browser.extensions.read",
    ExtensionsWrite => "browser.extensions.write",
    NetworkList => "browser.network.list",
    NetworkBody => "browser.network.body",
    ViewportSet => "browser.viewport.set",
    ViewportReset => "browser.viewport.reset",
    EmulateMedia => "browser.emulate_media",
    CheckLayout => "browser.check_layout",
    Batch => "browser.batch",
    SecretSet => "browser.secret.set",
    SecretList => "browser.secret.list",
    SecretClear => "browser.secret.clear",
    OpenFile => "editor.open_file",
    OpenInboundUrl => "app.open_inbound_url",
    OpenRemoteDesktopShare => "app.open_remote_desktop_share",
}

impl fmt::Display for ToolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ToolId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl FromStr for ToolId {
    type Err = AuthorityError;

    /// Resolves a capability name; anything outside the catalog is refused.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|tool| tool.as_str() == name)
            .ok_or_else(|| AuthorityError::UnknownCapability {
                name: name.to_string(),
            })
    }
}

/// Registry entry for one canonical tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    pub id: ToolId,
    pub scope: Scope,
    /// Returns or mutates page-private data (content, script results, pixels,
    /// cookies, storage, exported state).
    pub sensitive: bool,
    /// Exact-origin grant a local controller needs on the tab's current document.
    pub origin_grant: Option<GrantScope>,
    /// Requires holding the tab (local) or driver (remote) lease.
    pub requires_lease: bool,
    pub support: PlatformSupport,
}

const SCREENSHOT_UNSUPPORTED_REASON: &str =
    "native webview capture supports macOS, Windows and Linux only";
const PDF_UNSUPPORTED_REASON: &str =
    "PDF export supports macOS, Windows and Linux desktop tabs only";
const NATIVE_INPUT_UNSUPPORTED_REASON: &str =
    "trusted native browser input supports macOS, Windows and Linux desktop tabs only (CDP on Chromium engine tabs; AppKit events, WebView2 DevTools input or GDK events on system-webview tabs)";
const UPLOAD_UNSUPPORTED_REASON: &str =
    "browser file upload supports macOS, Windows and Linux desktop tabs only";

const fn spec(
    id: ToolId,
    scope: Scope,
    sensitive: bool,
    origin_grant: Option<GrantScope>,
    requires_lease: bool,
) -> ToolSpec {
    ToolSpec {
        id,
        scope,
        sensitive,
        origin_grant,
        requires_lease,
        support: PlatformSupport::AllPlatforms,
    }
}

impl ToolId {
    /// Scope, sensitivity and platform support. Exhaustive: adding a tool
    /// without classifying it fails to compile.
    pub const fn spec(self) -> ToolSpec {
        use GrantScope as G;
        use Scope as S;
        match self {
            Self::VaultList => spec(self, S::Vault, true, Some(G::Interact), true),
            Self::VaultRequestUse => spec(self, S::Vault, true, Some(G::Interact), true),
            Self::VaultFill => spec(self, S::Vault, true, Some(G::Interact), true),
            Self::VaultTotp => spec(self, S::Vault, true, Some(G::Interact), true),
            Self::VaultGeneratePassword => spec(self, S::Vault, true, Some(G::Interact), true),
            Self::List => spec(self, S::Read, false, None, false),
            Self::ProfilesList => spec(self, S::Read, false, None, false),
            Self::Identify => spec(self, S::Read, false, None, false),
            Self::Snapshot => spec(self, S::Read, true, Some(G::Read), false),
            Self::GetState => spec(self, S::Read, false, Some(G::Read), false),
            Self::Console => spec(self, S::Read, true, Some(G::Read), false),
            Self::Wait => spec(self, S::Read, false, Some(G::Read), true),
            // Extracting the page's content returns page data a read grant covers; unlike
            // `eval` it runs no caller script, so it stays on the read scope. On-device only.
            Self::Read => spec(self, S::Read, true, Some(G::Read), false),
            Self::DialogList => spec(self, S::Read, true, Some(G::Read), false),
            Self::DownloadList => spec(self, S::Read, true, None, false),
            Self::CookiesRead => spec(self, S::Read, true, Some(G::Eval), false),
            Self::StorageRead => spec(self, S::Read, true, Some(G::Eval), false),
            Self::ViewerSubscribe => spec(self, S::Read, true, Some(G::Read), false),
            Self::ViewerUnsubscribe => spec(self, S::Read, false, None, false),
            Self::Open => spec(self, S::Interact, false, None, false),
            Self::Navigate => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Back => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Forward => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Reload => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Close => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Act => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Highlight => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::DialogRespond => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::DialogPolicy => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::DownloadCancel => spec(self, S::Interact, false, None, false),
            Self::CookiesWrite => spec(self, S::Interact, true, Some(G::Eval), true),
            Self::StorageWrite => spec(self, S::Interact, true, Some(G::Eval), true),
            Self::DriverClaim => spec(self, S::Interact, false, None, false),
            Self::DriverRelease => spec(self, S::Interact, false, None, false),
            Self::DriverHeartbeat => spec(self, S::Interact, false, None, false),
            // Explicitly claiming a tab's agent lease is the local twin of the remote driver
            // claim: an interact-level capability on the existing per-tab lease, needing no
            // origin grant (the lease itself is the capability it claims). It carries no lease
            // obligation: admission taking the lease would make a release acquire one first and
            // turn a foreign holder into a generic refusal; `execute_tab_lease` owns the claim.
            Self::TabLease => spec(self, S::Interact, false, None, false),
            Self::RemoteAttach => spec(self, S::Interact, false, None, false),
            Self::Eval => spec(self, S::Eval, true, Some(G::Eval), true),
            Self::WaitFunction => spec(self, S::Eval, true, Some(G::Eval), true),
            Self::Focus => spec(self, S::Native, false, None, false),
            Self::TabActivate => spec(self, S::Native, false, None, false),
            Self::NativeInput => ToolSpec {
                id: self,
                scope: S::Native,
                sensitive: false,
                origin_grant: Some(G::Interact),
                requires_lease: true,
                support: PlatformSupport::DesktopOnly {
                    reason: NATIVE_INPUT_UNSUPPORTED_REASON,
                },
            },
            Self::RequestHelp => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::Screenshot => ToolSpec {
                id: self,
                scope: S::File,
                sensitive: true,
                origin_grant: Some(G::Read),
                requires_lease: false,
                support: PlatformSupport::DesktopOnly {
                    reason: SCREENSHOT_UNSUPPORTED_REASON,
                },
            },
            Self::Pdf => ToolSpec {
                id: self,
                scope: S::File,
                sensitive: true,
                origin_grant: Some(G::Read),
                requires_lease: false,
                support: PlatformSupport::DesktopOnly {
                    reason: PDF_UNSUPPORTED_REASON,
                },
            },
            Self::Upload => ToolSpec {
                id: self,
                scope: S::File,
                sensitive: true,
                origin_grant: Some(G::Interact),
                requires_lease: true,
                support: PlatformSupport::DesktopOnly {
                    reason: UPLOAD_UNSUPPORTED_REASON,
                },
            },
            Self::StateExport => spec(self, S::File, true, Some(G::Eval), false),
            Self::StateImport => spec(self, S::File, true, Some(G::Eval), true),
            Self::DownloadStart => spec(self, S::File, true, Some(G::Read), false),
            // The profile's extension list and Settings' remove; not tied to a tab or origin.
            Self::ExtensionsRead => spec(self, S::Read, false, None, false),
            Self::ExtensionsWrite => spec(self, S::Interact, false, None, false),
            // Request URLs, statuses and redacted headers of the tab's document (and of each frame
            // whose own origin is granted); a response body is page data an eval grant covers.
            Self::NetworkList => spec(self, S::Read, true, Some(G::Read), false),
            Self::NetworkBody => spec(self, S::Read, true, Some(G::Eval), false),
            Self::ViewportSet => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::ViewportReset => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::EmulateMedia => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::CheckLayout => spec(self, S::Read, true, Some(G::Read), false),
            Self::Batch => spec(self, S::Interact, false, Some(G::Interact), true),
            Self::SecretSet => spec(self, S::Interact, true, None, false),
            Self::SecretList => spec(self, S::Read, false, None, false),
            Self::SecretClear => spec(self, S::Interact, false, None, false),
            Self::OpenFile => spec(self, S::File, false, None, false),
            // The OS handing a link to the running app (Ferryx as the default browser).
            Self::OpenInboundUrl => spec(self, S::Interact, false, None, false),
            // `rd share open`: the host still decides what the share lets the viewer do.
            Self::OpenRemoteDesktopShare => spec(self, S::Interact, false, None, false),
        }
    }
}

impl ToolSpec {
    pub fn check_platform(&self, platform: Platform) -> Result<(), Unsupported> {
        match self.support {
            PlatformSupport::AllPlatforms => Ok(()),
            PlatformSupport::DesktopOnly { reason } => {
                if matches!(
                    platform,
                    Platform::MacOs | Platform::Windows | Platform::Linux
                ) {
                    Ok(())
                } else {
                    Err(Unsupported {
                        tool: self.id,
                        platform,
                        reason,
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_lease_claims_a_tab_lease_without_an_origin_grant() {
        let spec = ToolId::TabLease.spec();
        assert_eq!(spec.scope, Scope::Interact);
        assert_eq!(spec.origin_grant, None);
        assert!(!spec.requires_lease);
        assert!(!spec.sensitive);
    }

    #[test]
    fn request_help_needs_an_interact_grant_and_the_tab_lease() {
        let spec = ToolId::RequestHelp.spec();
        assert_eq!(spec.origin_grant, Some(GrantScope::Interact));
        assert!(spec.requires_lease);
    }

    #[test]
    fn tool_ids_round_trip_and_are_unique() {
        for tool in ToolId::ALL {
            assert_eq!(tool.as_str().parse::<ToolId>(), Ok(*tool));
            assert_eq!(tool.spec().id, *tool);
        }
        let mut names: Vec<&str> = ToolId::ALL.iter().map(|tool| tool.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ToolId::ALL.len());
    }

    #[test]
    fn unknown_capability_name_is_refused() {
        for name in ["browser.teleport", "", "BROWSER.EVAL", "browser.eval ", "*"] {
            let error = name
                .parse::<ToolId>()
                .expect_err("unknown capability must be refused");
            assert_eq!(error.code(), super::super::BROWSER_UNKNOWN_CAPABILITY);
        }
    }

    #[test]
    fn sensitive_tools_are_honestly_marked() {
        for tool in [
            ToolId::Eval,
            ToolId::WaitFunction,
            ToolId::CookiesRead,
            ToolId::CookiesWrite,
            ToolId::StorageRead,
            ToolId::StorageWrite,
            ToolId::StateExport,
            ToolId::StateImport,
            ToolId::Snapshot,
            ToolId::Screenshot,
        ] {
            assert!(tool.spec().sensitive, "{tool} must be sensitive");
        }
        for tool in [ToolId::Eval, ToolId::WaitFunction] {
            assert_eq!(tool.spec().scope, Scope::Eval);
        }
        for tool in [ToolId::Act, ToolId::Navigate, ToolId::Highlight] {
            assert_ne!(tool.spec().origin_grant, Some(GrantScope::Eval));
        }
    }

    #[test]
    fn network_bodies_need_an_eval_grant_and_viewport_changes_hold_the_lease() {
        assert_eq!(
            ToolId::NetworkList.spec().origin_grant,
            Some(GrantScope::Read)
        );
        assert!(ToolId::NetworkList.spec().sensitive);
        assert_eq!(
            ToolId::NetworkBody.spec().origin_grant,
            Some(GrantScope::Eval)
        );
        assert!(ToolId::NetworkBody.spec().sensitive);
        for tool in [ToolId::ViewportSet, ToolId::ViewportReset] {
            assert_eq!(tool.spec().origin_grant, Some(GrantScope::Interact));
            assert!(tool.spec().requires_lease);
        }
    }

    #[test]
    fn screenshot_platform_support_is_typed_unsupported() {
        let spec = ToolId::Screenshot.spec();
        for platform in [Platform::MacOs, Platform::Windows, Platform::Linux] {
            assert_eq!(spec.check_platform(platform), Ok(()));
        }
        let unsupported = spec
            .check_platform(Platform::Other)
            .expect_err("must be unsupported");
        assert_eq!(unsupported.tool, ToolId::Screenshot);
        assert_eq!(unsupported.platform, Platform::Other);
        assert_eq!(ToolId::Eval.spec().check_platform(Platform::Linux), Ok(()));
    }

    #[test]
    fn phase1_aside_parity_tools_have_expected_specs() {
        let profiles = ToolId::ProfilesList.spec();
        assert_eq!(profiles.scope, Scope::Read);
        assert_eq!(profiles.origin_grant, None);
        assert!(!profiles.requires_lease);
        assert!(!profiles.sensitive);

        let pdf = ToolId::Pdf.spec();
        assert_eq!(pdf.scope, Scope::File);
        assert!(pdf.sensitive);
        assert_eq!(pdf.origin_grant, Some(GrantScope::Read));
        assert!(!pdf.requires_lease);
        assert!(pdf.check_platform(Platform::Linux).is_ok());
        assert!(pdf.check_platform(Platform::Other).is_err());

        let emulate = ToolId::EmulateMedia.spec();
        assert_eq!(emulate.scope, Scope::Interact);
        assert_eq!(emulate.origin_grant, Some(GrantScope::Interact));
        assert!(emulate.requires_lease);

        let layout = ToolId::CheckLayout.spec();
        assert_eq!(layout.scope, Scope::Read);
        assert_eq!(layout.origin_grant, Some(GrantScope::Read));
        assert!(!layout.requires_lease);

        let batch = ToolId::Batch.spec();
        assert_eq!(batch.scope, Scope::Interact);
        assert_eq!(batch.origin_grant, Some(GrantScope::Interact));
        assert!(batch.requires_lease);

        let gen = ToolId::VaultGeneratePassword.spec();
        assert_eq!(gen.scope, Scope::Vault);
        assert!(gen.sensitive);
        assert_eq!(gen.origin_grant, Some(GrantScope::Interact));
        assert!(gen.requires_lease);

        assert_eq!(ToolId::SecretSet.spec().scope, Scope::Interact);
        assert!(ToolId::SecretSet.spec().sensitive);
        assert_eq!(ToolId::SecretSet.spec().origin_grant, None);
        assert_eq!(ToolId::SecretList.spec().scope, Scope::Read);
        assert!(!ToolId::SecretList.spec().sensitive);
        assert_eq!(ToolId::SecretClear.spec().scope, Scope::Interact);
    }
}
