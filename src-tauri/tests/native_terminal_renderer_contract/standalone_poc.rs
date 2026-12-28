//! Contract test for Phase 2 compiled standalone native-window POC binary command interface.

/// Returns the compiled POC executable. Uses `FERRYX_NATIVE_TERMINAL_POC_BIN` when the test
/// harness already built `--example native_terminal_renderer_poc` in the same cargo invocation;
/// otherwise builds the example via cargo (`cargo test --test <name>` does not build examples,
/// and a stale binary already under `examples/` may be from an older revision).
fn poc_binary_path() -> &'static std::path::Path {
    static BINARY: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    BINARY.get_or_init(|| {
        if let Some(prebuilt) = std::env::var_os("FERRYX_NATIVE_TERMINAL_POC_BIN")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
        {
            assert!(
                prebuilt.is_file(),
                "FERRYX_NATIVE_TERMINAL_POC_BIN does not point to an executable file: {}",
                prebuilt.display()
            );
            return prebuilt;
        }
        let mut cargo = std::process::Command::new(env!("CARGO"));
        // Without a pinned rustc, a run outside `cargo test` lets rustup pick the toolchain file a
        // registry crate ships (sqlx pins 1.78) for that crate's compile.
        let rustc = std::path::Path::new(env!("CARGO"))
            .with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        cargo
            .env("RUSTC", rustc)
            .args([
                "build",
                "--locked",
                "--message-format=json-render-diagnostics",
            ])
            .args([
                "--example",
                "native_terminal_renderer_poc",
                "--manifest-path",
            ])
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
        if !cfg!(debug_assertions) {
            cargo.arg("--release");
        }
        let output = cargo.output().expect("run cargo build");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let errors = stderr.find("\nerror").map_or(&*stderr, |at| &stderr[at..]);
        assert!(
            output.status.success(),
            "cargo build of the POC failed:{errors}"
        );
        String::from_utf8(output.stdout)
            .expect("cargo messages are UTF-8")
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["target"]["name"] == "native_terminal_renderer_poc")
            .find_map(|message| message["executable"].as_str().map(std::path::PathBuf::from))
            .expect("cargo reports the POC executable")
    })
}

#[test]
fn test_standalone_renderer_poc_binary_help_flags() {
    let bin_path = poc_binary_path();

    let output = std::process::Command::new(bin_path)
        .arg("--help")
        .output()
        .expect("execute standalone renderer poc binary with --help");

    assert!(
        output.status.success(),
        "binary --help must exit successfully"
    );

    let stdout_and_stderr = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        stdout_and_stderr.contains("--window"),
        "machine-consumed --help output must contain '--window' flag token"
    );
    assert!(
        stdout_and_stderr.contains("--headless"),
        "machine-consumed --help output must contain '--headless' flag token"
    );
    assert!(
        stdout_and_stderr.contains("--output"),
        "machine-consumed --help output must contain '--output' flag token"
    );
}

#[test]
fn test_standalone_renderer_poc_binary_rejects_unknown_option() {
    let bin_path = poc_binary_path();

    let output = std::process::Command::new(bin_path)
        .arg("--unknown-flag")
        .output()
        .expect("execute standalone renderer poc binary with unknown flag");

    let stdout_and_stderr = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        !output.status.success(),
        "binary must reject unknown option with nonzero exit status, got: {:?}",
        output.status
    );
    assert!(
        stdout_and_stderr.contains("Unknown option"),
        "error output must contain 'Unknown option', got: {}",
        stdout_and_stderr
    );
    assert!(
        !stdout_and_stderr.contains("Ferryx Native WGPU Terminal Renderer POC (Headless)"),
        "binary must not execute headless render when given unknown option"
    );
}
