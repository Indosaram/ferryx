//! "Attach agent to this tab" and the page context an agent prompt carries (desktop chrome only).
//!
//! Attaching pairs a fresh controller on the desktop user's click (the click is the approval a
//! CLI pairing waits for), writes its credential where `ferryx-cli browser --controller <uuid>`
//! finds it, hands it the tab's lease and opens the origin grant card. The agent pane itself is
//! spawned by the app chrome through agent control; this module never starts a process.
//!
//! The page context is read host-side through the same text observe `browser snapshot --mode
//! text` runs (redacted the same way), bounded to [`PAGE_CONTEXT_MAX_BYTES`] with the cut
//! marked. A private tab is read only when the request says the user asked for it.

use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use tauri::{AppHandle, State};

use super::authority::{AuthorityState, Origin};
use super::catalog::GrantScope;
use super::protocol::{ApprovalId, AuthorityError, ControllerId};
use super::{client, redact, service};
use crate::browser::BrowserManager;
use crate::ipc::browser_cli::BrowserCliResponse;
use crate::ipc::error::{IpcError, IpcErrorCode};

/// Most bytes of page text one context carries.
pub const PAGE_CONTEXT_MAX_BYTES: usize = 16 * 1024;
/// Most bytes of selected text one context carries.
pub const SELECTION_MAX_BYTES: usize = 4 * 1024;
/// Appended where page text was cut.
pub const TRUNCATION_MARK: &str = "\n[page text truncated]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachReply {
    pub controller_id: String,
    pub label: String,
    /// The exact origin the grant card asks for; `None` for a page no grant can name
    /// (`about:blank`, `file:`), where the agent asks once it navigates.
    pub origin: Option<String>,
    pub approval_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageContext {
    pub browser_id: String,
    pub url: String,
    pub title: String,
    pub selection: Option<String>,
    pub text: String,
    pub truncated: bool,
}

/// The grant an attached agent starts with: read and interact on the tab's exact origin. The
/// attach click approves pairing, not breadth, so it stays exact; an agent that needs a
/// `*.<domain>` or all-sites grant asks for it through `grant`, which opens its own card.
fn request_attach_grant(
    state: &mut AuthorityState,
    controller: ControllerId,
    url: &str,
    now: Instant,
) -> Result<Option<(String, ApprovalId)>, AuthorityError> {
    let Ok(origin) = Origin::parse(url) else {
        return Ok(None);
    };
    let approval = state.request_origin_grant(
        controller,
        origin.as_str(),
        &[GrantScope::Read, GrantScope::Interact],
        now,
    )?;
    Ok(Some((origin.as_str().to_string(), approval)))
}

/// Pairs `controller`, hands it the tab and opens its grant card, all under one lock.
fn attach_in_state(
    state: &mut AuthorityState,
    controller: ControllerId,
    label: &str,
    secret: &str,
    browser_id: &str,
    url: &str,
    now: Instant,
) -> Result<Option<(String, ApprovalId)>, AuthorityError> {
    state.pair_from_desktop(controller, label, secret)?;
    let result = state
        .hand_lease(controller, browser_id, now)
        .and_then(|()| request_attach_grant(state, controller, url, now));
    if result.is_err() {
        // Nothing half-attached stays behind.
        state.revoke(&controller, now);
    }
    result
}

/// Cuts `text` to at most `max` bytes on a char boundary; `true` when something was cut.
fn cut(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Bounds a context: selection to [`SELECTION_MAX_BYTES`], page text so that text plus the
/// truncation mark fits [`PAGE_CONTEXT_MAX_BYTES`]. Both are redacted again here, so a
/// selection read from the page gets the same pass as the observed text.
pub fn bound_page_context(
    browser_id: String,
    url: &str,
    title: &str,
    selection: Option<&str>,
    text: &str,
    observed_truncated: bool,
) -> PageContext {
    let selection = selection
        .map(str::trim)
        .filter(|selection| !selection.is_empty())
        .map(|selection| {
            let redacted = redact::redact_text(selection);
            let (kept, _) = cut(&redacted, SELECTION_MAX_BYTES);
            kept.to_string()
        });
    let redacted = redact::redact_text(text);
    let (kept, cut_here) = cut(&redacted, PAGE_CONTEXT_MAX_BYTES - TRUNCATION_MARK.len());
    let truncated = cut_here || observed_truncated;
    let text = if truncated {
        format!("{kept}{TRUNCATION_MARK}")
    } else {
        kept.to_string()
    };
    PageContext {
        browser_id,
        url: redact::redact_url(url),
        title: redact::redact_text(title).into_owned(),
        selection,
        text,
        truncated,
    }
}

/// The page's selected text, read in the agent world. Its answer is page data, never trusted:
/// it is bounded and redacted by [`bound_page_context`].
const SELECTION_SCRIPT: &str = r#"(function(){try{var s=window.getSelection();return JSON.stringify(s?String(s).slice(0,8192):"");}catch(e){return JSON.stringify("");}})()"#;

fn parse_selection(raw: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    // A webview answers the script's JSON string once more encoded.
    for _ in 0..2 {
        match value {
            serde_json::Value::String(text) => {
                match serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(inner @ serde_json::Value::String(_)) => value = inner,
                    _ => return Some(text),
                }
            }
            _ => return None,
        }
    }
    value.as_str().map(str::to_string)
}

fn private_refused() -> IpcError {
    IpcError::new(
        IpcErrorCode::PermissionDenied,
        "this is a private tab: its page is read only when you ask for it",
    )
    .with_details(serde_json::json!({ "reason": "privateTab" }))
}

/// "Attach agent to this tab": pairs a controller for the agent the app is about to spawn.
#[tauri::command]
pub async fn cmd_browser_agent_attach<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    label: String,
) -> Result<AttachReply, IpcError> {
    service::desktop_only(&webview)?;
    service::ensure_loaded().await?;
    let url = manager.get_state(&browser_id)?.url;
    let controller = ControllerId::generate();
    let secret = client::new_controller_secret();
    let label: String = label.chars().filter(|c| !c.is_control()).take(64).collect();
    let label = if label.trim().is_empty() {
        "Attached agent".to_string()
    } else {
        label.trim().to_string()
    };
    {
        let (id, label, secret) = (controller.to_string(), label.clone(), secret.clone());
        crate::ipc::run_blocking(move || {
            let dir = client::store_dir().ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    "cannot locate the Ferryx data directory",
                )
            })?;
            client::store_attached_credential(&dir, &id, &label, &secret)
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        })
        .await?;
    }
    let grant = service::with_state(|state| {
        attach_in_state(
            state,
            controller,
            &label,
            &secret,
            &browser_id,
            &url,
            Instant::now(),
        )
    })?;
    service::persist().await?;
    service::notify_approvals_app(&app);
    Ok(AttachReply {
        controller_id: controller.to_string(),
        label,
        origin: grant.as_ref().map(|(origin, _)| origin.clone()),
        approval_id: grant.map(|(_, approval)| approval.to_string()),
    })
}

/// The bounded, redacted page context of one tab. `allow_private` is the user's explicit ask
/// (a click on that tab); without it a private tab is refused with `PERMISSION_DENIED`.
#[tauri::command]
pub async fn cmd_browser_page_context<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    allow_private: Option<bool>,
) -> Result<PageContext, IpcError> {
    service::desktop_only(&webview)?;
    let state = manager.get_state(&browser_id)?;
    if state.profile_id.is_private() && allow_private != Some(true) {
        return Err(private_refused());
    }
    let manager = manager.inner().clone();
    let observed = crate::ipc::browser_cli::browser_text_snapshot(
        &app,
        &manager,
        browser_id.clone(),
        Some(PAGE_CONTEXT_MAX_BYTES as u32),
    )
    .await?;
    let BrowserCliResponse::SnapshotText {
        url,
        title,
        text,
        truncated,
        ..
    } = observed
    else {
        return Err(IpcError::internal("unexpected text snapshot answer"));
    };
    let selection =
        super::page::eval_agent(&app, &manager, &browser_id, SELECTION_SCRIPT.to_string())
            .await
            .ok()
            .and_then(|raw| parse_selection(&raw));
    Ok(bound_page_context(
        browser_id,
        &url,
        &title,
        selection.as_deref(),
        &text,
        truncated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn attaching_pairs_hands_the_lease_and_opens_one_grant_card() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        let grant = attach_in_state(
            &mut state,
            id,
            "Claude Code",
            SECRET,
            "b1",
            "https://example.com/a?b",
            now,
        )
        .unwrap()
        .expect("an http page asks for a grant");
        assert_eq!(grant.0, "https://example.com:443");
        assert_eq!(
            state.lease_holder("b1", now).map(|(holder, _)| holder),
            Some(id)
        );
        let pending = state.pending_approvals(now);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, grant.1);
        assert!(
            !state.has_grant(&id, "https://example.com/", GrantScope::Read),
            "the card grants, not the click"
        );
    }

    #[test]
    fn a_blank_page_attaches_without_a_card_and_a_failure_leaves_nothing_paired() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        assert_eq!(
            attach_in_state(&mut state, id, "Codex", SECRET, "b1", "about:blank", now).unwrap(),
            None
        );
        assert!(state.pending_approvals(now).is_empty());
        let other = ControllerId::generate();
        assert!(attach_in_state(
            &mut state,
            other,
            "Codex",
            "short",
            "b2",
            "https://a.test",
            now
        )
        .is_err());
        assert!(state.authenticate(&other.to_string(), "short").is_err());
    }

    #[test]
    fn page_context_is_bounded_marked_and_redacted() {
        let long = "word ".repeat(10_000);
        let context = bound_page_context(
            "b1".into(),
            "https://a.test/?token=abc",
            "T",
            None,
            &long,
            false,
        );
        assert!(context.truncated);
        assert!(context.text.len() <= PAGE_CONTEXT_MAX_BYTES);
        assert!(context.text.ends_with(TRUNCATION_MARK));
        assert_eq!(context.selection, None);

        let short = bound_page_context(
            "b1".into(),
            "https://a.test/",
            "T",
            Some("  "),
            "hello",
            false,
        );
        assert!(!short.truncated);
        assert_eq!(short.text, "hello");
        assert_eq!(short.selection, None);

        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let redacted = bound_page_context(
            "b1".into(),
            "https://a.test/",
            "T",
            Some(secret),
            secret,
            false,
        );
        assert!(!redacted.text.contains(secret));
        assert!(!redacted.selection.unwrap().contains(secret));

        let multibyte = "가".repeat(PAGE_CONTEXT_MAX_BYTES);
        let cut_context = bound_page_context(
            "b1".into(),
            "https://a.test/",
            "T",
            Some(&multibyte),
            &multibyte,
            false,
        );
        assert!(cut_context.text.len() <= PAGE_CONTEXT_MAX_BYTES);
        assert!(cut_context.selection.unwrap().len() <= SELECTION_MAX_BYTES);
        // An observe the page already cut is marked too.
        assert!(
            bound_page_context("b1".into(), "https://a.test/", "T", None, "x", true)
                .text
                .ends_with(TRUNCATION_MARK)
        );
    }

    #[test]
    fn a_selection_answer_is_read_once_or_twice_encoded() {
        assert_eq!(parse_selection(r#""hello""#).as_deref(), Some("hello"));
        assert_eq!(parse_selection(r#""\"hello\"""#).as_deref(), Some("hello"));
        assert_eq!(parse_selection("42"), None);
        assert_eq!(parse_selection("not json"), None);
    }
}
