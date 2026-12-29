//! Every task, blocking job and thread the hub starts keeps the bot it was started for: it goes
//! through `running_bot::spawn` or carries by hand. A bare spawn reads the settings, tokens and
//! workspace of whatever bot runs when it gets there.

use std::path::Path;

/// Bare spawns outside tests, as (file, text of the line, why it may stay).
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "running_bot.rs",
        "tokio::spawn(carry(future))",
        "the helper",
    ),
    (
        "running_bot.rs",
        "tokio::task::spawn_blocking(carry_blocking(work))",
        "the helper",
    ),
    (
        "chat/slack.rs",
        "tokio::spawn(SLACK_API_TEST.scope(pair, future))",
        "compiled for tests alone",
    ),
    (
        "child_env.rs",
        "std::thread::spawn(move || {",
        "reads the pipe of the login shell and nothing of a bot",
    ),
    (
        "supervisor/command_guard/windows.rs",
        "std::thread::spawn(move || {",
        "reads the one answer line of the hub's control pipe and nothing of a bot",
    ),
];

fn is_test_file(path: &str) -> bool {
    path.split('/').any(|part| part == "tests")
        || path.ends_with("tests.rs")
        || path.ends_with("test.rs")
        || path.ends_with("_e2e.rs")
        || path.ends_with("_mock.rs")
}

/// `text` up to its test module.
fn production(text: &str) -> &str {
    let mut test_only = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("#[cfg(") && line.contains("test") {
            test_only.get_or_insert(at);
        } else if !line.starts_with("#[") {
            if let (Some(start), true) = (
                test_only.take(),
                line.contains("mod ") && line.trim_end().ends_with('{'),
            ) {
                return &text[..start];
            }
        }
        at += line.len();
    }
    text
}

/// The lines of `text` that start work without carrying the running bot.
fn bare_spawns(text: &str) -> Vec<(usize, String)> {
    let text = production(text);
    let mut found = Vec::new();
    for call in ["spawn(", "spawn_blocking(", "spawn_on(", "spawn_local("] {
        for (at, _) in text.match_indices(call) {
            let start = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
            let line = text[start..].lines().next().unwrap_or_default().trim();
            let before = &text[start..at];
            let argument = text[at + call.len()..].trim_start();
            // A process is spawned without an argument.
            let starts_work = (before.ends_with("::") || before.ends_with('.'))
                && !argument.starts_with(')')
                && !line.starts_with("//");
            let carries = before.ends_with("running_bot::")
                || argument.starts_with("crate::running_bot::carry")
                || argument.starts_with("ferryx_hub_core::running_bot::carry");
            if starts_work && !carries {
                let number = text[..at].matches('\n').count() + 1;
                found.push((number, line.to_owned()));
            }
        }
    }
    found
}

fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn every_spawn_of_the_hub_keeps_its_bot() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut roots = Vec::new();
    for entry in std::fs::read_dir(crates_dir).unwrap() {
        let dir = entry.unwrap().path();
        let Some(fname) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname == "ferryx-hub"
            || (fname.starts_with("ferryx-hub-")
                && fname != "ferryx-hub-proto"
                && fname != "ferryx-hub-runtime")
        {
            let src = dir.join("src");
            if src.is_dir() {
                roots.push(src);
            }
        }
    }
    roots.sort();
    let mut bare = Vec::new();
    let mut used = vec![false; EXCEPTIONS.len()];
    for root in &roots {
        let mut files = Vec::new();
        walk(root, &mut files);
        for path in files {
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            let name = name.replace('\\', "/");
            if is_test_file(&name) {
                continue;
            }
            for (number, line) in bare_spawns(&std::fs::read_to_string(&path).unwrap()) {
                let exception = EXCEPTIONS
                    .iter()
                    .position(|(file, text, _)| *file == name && line.contains(text));
                match exception {
                    Some(index) => used[index] = true,
                    None => bare.push(format!("{name}:{number}: {line}")),
                }
            }
        }
    }
    assert!(
        bare.is_empty(),
        "use crate::running_bot::spawn, or give a reason in EXCEPTIONS:\n{}",
        bare.join("\n")
    );
    assert!(
        used.iter().all(|used| *used),
        "an exception is gone: {used:?}"
    );
}

#[test]
fn the_check_sees_a_bare_spawn_and_only_that() {
    for bare in [
        "    tokio::spawn(async move {});",
        "    let t = tokio::task::spawn_blocking(work);",
        "    std::thread::spawn(\n        move || work());",
        "    children.spawn(async move { work().await });",
    ] {
        assert_eq!(bare_spawns(bare).len(), 1, "{bare}");
    }
    for carried in [
        "    crate::running_bot::spawn(async move {});",
        "    crate::running_bot::spawn_blocking(work);",
        "    children.spawn(crate::running_bot::carry(work()));",
        "    let child = command.spawn()?;",
        "    // tokio::spawn(old)",
        "#[cfg(test)]\nmod tests {\n    tokio::spawn(async {});\n}",
    ] {
        assert!(bare_spawns(carried).is_empty(), "{carried}");
    }
}
