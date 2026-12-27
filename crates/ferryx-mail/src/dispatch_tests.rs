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

#[test]
fn a_changed_certificate_keeps_its_wire_code() {
    let error = DispatchError::Failed(format!(
        "Network error: {}: refused",
        ferryx_mail_core::tls::CERTIFICATE_CHANGED
    ));
    assert_eq!(error.code(), "MAIL_CERTIFICATE_CHANGED");
}

#[test]
fn a_no_trash_refusal_keeps_its_wire_code() {
    let refusal = DispatchError::Failed(
        "core error: Validation error: MAIL_NO_TRASH: this account has no Trash folder".into(),
    );
    assert_eq!(refusal.code(), "MAIL_NO_TRASH");
    assert_eq!(
        DispatchError::Failed("anything else".into()).code(),
        "MAIL_FAILED"
    );
}

#[test]
fn an_ai_not_configured_refusal_keeps_its_wire_code() {
    let refusal = DispatchError::Failed(
        "core error: Validation error: MAIL_AI_NOT_CONFIGURED: AI provider not configured".into(),
    );
    assert_eq!(refusal.code(), "MAIL_AI_NOT_CONFIGURED");
}

#[test]
fn rsvp_queue_and_pgp_passphrase_refusals_keep_their_wire_codes() {
    let code = |message: &str| DispatchError::Failed(message.into()).code();
    assert_eq!(
        code("core error: Network error: MAIL_RSVP_REPLY_QUEUED: connection refused"),
        "MAIL_RSVP_REPLY_QUEUED"
    );
    assert_eq!(
        code("core error: Validation error: MAIL_PGP_PASSPHRASE_REQUIRED: protected"),
        "MAIL_PGP_PASSPHRASE_REQUIRED"
    );
    assert_eq!(
        code("core error: Validation error: MAIL_PGP_PASSPHRASE_INCORRECT: wrong"),
        "MAIL_PGP_PASSPHRASE_INCORRECT"
    );
}

#[test]
fn owner_only_methods_are_known_methods() {
    let names = [
        "SendEmail",
        "QueueEmail",
        "FlushOutbox",
        "RetryOutboxItem",
        "ScheduleSend",
        "RescheduleScheduledSend",
        "SendScheduledNow",
        "SendMdnReceipt",
        "DelegateEmail",
        "UpdateRsvp",
        "SignEmailPgp",
        "SignEmailSmime",
        "DecryptEmailPgp",
        "DecryptEmailSmime",
        "GeneratePgpKey",
        "ImportPgpKey",
        "DeletePgpKey",
        "SetDefaultPgpKey",
        "ImportSmimeIdentity",
        "DeleteSmimeIdentity",
        "SetDefaultSmimeIdentity",
        "CleanupSmimeForAccount",
        "AddAccount",
        "UpdateAccount",
        "DeleteAccount",
        "ReconnectAccount",
        "TestConnection",
        "DiscoverMailSettings",
        "DiscoverExchange",
        "ProbeServerCertificate",
        "ProbeMicrosoftAccess",
        "OAuthStartUrl",
        "OAuthComplete",
        "OAuthLoopbackSignIn",
        "OAuthCancel",
        "RefreshOAuthToken",
        "DeleteFolder",
        "SetAppSetting",
        "UpdateBehaviorSetting",
        "SaveAiConfig",
        "DeleteAiConfig",
        "TestAiConnection",
        "MailSyncConfigure",
        "MailSyncCreate",
        "MailSyncDisable",
        "MailSyncJoin",
        "MailSyncNow",
        "MailSyncRecovery",
        "MailSyncReset",
        "CreateMailRule",
        "UpdateMailRule",
        "DeleteMailRule",
        "ReorderMailRules",
        "ImportEmlContent",
        "ImportMboxContent",
    ];
    for name in names {
        assert!(
            METHODS.contains(&name) || BACKEND_COMMANDS.contains(&name),
            "{name} is not a mail method"
        );
        let direct = owner_only_reason(name, &serde_json::json!([]));
        let backend = owner_only_reason("CallBackend", &serde_json::json!([name, "{}"]));
        assert!(
            direct.is_some() || backend.is_some(),
            "{name} is not classified"
        );
    }
}

#[test]
fn agents_keep_reads_and_the_delayed_agent_send() {
    for name in [
        "ListEmails",
        "GetEmail",
        "SearchEmails",
        "ListFolders",
        "ListAccounts",
        "MarkRead",
        "SaveDraft",
    ] {
        assert_eq!(
            owner_only_reason(name, &serde_json::json!([])),
            None,
            "{name}"
        );
    }
    for command in [
        "AgentSendEmail",
        "ListAgentSendQueue",
        "CancelAgentSend",
        "GetAppSetting",
        "ListOutbox",
    ] {
        assert_eq!(
            owner_only_reason("CallBackend", &serde_json::json!([command, "{}"])),
            None,
            "{command}"
        );
    }
}

#[test]
fn owner_sends_settings_and_secret_exports_are_owner_only() {
    assert!(owner_only_reason("CallBackend", &serde_json::json!(["SendEmail", "{}"])).is_some());
    assert!(owner_only_reason("SendEmail", &serde_json::json!(["{}"])).is_some());
    assert!(owner_only_reason(
        "SetAppSetting",
        &serde_json::json!(["mail.ai_excluded_accounts", "[]"])
    )
    .is_some());
    assert!(owner_only_reason("ExportPgpKey", &serde_json::json!(["k", true])).is_some());
    assert!(
        owner_only_reason("ExportPgpKey", &serde_json::json!(["k"])).is_some(),
        "an unreadable flag is treated as private"
    );
    assert_eq!(
        owner_only_reason("ExportPgpKey", &serde_json::json!(["k", false])),
        None
    );
    assert!(owner_only_reason(
        "CallBackend",
        &serde_json::json!([
            "ExportPgpKey",
            "{\"key_id\":\"k\",\"include_private\":true}"
        ])
    )
    .is_some());
}

#[tokio::test]
async fn stop_auto_sync_never_stops_the_daemon_owned_sync() {
    let answer = dispatch("CallBackend", serde_json::json!(["StopAutoSync", "{}"]))
        .await
        .unwrap();
    assert_eq!(answer, serde_json::json!({}));
}

#[test]
fn agent_reads_honor_the_assistant_exclusion() {
    let _guard = crate::test_support::global_ctx_guard();
    let rt = crate::runtime::runtime().unwrap();
    let pool = crate::test_support::pool_with_seeded_data();
    pool.get()
        .unwrap()
        .execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, '[\"acc1\"]')",
            [crate::read::AI_EXCLUDED_KEY],
        )
        .unwrap();
    crate::state::set_ctx(crate::test_support::ctx_arc(pool)).unwrap();
    let owner = rt.block_on(dispatch(
        "SearchEmails",
        serde_json::json!([r#"{"query":"Hello"}"#]),
    ));
    let agent = rt.block_on(dispatch(
        "AgentSearchEmails",
        serde_json::json!([r#"{"query":"Hello"}"#]),
    ));
    let agent_get = rt.block_on(dispatch("AgentGetEmail", serde_json::json!(["em1"])));
    let agent_inbox = rt.block_on(dispatch("AgentListInbox", serde_json::json!([10, 0])));
    crate::state::clear_ctx_for_test();
    assert_eq!(
        owner.unwrap()["emails"].as_array().unwrap().len(),
        2,
        "the owner's search is unchanged"
    );
    assert!(agent.unwrap()["emails"].as_array().unwrap().is_empty());
    let refused = agent_get.unwrap_err();
    assert_eq!(refused.code(), crate::read::ASSISTANT_EXCLUDED, "{refused}");
    assert!(agent_inbox.unwrap().as_array().unwrap().is_empty());
}

#[test]
fn otp_requires_a_page_origin() {
    let rt = crate::runtime::runtime().unwrap();
    let error = rt
        .block_on(dispatch(
            "ExtractOtp",
            serde_json::json!(["", "", "code", 600]),
        ))
        .unwrap_err();
    assert_eq!(error.code(), "MAIL_INVALID_ARGUMENT", "{error}");
    let error = rt
        .block_on(dispatch(
            "ExtractOtp",
            serde_json::json!(["", "", "code", -5, "https://example.com"]),
        ))
        .unwrap_err();
    assert_eq!(error.code(), "MAIL_INVALID_ARGUMENT", "{error}");
}
