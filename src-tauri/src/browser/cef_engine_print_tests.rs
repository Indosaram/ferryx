//! Integration tests verifying `ipc::browser_system::cmd_browser_print` routes to the Chromium
//! (CEF) engine line protocol. Kept in `ferryx` because they invoke `crate::ipc::browser_system`.

use crate::browser::cef_engine::{fake, system};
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
