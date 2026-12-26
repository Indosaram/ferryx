//! Desktop Chromium (CEF) engine shim.
//!
//! All headless engine process management, line protocol, challenges, headless OSR and system
//! commands live in `ferryx_browser_host::browser::cef_engine`. This module re-exports them and
//! mounts the desktop-only window adapters (`wayland_osr`, `linux` X11/Wayland parent helpers,
//! `macos` NSWindow helper).

pub use ferryx_browser_host::browser::cef_engine::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
pub mod wayland_osr;

#[cfg(target_os = "linux")]
pub use linux::{engine_parent, parent_xid, take_x_focus, OffscreenUnavailable};
#[cfg(target_os = "macos")]
pub use macos::window_number;

#[cfg(target_os = "linux")]
struct WaylandOsrHooks;

#[cfg(target_os = "linux")]
impl OsrSurfaceHooks for WaylandOsrHooks {
    fn set_buffer(
        &self,
        tab: &str,
        generation: u32,
        layout: ferryx_browser_engine_protocol::osr::BufferLayout,
        path: &str,
    ) {
        let _ = wayland_osr::set_buffer(tab, generation, layout, path);
    }

    fn present(
        &self,
        tab: &str,
        generation: u32,
        slot: u32,
        damage: &[ferryx_browser_engine_protocol::Rect],
    ) -> bool {
        wayland_osr::present(tab, generation, slot, damage)
    }

    fn set_visible(&self, browser_id: &str, visible: bool) {
        wayland_osr::set_visible(browser_id, visible);
    }

    fn forget(&self, browser_id: &str) {
        wayland_osr::forget(browser_id);
    }
}

#[cfg(target_os = "linux")]
static WAYLAND_OSR_HOOKS: WaylandOsrHooks = WaylandOsrHooks;

/// Wires `wayland_osr` into `ferryx_browser_host::browser::cef_engine` on first Wayland OSR use.
#[cfg(target_os = "linux")]
pub(super) fn ensure_wayland_osr_hooks() {
    register_osr_surface_hooks(&WAYLAND_OSR_HOOKS);
}

#[cfg(test)]
mod desktop_print_tests {
    use super::*;
    use crate::browser::BrowserError;
    use ferryx_browser_engine_protocol::Command as EngineCommand;
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    /// Print and Save as PDF on a Chromium tab: `cmd_browser_print` routes to the tab's engine
    /// and `print_pdf` sends the chosen path, as the line protocol commands the engine reads. The
    /// stand-in engine (`sort`, on every OS) writes what it received to a file when stdin closes.
    #[tokio::test]
    async fn print_and_pdf_commands_reach_the_tabs_engine() {
        use tauri::Manager;
        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("stdin.txt");
        let child = Command::new("sort")
            .stdin(Stdio::piped())
            .stdout(std::fs::File::create(&received).unwrap())
            .spawn()
            .expect("stand-in engine starts");
        let profile = "print-profile";
        fake::attach_standin_engine(profile, "print-tab", child).expect("attach print engine");

        let app = tauri::test::mock_app();
        app.manage(Arc::new(crate::browser::BrowserManager::new()));
        crate::ipc::browser_system::cmd_browser_print(
            app.handle().clone(),
            app.state(),
            "print-tab".into(),
        )
        .await
        .expect("print reaches the engine");
        let pdf = dir
            .path()
            .join("My Report.pdf")
            .to_string_lossy()
            .to_string();
        system::print_pdf("print-tab", &pdf).expect("pdf reaches the engine");

        assert!(
            fake::finish_standin_engine(profile, "print-tab").expect("stand-in exits"),
            "stand-in exits cleanly"
        );
        let mut lines: Vec<String> = std::fs::read_to_string(&received)
            .unwrap()
            .lines()
            .map(|line| line.trim_end().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        lines.sort();
        let pdf_line = EngineCommand::PrintPdf {
            tab: "print-tab".into(),
            path: pdf.clone(),
        }
        .to_line();
        assert_eq!(
            EngineCommand::parse(&pdf_line),
            Some(EngineCommand::PrintPdf {
                tab: "print-tab".into(),
                path: pdf
            })
        );
        let mut expected = vec![
            EngineCommand::Print {
                tab: "print-tab".into(),
            }
            .to_line(),
            pdf_line,
        ];
        expected.sort();
        assert_eq!(lines, expected);
    }

    /// A Chromium tab whose engine is gone: print fails with a code instead of opening anything.
    #[tokio::test]
    async fn print_on_a_tab_without_a_running_engine_fails() {
        use tauri::Manager;
        fake::orphan_tab("no-engine-profile", "orphan-print-tab");
        let app = tauri::test::mock_app();
        app.manage(Arc::new(crate::browser::BrowserManager::new()));
        let error = crate::ipc::browser_system::cmd_browser_print(
            app.handle().clone(),
            app.state(),
            "orphan-print-tab".into(),
        )
        .await
        .expect_err("no engine");
        assert_eq!(error.code.to_string(), "BROWSER_NAVIGATION_FAILED");
        assert!(matches!(
            system::print_pdf("orphan-print-tab", "/tmp/x.pdf"),
            Err(BrowserError::NavigationFailed(_))
        ));
        fake::remove("no-engine-profile");
    }
}
