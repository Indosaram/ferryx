//! Renders app answers as the REPL's human-readable lines.

use serde_json::Value;

use super::command::ObserveMode;
use crate::browser::model::{BrowserAutomationElement, BrowserAutomationSnapshot};

pub(super) fn with_truncation(text: &str, result: &Value) -> String {
    if result["truncated"].as_bool().unwrap_or(false) {
        format!("{text}\n(truncated)")
    } else {
        text.to_string()
    }
}

pub(super) fn tabs(result: &Value, leased: Option<&str>) -> String {
    let sessions = result["sessions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if sessions.is_empty() {
        return "no tabs visible to this controller".to_string();
    }
    sessions
        .iter()
        .map(|tab| {
            let id = tab["browserId"].as_str().unwrap_or_default();
            let marker = if Some(id) == leased { "*" } else { " " };
            // A suspended tab has no page loaded yet; leasing it loads it.
            let state = if tab["suspended"] == true {
                "  (suspended)"
            } else {
                ""
            };
            format!(
                "{marker} {id}  {}  {}  {}{state}",
                tab["engine"].as_str().unwrap_or_default(),
                tab["url"].as_str().unwrap_or_default(),
                tab["title"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn element_line(element: &BrowserAutomationElement) -> String {
    format!(
        "  {}  {}  {:?}",
        element.reference, element.role, element.name
    )
}

fn full_line(element: &BrowserAutomationElement) -> String {
    let disabled = if element.disabled { "  disabled" } else { "" };
    let checked = element
        .checked
        .map(|checked| format!("  checked={checked}"))
        .unwrap_or_default();
    format!("{}{disabled}{checked}", element_line(element))
}

pub(super) fn observation(snapshot: &BrowserAutomationSnapshot, mode: ObserveMode) -> String {
    let header = format!(
        "{} {:?} (generation {}, {} elements{})",
        snapshot.url,
        snapshot.title,
        snapshot.generation,
        snapshot.elements.len(),
        if snapshot.truncated {
            ", truncated"
        } else {
            ""
        }
    );
    let elements = snapshot.elements.iter();
    let body: Vec<String> = match mode {
        ObserveMode::Interactive => elements
            .filter(|element| !element.disabled)
            .map(element_line)
            .collect(),
        ObserveMode::Compact => vec![elements
            .map(|element| format!("{}:{}", element.reference, element.role))
            .collect::<Vec<_>>()
            .join(" ")],
        ObserveMode::Full => elements
            .map(full_line)
            .chain(
                snapshot
                    .frames
                    .iter()
                    .map(|frame| format!("  frame {} {:?}", frame.kind, frame.title)),
            )
            .collect(),
    };
    std::iter::once(header)
        .chain(body)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn refs(snapshot: &BrowserAutomationSnapshot, filter: Option<&str>) -> String {
    let needle = filter.map(str::to_lowercase);
    let lines: Vec<String> = snapshot
        .elements
        .iter()
        .filter(|element| {
            needle.as_deref().is_none_or(|needle| {
                [&element.reference, &element.role, &element.name]
                    .iter()
                    .any(|field| field.to_lowercase().contains(needle))
            })
        })
        .map(element_line)
        .collect();
    if lines.is_empty() {
        "no matching refs".to_string()
    } else {
        lines.join("\n")
    }
}
