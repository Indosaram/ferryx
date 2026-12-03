use super::*;

/// Every `PageHandler` method of the mail UI's mojom that reaches the backend.
const MOJOM: &str = include_str!("../tests/fixtures/maho_mail.mojom");

/// Methods the Chromium page handler answered itself, with no backend call behind them:
/// navigation, the browser's download directory and UI prefs, and the attachment capability
/// tokens of Chromium's file launcher. The Ferryx transport answers these on the UI side.
const UI_ONLY: &[&str] = &[
    "BeginOAuth",
    "CallBackend",
    "CancelOAuth",
    "CloseOnboarding",
    "GetBrowserUiPrefs",
    "GetDownloadDir",
    "OpenAttachment",
    "SaveAttachment",
];

fn mojom_methods() -> Vec<String> {
    let start = MOJOM
        .find("interface PageHandler {")
        .expect("PageHandler interface");
    let body = &MOJOM[start..];
    let body = &body[..body.find("\n};").expect("end of PageHandler")];
    body.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .filter_map(|line| line.split_once('(').map(|(name, _)| name.trim()))
        .filter(|name| name.chars().next().is_some_and(char::is_uppercase) && !name.contains(' '))
        .map(str::to_string)
        .collect()
}

#[test]
fn every_backend_method_of_the_ui_contract_is_dispatched() {
    let methods = mojom_methods();
    assert!(methods.len() > 150, "parsed {} methods", methods.len());
    let missing: Vec<_> = methods
        .iter()
        .filter(|name| !UI_ONLY.contains(&name.as_str()))
        .filter(|name| METHODS.binary_search(&name.as_str()).is_err())
        .collect();
    assert!(missing.is_empty(), "not dispatched: {missing:?}");
}

/// The `CallBackend` commands the mail UI's `api/index.ts` sends.
const UI_BACKEND_COMMANDS: &[&str] = &[
    "ClassifyEmail",
    "ClassifyEmailsSmart",
    "DelegateEmail",
    "GetEmailSummary",
    "GetForwardedAttachments",
    "GetReplyDraft",
    "ImportEmlContent",
    "ImportMboxContent",
    "ListBySmartCategory",
    "SendMdnReceipt",
    "SetReminder",
    "SnoozeCalendarEvent",
    "SnoozeEmail",
    "StartAutoSync",
    "StartIdleMonitor",
    "StopAutoSync",
    "StopIdleMonitor",
];

#[test]
fn every_backend_command_the_ui_sends_is_dispatched() {
    let missing: Vec<_> = UI_BACKEND_COMMANDS
        .iter()
        .filter(|c| BACKEND_COMMANDS.binary_search(c).is_err())
        .collect();
    assert!(missing.is_empty(), "not dispatched: {missing:?}");
}

#[test]
fn methods_are_sorted_and_unique() {
    assert!(METHODS.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(BACKEND_COMMANDS.windows(2).all(|pair| pair[0] < pair[1]));
}

#[tokio::test]
async fn call_backend_reads_its_command_and_json_body() {
    let error = dispatch("CallBackend", serde_json::json!(["NoSuchCommand", "{}"]))
        .await
        .unwrap_err();
    assert_eq!(error, DispatchError::UnknownMethod("NoSuchCommand".into()));
    let error = dispatch(
        "CallBackend",
        serde_json::json!(["SnoozeEmail", "not json"]),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "MAIL_INVALID_ARGUMENT");
}

#[tokio::test]
async fn an_unknown_method_is_refused_by_name() {
    let error = dispatch("NoSuchMethod", serde_json::json!([]))
        .await
        .unwrap_err();
    assert_eq!(error, DispatchError::UnknownMethod("NoSuchMethod".into()));
    assert_eq!(error.code(), "MAIL_UNKNOWN_METHOD");
}

#[tokio::test]
async fn a_wrongly_typed_argument_never_reaches_the_backend() {
    let error = dispatch("ListFolders", serde_json::json!([7]))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "MAIL_INVALID_ARGUMENT");
}

#[test]
fn reads_round_trip_through_the_backend() {
    let _guard = crate::test_support::global_ctx_guard();
    let rt = crate::runtime::runtime().unwrap();
    let ctx = crate::test_support::ctx_arc(crate::test_support::pool_with_seeded_data());
    crate::state::set_ctx(ctx).unwrap();
    let accounts = rt.block_on(dispatch("ListAccounts", serde_json::json!([])));
    let emails = rt.block_on(dispatch(
        "ListEmails",
        serde_json::json!(["acc1", "fold1", "10", 0]),
    ));
    crate::state::clear_ctx_for_test();
    let accounts = accounts.unwrap();
    let ids: Vec<_> = accounts
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["acc1", "acc2"]);
    assert_eq!(emails.unwrap().as_array().unwrap().len(), 2);
}

#[test]
fn a_backend_failure_keeps_its_message() {
    let _guard = crate::test_support::global_ctx_guard();
    let rt = crate::runtime::runtime().unwrap();
    let ctx = crate::test_support::ctx_arc(crate::test_support::pool_with_seeded_data());
    crate::state::set_ctx(ctx).unwrap();
    let result = rt.block_on(dispatch("GetEmail", serde_json::json!(["missing"])));
    crate::state::clear_ctx_for_test();
    let error = result.unwrap_err();
    assert_eq!(error.code(), "MAIL_FAILED", "{error}");
}

#[test]
fn a_call_before_the_store_is_open_is_refused() {
    let _guard = crate::test_support::global_ctx_guard();
    crate::state::clear_ctx_for_test();
    let rt = crate::runtime::runtime().unwrap();
    let error = rt
        .block_on(dispatch("ListAccounts", serde_json::json!([])))
        .unwrap_err();
    assert_eq!(error.code(), "MAIL_REJECTED");
}
