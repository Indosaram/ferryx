//! A messenger is named only by its adapter. A literal id anywhere else is either a feature only
//! that messenger has, listed below with its reason, or a name table that belongs on
//! [`ferryx_hub_engine::chat::adapter::ChannelAdapter`].
use std::path::Path;

use ferryx_hub_engine::chat::adapter::{adapters, ChannelAdapter};
use ferryx_hub_engine::chat::memory_adapter::MemoryAdapter;

/// Sources that may name a messenger, by path under `src`, and why.
const ALLOWED: &[(&str, &str)] = &[
    ("bin/feedback_replay.rs", "replays recorded Slack feedback"),
    ("chat/buttons.rs", "the Slack button helper's environment"),
    ("chat/commands.rs", "Slack slash commands"),
    (
        "chat/intake.rs",
        "Slack message ids keep the form checkpoint imports wrote",
    ),
    ("chat/router.rs", "the two transports of the lane router"),
    ("commitments.rs", "promises tracked in Slack threads"),
    (
        "cron_remediate.rs",
        "remediation reports into the Slack home channel",
    ),
    (
        "hub_env.rs",
        "the Telegram settings the daemon environment may carry",
    ),
    ("import.rs", "omo's Slack config section"),
    ("inbox.rs", "the Slack and Discord inbox sources"),
    ("inbox_cards.rs", "Slack inbox cards"),
    ("inbox_cards/approval.rs", "Slack inbox card clicks"),
    (
        "inbox_watch.rs",
        "the inbox watchers, each a source of its own",
    ),
    ("judge.rs", "judges Slack reports"),
    ("lanes/threads.rs", "Slack thread references of lanes"),
    ("mcp.rs", "Slack sessions of the Slack owner"),
    ("mirror.rs", "Slack DMs addressed by user id"),
    ("outbound_rate.rs", "the Slack Web API's post body"),
    ("report_adoption.rs", "adopts messages already in Slack"),
    ("report_mutation.rs", "edits Slack report cards"),
    (
        "supervisor/admission.rs",
        "the Slack owner principal `slack:<team>:<user>`",
    ),
    (
        "supervisor/app_work/project.rs",
        "work named by a Slack thread",
    ),
    (
        "supervisor/obligations/lifecycle.rs",
        "requests stored before every messenger had one form",
    ),
    ("supervisor/setup.rs", "the Slack owner principal"),
    (
        "supervisor/store/identity.rs",
        "the Slack owner principal `slack:<team>:<user>`",
    ),
    ("voice_session.rs", "Discord voice"),
];

/// The shipped messengers; the in-memory one's id is an ordinary word.
fn messengers() -> impl Iterator<Item = &'static str> {
    adapters()
        .iter()
        .map(|adapter| adapter.id())
        .filter(|id| *id != MemoryAdapter.id())
}

/// Its own adapter files, and test code.
fn exempt(path: &str) -> bool {
    path.ends_with("tests.rs")
        || path.ends_with("_regressions.rs")
        || path.contains("/tests/")
        || path == "supervisor/fake_core_host.rs"
        || path == "chat/memory_adapter.rs"
        || path == "chat/test_messengers.rs"
        || messengers().any(|id| path.starts_with(&format!("chat/{id}")))
}

/// Whether `line` holds a quoted messenger id, alone or as a `<id>:` prefix.
fn names_a_messenger(line: &str) -> bool {
    messengers().any(|id| {
        ['"', '\''].iter().any(|quote| {
            line.match_indices(&format!("{quote}{id}"))
                .any(|(at, found)| line[at + found.len()..].starts_with([*quote, ':']))
        })
    })
}

/// The lines before the file's test module.
fn product_lines(source: &str) -> impl Iterator<Item = &str> {
    let lines: Vec<&str> = source.lines().collect();
    let end = lines
        .windows(2)
        .position(|pair| {
            let (attribute, item) = (pair[0].trim(), pair[1].trim());
            attribute.starts_with("#[cfg(")
                && attribute.contains("test")
                && item.contains("mod ")
                && item.ends_with('{')
        })
        .unwrap_or(lines.len());
    lines.into_iter().take(end)
}

fn scan(root: &Path, folder: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(folder).expect("a source folder") {
        let path = entry.expect("a source entry").path();
        if path.is_dir() {
            scan(root, &path, found);
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .expect("under the root")
            .to_string_lossy()
            .replace('\\', "/");
        if exempt(&relative) || ALLOWED.iter().any(|(allowed, _)| *allowed == relative) {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a source file");
        found.extend(
            product_lines(&source)
                .filter(|line| !line.trim_start().starts_with("//") && names_a_messenger(line))
                .map(|line| format!("{relative}: {}", line.trim())),
        );
    }
}

#[test]
fn a_messenger_is_named_only_by_its_adapter_and_the_allowed_features() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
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
            let root = dir.join("src");
            if root.is_dir() {
                scan(&root, &root, &mut found);
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}
