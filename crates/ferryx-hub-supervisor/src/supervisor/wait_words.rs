//! Why a message waits untyped, in the words the app shows. The words live in one file shared
//! with the app (`ui/src/lib/queueReasons.json`, read by `ui/src/lib/queueReasons.ts`), so a
//! messenger notice and the app's queue row never word one reason two ways.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

/// The daemon's reason for a message that waits while another turn runs in its pane.
pub const AGENT_BUSY: &str = "AGENT_BUSY";
/// The daemon's reason for a message that waits for the pane's agent to start.
pub const AGENT_BOOTING: &str = "AGENT_BOOTING";
/// The daemon's reason for a message that waits for an agent the pane does not run.
pub const NO_AGENT: &str = "NO_AGENT";

#[derive(Deserialize)]
struct Words {
    pill: String,
    hold: Option<String>,
}

#[derive(Deserialize)]
struct Table {
    words: HashMap<String, HashMap<String, Words>>,
    unknown: HashMap<String, Words>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ui/src/lib/queueReasons.json"
        )))
        .expect("ui/src/lib/queueReasons.json is the table of waiting reasons")
    })
}

fn language(korean: bool) -> &'static str {
    if korean {
        "ko"
    } else {
        "en"
    }
}

/// Whether `code` is a reason the table words.
pub fn is_reason(code: &str) -> bool {
    table()
        .words
        .get("en")
        .is_some_and(|words| words.contains_key(code))
}

/// The app's words for `code`: the queue row's label, or its pill where the row's plain
/// "Queued" says it; a code the table does not know reads as a plain wait, never the code.
pub fn words(code: &str, korean: bool) -> &'static str {
    let table = table();
    let words = table
        .words
        .get(language(korean))
        .and_then(|words| words.get(code))
        .unwrap_or_else(|| &table.unknown[language(korean)]);
    words.hold.as_deref().unwrap_or(&words.pill)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_the_hub_names_has_words_in_both_languages() {
        for code in [
            AGENT_BUSY,
            AGENT_BOOTING,
            NO_AGENT,
            "SCREEN_UNRECOGNIZED",
            "PROMPT_OPEN",
        ] {
            assert!(is_reason(code), "{code}");
            for korean in [false, true] {
                assert!(!words(code, korean).is_empty());
            }
        }
        assert!(words("SCREEN_UNRECOGNIZED", false).contains("Open the pane"));
        assert!(!words("SOME_NEW_REASON", false).contains("SOME"));
    }
}
