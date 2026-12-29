//! Compiled native test binary used as a non-interpreter pinned exec target.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

const FIXTURE_SOURCE: &str = r#"
fn b64(bytes: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let rem = bytes.len() - i;
        let b0 = bytes[i];
        let b1 = if rem > 1 { bytes[i + 1] } else { 0 };
        let b2 = if rem > 2 { bytes[i + 2] } else { 0 };
        let v = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(char::from(table[((v >> 18) & 63) as usize]));
        out.push(char::from(table[((v >> 12) & 63) as usize]));
        if rem > 1 {
            out.push(char::from(table[((v >> 6) & 63) as usize]));
        } else if pad {
            out.push('=');
        }
        if rem > 2 {
            out.push(char::from(table[(v & 63) as usize]));
        } else if pad {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn hex_str(bytes: &[u8], upper: bool) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        if upper {
            out.push_str(&format!("{b:02X}"));
        } else {
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
}

fn pct_str(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        out.push_str(&format!("%{b:02X}"));
    }
    out
}

fn main() {
    const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mode = std::env::args().nth(1).unwrap_or_else(|| "len".to_owned());
    let secret = std::env::var("KEYFERRYX_SECRET").unwrap_or_default();
    let bytes = secret.as_bytes();
    match mode.as_str() {
        "len" => println!("{}", bytes.len()),
        "echo_all" => {
            let line = format!(
                "raw={secret} std={} url={} hex={} HEX={} pct={}",
                b64(bytes, STD, true),
                b64(bytes, URL, false),
                hex_str(bytes, false),
                hex_str(bytes, true),
                pct_str(bytes),
            );
            println!("{line}");
            eprintln!("{line}");
        }
        "marker" => {
            if let Some(path) = std::env::args().nth(2) {
                let _ = std::fs::write(path, "ran");
            }
            println!("ok");
        }
        _ => std::process::exit(2),
    }
}
"#;

pub(crate) fn fixture_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "kfx-sec-fixture-{nanos}-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

pub(crate) fn compiled_fixture() -> PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            let dir = fixture_dir();
            let source = dir.join("sec_fixture.rs");
            let binary = dir.join("sec_fixture");
            std::fs::write(&source, FIXTURE_SOURCE).expect("write fixture source");
            let output = std::process::Command::new("rustc")
                .args(["--edition=2021", "-O", "-o"])
                .arg(&binary)
                .arg(&source)
                .output()
                .expect("compile security fixture");
            assert!(
                output.status.success(),
                "rustc failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            binary
        })
        .clone()
}

pub(crate) fn copy_fixture_to(dir: &Path, name: &str) -> PathBuf {
    let dest = dir.join(name);
    std::fs::copy(compiled_fixture(), &dest).expect("copy fixture");
    dest
}
