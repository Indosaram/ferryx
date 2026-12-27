//! One entry point for the mail surface: `dispatch(method, args)`.
//!
//! The method names and argument names are the ones the mail UI sends: every `PageHandler`
//! method of Maho's `maho_mail.mojom` (camelCase arguments, as the generated bindings
//! serialized them) plus the `CallBackend` commands its helper answered (snake_case keys
//! inside the JSON body). Each arm hands the arguments to the backend's existing entry point
//! and waits for its single completion callback, so the backend keeps one call contract.
//! Generated from `maho_mail.mojom` and `maho_mail_helper_main.cc` at
//! `Project-Maho/maho-browser@c2830251`; regenerate rather than edit arms by hand.

use std::ffi::{c_void, CStr, CString};
use std::os::raw::c_char;

use serde_json::Value;

use crate::ffi::read_api::MahoMailReadCallback;

use crate::ffi::agent_send_delay::MahoMailAgentSendEmail;
use crate::ffi::agent_send_delay::MahoMailCancelAgentSend;
use crate::ffi::agent_send_delay::MahoMailListAgentSendQueue;
use crate::ffi::ai_api::MahoMailAdjustTone;
use crate::ffi::ai_api::MahoMailClassifyEmail;
use crate::ffi::ai_api::MahoMailDeleteAiConfig;
use crate::ffi::ai_api::MahoMailGetAiActionHistory;
use crate::ffi::ai_api::MahoMailGetAiConfig;
use crate::ffi::ai_api::MahoMailGetAutoDraftForEmail;
use crate::ffi::ai_api::MahoMailGetEmailSummary;
use crate::ffi::ai_api::MahoMailGetReplyDraft;
use crate::ffi::ai_api::MahoMailNaturalLanguageSearch;
use crate::ffi::ai_api::MahoMailSaveAiConfig;
use crate::ffi::ai_api::MahoMailTestAiConnection;
use crate::ffi::ai_api::MahoMailTranslateText;
use crate::ffi::ai_api::MahoMailUpdateAutoDraftStatus;
use crate::ffi::calendar_api::MahoMailAutoImportCalendarEvents;
use crate::ffi::calendar_api::MahoMailCheckEventConflict;
use crate::ffi::calendar_api::MahoMailCreateCalendarCategory;
use crate::ffi::calendar_api::MahoMailCreateCalendarEvent;
use crate::ffi::calendar_api::MahoMailDeleteCalendarCategory;
use crate::ffi::calendar_api::MahoMailDeleteCalendarEvent;
use crate::ffi::calendar_api::MahoMailDuplicateCalendarEvent;
use crate::ffi::calendar_api::MahoMailExportCalendarIcs;
use crate::ffi::calendar_api::MahoMailGenerateRsvpReply;
use crate::ffi::calendar_api::MahoMailGetCalendarEvent;
use crate::ffi::calendar_api::MahoMailGoogleCalendarFreeBusy;
use crate::ffi::calendar_api::MahoMailGoogleCalendarMoveEvent;
use crate::ffi::calendar_api::MahoMailImportCalendarEvent;
use crate::ffi::calendar_api::MahoMailListAccountCalendars;
use crate::ffi::calendar_api::MahoMailListCalendarCategories;
use crate::ffi::calendar_api::MahoMailListCalendarEvents;
use crate::ffi::calendar_api::MahoMailSearchCalendarEvents;
use crate::ffi::calendar_api::MahoMailSetCalendarVisibility;
use crate::ffi::calendar_api::MahoMailSnoozeCalendarEvent;
use crate::ffi::calendar_api::MahoMailSubscribeHolidayCalendar;
use crate::ffi::calendar_api::MahoMailSyncGoogleCalendar;
use crate::ffi::calendar_api::MahoMailUpdateCalendarCategory;
use crate::ffi::calendar_api::MahoMailUpdateCalendarEvent;
use crate::ffi::calendar_api::MahoMailUpdateRsvp;
use crate::ffi::compose_api::MahoMailDelegateEmail;
use crate::ffi::compose_api::MahoMailDeleteOutboxItem;
use crate::ffi::compose_api::MahoMailDownloadAttachment;
use crate::ffi::compose_api::MahoMailFlushOutbox;
use crate::ffi::compose_api::MahoMailGetForwardedAttachments;
use crate::ffi::compose_api::MahoMailGetReplyContext;
use crate::ffi::compose_api::MahoMailListOutbox;
use crate::ffi::compose_api::MahoMailQueueEmail;
use crate::ffi::compose_api::MahoMailRetryOutboxItem;
use crate::ffi::compose_api::MahoMailSaveDraft;
use crate::ffi::compose_api::MahoMailSendEmail;
use crate::ffi::compose_api::MahoMailSendMdnReceipt;
use crate::ffi::compose_api::MahoMailUpdateDraft;
use crate::ffi::crypto_api::MahoMailCleanupSmimeForAccount;
use crate::ffi::crypto_api::MahoMailDecryptEmailPgp;
use crate::ffi::crypto_api::MahoMailDecryptEmailSmime;
use crate::ffi::crypto_api::MahoMailDeletePgpKey;
use crate::ffi::crypto_api::MahoMailDeleteSmimeIdentity;
use crate::ffi::crypto_api::MahoMailEncryptAttachmentPgp;
use crate::ffi::crypto_api::MahoMailEncryptEmailPgp;
use crate::ffi::crypto_api::MahoMailEncryptEmailSmime;
use crate::ffi::crypto_api::MahoMailExportPgpKey;
use crate::ffi::crypto_api::MahoMailExportSmimeCert;
use crate::ffi::crypto_api::MahoMailGeneratePgpKey;
use crate::ffi::crypto_api::MahoMailImportPgpKey;
use crate::ffi::crypto_api::MahoMailImportSmimeIdentity;
use crate::ffi::crypto_api::MahoMailListPgpKeys;
use crate::ffi::crypto_api::MahoMailListSmimeIdentities;
use crate::ffi::crypto_api::MahoMailSetDefaultPgpKey;
use crate::ffi::crypto_api::MahoMailSetDefaultSmimeIdentity;
use crate::ffi::crypto_api::MahoMailSignEmailPgp;
use crate::ffi::crypto_api::MahoMailSignEmailSmime;
use crate::ffi::crypto_api::MahoMailVerifyEmailPgp;
use crate::ffi::crypto_api::MahoMailVerifyEmailSmimeFrom;
use crate::ffi::data_api::MahoMailCreateContactGroup;
use crate::ffi::data_api::MahoMailCreateSignature;
use crate::ffi::data_api::MahoMailCreateTemplate;
use crate::ffi::data_api::MahoMailDeleteContactGroup;
use crate::ffi::data_api::MahoMailDeleteSignature;
use crate::ffi::data_api::MahoMailDeleteTemplate;
use crate::ffi::data_api::MahoMailListContactGroups;
use crate::ffi::data_api::MahoMailListSignatures;
use crate::ffi::data_api::MahoMailListTemplates;
use crate::ffi::data_api::MahoMailListVipContacts;
use crate::ffi::data_api::MahoMailPopulateContactsFromHistory;
use crate::ffi::data_api::MahoMailSearchContactGroups;
use crate::ffi::data_api::MahoMailSearchContacts;
use crate::ffi::data_api::MahoMailToggleVip;
use crate::ffi::data_api::MahoMailUpdateContactGroup;
use crate::ffi::data_api::MahoMailUpdateSignature;
use crate::ffi::data_api::MahoMailUpdateTemplate;
use crate::ffi::io_api::MahoMailGetAppSetting;
use crate::ffi::io_api::MahoMailImportEmlContent;
use crate::ffi::io_api::MahoMailImportMboxContent;
use crate::ffi::io_api::MahoMailMd5Hash;
use crate::ffi::io_api::MahoMailSetAppSetting;
use crate::ffi::onboarding_api::MahoMailAddAccount;
use crate::ffi::onboarding_api::MahoMailDeleteAccount;
use crate::ffi::onboarding_api::MahoMailGetAccount;
use crate::ffi::onboarding_api::MahoMailOAuthComplete;
use crate::ffi::onboarding_api::MahoMailOAuthStartUrl;
use crate::ffi::onboarding_api::MahoMailReconnectAccount;
use crate::ffi::onboarding_api::MahoMailRefreshOAuthToken;
use crate::ffi::onboarding_api::MahoMailTestConnection;
use crate::ffi::onboarding_api::MahoMailUpdateAccount;
use crate::ffi::organize_api::handoff::{
    MahoMailAcceptScheduleHandoff, MahoMailBeginScheduleHandoff, MahoMailCancelScheduleHandoff,
    MahoMailQueryScheduleHandoff, MahoMailSettleScheduleHandoff,
};
use crate::ffi::organize_api::MahoMailAddLabelToEmail;
use crate::ffi::organize_api::MahoMailCancelScheduledSend;
use crate::ffi::organize_api::MahoMailClassifyEmailsSmart;
use crate::ffi::organize_api::MahoMailClearReminder;
use crate::ffi::organize_api::MahoMailCreateLabel;
use crate::ffi::organize_api::MahoMailCreateMailRule;
use crate::ffi::organize_api::MahoMailDeleteLabel;
use crate::ffi::organize_api::MahoMailDeleteMailRule;
use crate::ffi::organize_api::MahoMailDeleteSavedSearch;
use crate::ffi::organize_api::MahoMailFilterMutedMessageIds;
use crate::ffi::organize_api::MahoMailIsThreadMuted;
use crate::ffi::organize_api::MahoMailListBySmartCategory;
use crate::ffi::organize_api::MahoMailListEmailLabels;
use crate::ffi::organize_api::MahoMailListLabels;
use crate::ffi::organize_api::MahoMailListMailRules;
use crate::ffi::organize_api::MahoMailListMutedThreads;
use crate::ffi::organize_api::MahoMailListPinnedEmails;
use crate::ffi::organize_api::MahoMailListReminders;
use crate::ffi::organize_api::MahoMailListSavedSearches;
use crate::ffi::organize_api::MahoMailListScheduledSends;
use crate::ffi::organize_api::MahoMailListSnoozedEmails;
use crate::ffi::organize_api::MahoMailMuteThread;
use crate::ffi::organize_api::MahoMailPinEmail;
use crate::ffi::organize_api::MahoMailRemoveLabelFromEmail;
use crate::ffi::organize_api::MahoMailReorderMailRules;
use crate::ffi::organize_api::MahoMailRescheduleScheduledSend;
use crate::ffi::organize_api::MahoMailRetryScheduledSend;
use crate::ffi::organize_api::MahoMailSaveSearch;
use crate::ffi::organize_api::MahoMailScheduleSend;
use crate::ffi::organize_api::MahoMailSendScheduledNow;
use crate::ffi::organize_api::MahoMailSetReminder;
use crate::ffi::organize_api::MahoMailSnoozeEmail;
use crate::ffi::organize_api::MahoMailStartScheduler;
use crate::ffi::organize_api::MahoMailStopScheduler;
use crate::ffi::organize_api::MahoMailUnmuteThread;
use crate::ffi::organize_api::MahoMailUnpinEmail;
use crate::ffi::organize_api::MahoMailUnsnoozeEmail;
use crate::ffi::organize_api::MahoMailUpdateMailRule;
use crate::ffi::organize_api::{MahoMailGetEmailNote, MahoMailSetEmailNote};
use crate::ffi::otp_api::MahoMailExtractOtp;
use crate::ffi::read_api::MahoMailGetEmail;
use crate::ffi::read_api::MahoMailListAccounts;
use crate::ffi::read_api::MahoMailListEmails;
use crate::ffi::read_api::MahoMailListFolders;
use crate::ffi::read_api::MahoMailListThread;
use crate::ffi::read_api::MahoMailSearchEmails;
use crate::ffi::write_api::MahoMailBatchDelete;
use crate::ffi::write_api::MahoMailBatchMarkRead;
use crate::ffi::write_api::MahoMailBatchMarkUnread;
use crate::ffi::write_api::MahoMailBatchMove;
use crate::ffi::write_api::MahoMailBatchPermanentDelete;
use crate::ffi::write_api::MahoMailBatchToggleStar;
use crate::ffi::write_api::MahoMailCreateFolder;
use crate::ffi::write_api::MahoMailDeleteEmail;
use crate::ffi::write_api::MahoMailDeleteFolder;
use crate::ffi::write_api::MahoMailFlushPendingMutations;
use crate::ffi::write_api::MahoMailGetFolderCounts;
use crate::ffi::write_api::MahoMailGetPendingMutationCount;
use crate::ffi::write_api::MahoMailListPendingMutations;
use crate::ffi::write_api::MahoMailMarkRead;
use crate::ffi::write_api::MahoMailMarkUnread;
use crate::ffi::write_api::MahoMailMoveEmail;
use crate::ffi::write_api::MahoMailPermanentDeleteEmail;
use crate::ffi::write_api::MahoMailRenameFolder;
use crate::ffi::write_api::MahoMailSyncFolder;
use crate::ffi::write_api::MahoMailSyncFolders;
use crate::ffi::write_api::MahoMailToggleStar;

/// A call the dispatcher refused before it reached the backend, or the backend's own refusal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DispatchError {
    /// No backend method by this name.
    #[error("unknown mail method: {0}")]
    UnknownMethod(String),
    /// A required argument is missing or has the wrong type.
    #[error("invalid argument {name}: {reason}")]
    InvalidArgument { name: String, reason: String },
    /// The backend did not accept the call (not initialized, invalid input it validated).
    #[error("the mail backend refused {0}")]
    Rejected(String),
    /// The backend ran the call and reported a failure; the text is the backend's message.
    #[error("{0}")]
    Failed(String),
}

impl DispatchError {
    /// Stable wire code for structured IPC errors.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownMethod(_) => "MAIL_UNKNOWN_METHOD",
            Self::InvalidArgument { .. } => "MAIL_INVALID_ARGUMENT",
            Self::Rejected(_) => "MAIL_REJECTED",
            // The backend's own structured refusals keep their code (B10).
            Self::Failed(message) if message.contains(crate::ffi::write_api::MAIL_NO_TRASH) => {
                crate::ffi::write_api::MAIL_NO_TRASH
            }
            // B14: a server change that would reuse the stored secret.
            Self::Failed(message)
                if message.contains(crate::ffi::onboarding_api::MAIL_CREDENTIALS_REQUIRED) =>
            {
                crate::ffi::onboarding_api::MAIL_CREDENTIALS_REQUIRED
            }
            // A pinned loopback certificate changed: the UI asks to confirm the new one.
            Self::Failed(message)
                if message.contains(ferryx_mail_core::tls::CERTIFICATE_CHANGED) =>
            {
                ferryx_mail_core::tls::CERTIFICATE_CHANGED
            }
            // An RSVP saved while its organizer reply waits offline in the queue.
            Self::Failed(message)
                if message.contains(crate::ffi::calendar_api::MAIL_RSVP_REPLY_QUEUED) =>
            {
                crate::ffi::calendar_api::MAIL_RSVP_REPLY_QUEUED
            }
            // A protected PGP private key: the UI asks for its passphrase.
            Self::Failed(message)
                if message.contains(crate::ffi::crypto_api::MAIL_PGP_PASSPHRASE_REQUIRED) =>
            {
                crate::ffi::crypto_api::MAIL_PGP_PASSPHRASE_REQUIRED
            }
            Self::Failed(message)
                if message.contains(crate::ffi::crypto_api::MAIL_PGP_PASSPHRASE_INCORRECT) =>
            {
                crate::ffi::crypto_api::MAIL_PGP_PASSPHRASE_INCORRECT
            }
            // No AI provider configured: the UI offers the AI settings.
            Self::Failed(message)
                if message.contains(crate::ffi::ai_api::MAIL_AI_NOT_CONFIGURED) =>
            {
                crate::ffi::ai_api::MAIL_AI_NOT_CONFIGURED
            }
            // An agent-facing read of an account the owner keeps from the assistant (A3).
            Self::Failed(message) if message.contains(crate::read::ASSISTANT_EXCLUDED) => {
                crate::read::ASSISTANT_EXCLUDED
            }
            // Microsoft Graph calendar permission needs one-click incremental OAuth consent.
            Self::Failed(message) if message.contains(crate::account::CALENDAR_REAUTH_REQUIRED) => {
                crate::account::CALENDAR_REAUTH_REQUIRED
            }
            // Decision sync refusals lead with their code.
            Self::Failed(message) => crate::decision_sync::CODES
                .iter()
                .find(|code| message.starts_with(&format!("{code}:")))
                .copied()
                .unwrap_or("MAIL_FAILED"),
        }
    }
}

/// Why a mail method is the machine owner's alone, or `None` when any local client of the
/// daemon may call it (reads, flag changes, drafts, agent sends).
///
/// `method` is a [`METHODS`] name; for `CallBackend` the command in `args[0]` is classified.
/// The daemon refuses an owner-only method to a process running inside a Ferryx pane, so an
/// agent there can read mail (subject to the per-account assistant switch) and send through
/// `AgentSendEmail`, whose undo window it cannot skip, but cannot send as the owner, export or
/// use secret keys, or change accounts, settings, AI endpoints or rules.
pub fn owner_only_reason(method: &str, args: &Value) -> Option<&'static str> {
    let (name, body) = if method == "CallBackend" {
        let command = args.get(0).and_then(Value::as_str).unwrap_or_default();
        let body = args
            .get(1)
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(Value::Null);
        (command, body)
    } else {
        (method, Value::Null)
    };
    match name {
        "SendEmail"
        | "QueueEmail"
        | "FlushOutbox"
        | "RetryOutboxItem"
        | "ScheduleSend"
        | "RetryScheduledSend"
        | "RescheduleScheduledSend"
        | "SendScheduledNow"
        | "SendMdnReceipt"
        | "AcceptScheduleHandoff"
        | "BeginScheduleHandoff"
        | "CancelScheduleHandoff"
        | "SettleScheduleHandoff"
        | "DelegateEmail"
        | "UpdateRsvp" => Some("sends mail as the owner"),
        // A public key export is harmless; the private half, or an unreadable flag, is not.
        "ExportPgpKey" => {
            let include_private = if method == "CallBackend" {
                body.get("include_private").and_then(Value::as_bool)
            } else {
                args.get(1).and_then(Value::as_bool)
            };
            (include_private != Some(false)).then_some("exports a private key")
        }
        "SignEmailPgp" | "SignEmailSmime" | "DecryptEmailPgp" | "DecryptEmailSmime" => {
            Some("uses the owner's private key")
        }
        "GeneratePgpKey"
        | "ImportPgpKey"
        | "DeletePgpKey"
        | "SetDefaultPgpKey"
        | "ImportSmimeIdentity"
        | "DeleteSmimeIdentity"
        | "SetDefaultSmimeIdentity"
        | "CleanupSmimeForAccount" => Some("changes the owner's keys"),
        "AddAccount"
        | "UpdateAccount"
        | "DeleteAccount"
        | "ReconnectAccount"
        | "TestConnection"
        | "DiscoverMailSettings"
        | "DiscoverExchange"
        | "ProbeServerCertificate"
        | "ProbeMicrosoftAccess"
        | "OAuthStartUrl"
        | "OAuthComplete"
        | "OAuthLoopbackSignIn"
        | "OAuthCancel"
        | "RefreshOAuthToken"
        | "DeleteFolder" => Some("changes mail accounts"),
        "SetAppSetting"
        | "UpdateBehaviorSetting"
        | "SaveAiConfig"
        | "DeleteAiConfig"
        | "TestAiConnection" => Some("changes mail settings"),
        "CreateMailRule"
        | "UpdateMailRule"
        | "DeleteMailRule"
        | "ReorderMailRules"
        | "ApproveSender"
        | "BlockSender"
        | "UnblockSender"
        | "SetGatekeeperEnabled" => Some("changes mail rules"),
        "ConfigureCaldav" => Some("changes mail accounts"),
        // Holds the account session and hands out the sync key.
        "MailSyncConfigure" | "MailSyncCreate" | "MailSyncDisable" | "MailSyncJoin"
        | "MailSyncNow" | "MailSyncRecovery" | "MailSyncReset" => Some("changes mail settings"),
        "ImportEmlContent" | "ImportMboxContent" => Some("imports mail into the store"),
        _ => None,
    }
}

/// Every method `dispatch` answers, sorted.
pub const METHODS: &[&str] = &[
    "AcceptScheduleHandoff",
    "AddAccount",
    "AddLabelToEmail",
    "AdjustTone",
    "AgentGetEmail",
    "AgentListInbox",
    "AgentSearchEmails",
    "ApproveSender",
    "AutoImportCalendarEvents",
    "BatchDelete",
    "BatchMarkRead",
    "BatchMarkUnread",
    "BatchMove",
    "BatchPermanentDelete",
    "BatchToggleStar",
    "BeginScheduleHandoff",
    "BlockSender",
    "CallBackend",
    "CancelScheduleHandoff",
    "CancelScheduledSend",
    "CheckEventConflict",
    "ClassifyEmail",
    "CleanupSmimeForAccount",
    "ClearReminder",
    "ConfigureCaldav",
    "CreateCalendarCategory",
    "CreateCalendarEvent",
    "CreateContactGroup",
    "CreateFolder",
    "CreateLabel",
    "CreateMailRule",
    "CreateSignature",
    "CreateTemplate",
    "DecryptEmailPgp",
    "DecryptEmailSmime",
    "DeleteAccount",
    "DeleteAiConfig",
    "DeleteCalendarCategory",
    "DeleteCalendarEvent",
    "DeleteContactGroup",
    "DeleteEmail",
    "DeleteFolder",
    "DeleteLabel",
    "DeleteMailRule",
    "DeleteOutboxItem",
    "DeletePgpKey",
    "DeleteSavedSearch",
    "DeleteSignature",
    "DeleteSmimeIdentity",
    "DeleteTemplate",
    "DiscoverExchange",
    "DiscoverMailSettings",
    "DownloadAttachment",
    "DuplicateCalendarEvent",
    "EncryptAttachmentPgp",
    "EncryptEmailPgp",
    "EncryptEmailSmime",
    "ExportCalendarIcs",
    "ExportPgpKey",
    "ExportSmimeCert",
    "ExtractOtp",
    "FilterMutedMessageIds",
    "FlushOutbox",
    "FlushPendingMutations",
    "GeneratePgpKey",
    "GenerateRsvpReply",
    "GetAccount",
    "GetAccountCapabilities",
    "GetAiActionHistory",
    "GetAiConfig",
    "GetAppSetting",
    "GetAutoDraftForEmail",
    "GetCalendarEvent",
    "GetEmail",
    "GetEmailNote",
    "GetEmailSummary",
    "GetFolderCounts",
    "GetPendingMutationCount",
    "GetReplyContext",
    "GetReplyDraft",
    "GetUnreadSummary",
    "GoogleCalendarFreeBusy",
    "GoogleCalendarMoveEvent",
    "ImportCalendarEvent",
    "ImportPgpKey",
    "ImportSmimeIdentity",
    "IsThreadMuted",
    "ListAccountCalendars",
    "ListAccounts",
    "ListCalendarCategories",
    "ListCalendarEvents",
    "ListContactGroups",
    "ListEmailLabels",
    "ListEmails",
    "ListFolders",
    "ListGatekeeperPending",
    "ListLabels",
    "ListMailRules",
    "ListMutedThreads",
    "ListOutbox",
    "ListPendingMutations",
    "ListPgpKeys",
    "ListPinnedEmails",
    "ListReminders",
    "ListSavedSearches",
    "ListScheduledSends",
    "ListScreenedSenders",
    "ListSignatures",
    "ListSmimeIdentities",
    "ListSnoozedEmails",
    "ListTemplates",
    "ListThread",
    "ListVipContacts",
    "MailSyncConfigure",
    "MailSyncCreate",
    "MailSyncDisable",
    "MailSyncJoin",
    "MailSyncNow",
    "MailSyncRecovery",
    "MailSyncReset",
    "MailSyncStatus",
    "MarkRead",
    "MarkUnread",
    "Md5Hash",
    "MoveEmail",
    "MuteThread",
    "NaturalLanguageSearch",
    "OAuthCancel",
    "OAuthComplete",
    "OAuthLoopbackSignIn",
    "OAuthStartUrl",
    "PermanentDeleteEmail",
    "PinEmail",
    "PopulateContactsFromHistory",
    "ProbeMicrosoftAccess",
    "ProbeServerCertificate",
    "QueryScheduleHandoff",
    "QueueEmail",
    "ReconnectAccount",
    "RefreshOAuthToken",
    "RemoveLabelFromEmail",
    "RenameFolder",
    "ReorderMailRules",
    "RescheduleScheduledSend",
    "RetryOutboxItem",
    "RetryScheduledSend",
    "SaveAiConfig",
    "SaveDraft",
    "SaveSearch",
    "ScheduleSend",
    "SearchCalendarEvents",
    "SearchContactGroups",
    "SearchContacts",
    "SearchEmails",
    "SearchEmailsRemote",
    "SendEmail",
    "SendScheduledNow",
    "SetAppSetting",
    "SetCalendarVisibility",
    "SetDefaultPgpKey",
    "SetDefaultSmimeIdentity",
    "SetEmailNote",
    "SetGatekeeperEnabled",
    "SetReminder",
    "SettleScheduleHandoff",
    "SignEmailPgp",
    "SignEmailSmime",
    "SnoozeEmail",
    "StartAllAccountSync",
    "StartScheduler",
    "StopScheduler",
    "SubscribeHolidayCalendar",
    "SyncAccountCalendar",
    "SyncFolder",
    "SyncFolders",
    "SyncGoogleCalendar",
    "TestAiConnection",
    "TestConnection",
    "ToggleStar",
    "ToggleVip",
    "TranslateText",
    "UnblockSender",
    "UnmuteThread",
    "UnpinEmail",
    "UnsnoozeEmail",
    "UpdateAccount",
    "UpdateAutoDraftStatus",
    "UpdateBehaviorSetting",
    "UpdateCalendarCategory",
    "UpdateCalendarEvent",
    "UpdateContactGroup",
    "UpdateDraft",
    "UpdateMailRule",
    "UpdateRsvp",
    "UpdateSignature",
    "UpdateTemplate",
    "VerifyEmailPgp",
    "VerifyEmailSmime",
];

/// Every command the `CallBackend` method answers, sorted.
pub const BACKEND_COMMANDS: &[&str] = &[
    "AddLabelToEmail",
    "AdjustTone",
    "AgentSendEmail",
    "AutoImportCalendarEvents",
    "CancelAgentSend",
    "CancelScheduledSend",
    "ClassifyEmail",
    "ClassifyEmailsSmart",
    "CleanupSmimeForAccount",
    "ClearReminder",
    "CreateCalendarEvent",
    "CreateContactGroup",
    "CreateLabel",
    "CreateMailRule",
    "CreateSignature",
    "CreateTemplate",
    "DecryptEmailPgp",
    "DecryptEmailSmime",
    "DelegateEmail",
    "DeleteAiConfig",
    "DeleteCalendarEvent",
    "DeleteContactGroup",
    "DeleteLabel",
    "DeleteMailRule",
    "DeleteOutboxItem",
    "DeletePgpKey",
    "DeleteSavedSearch",
    "DeleteSignature",
    "DeleteSmimeIdentity",
    "DeleteTemplate",
    "DownloadAttachment",
    "EncryptAttachmentPgp",
    "EncryptEmailPgp",
    "EncryptEmailSmime",
    "ExportPgpKey",
    "ExportSmimeCert",
    "FilterMutedMessageIds",
    "FlushOutbox",
    "GeneratePgpKey",
    "GenerateRsvpReply",
    "GetAiActionHistory",
    "GetAiConfig",
    "GetAppSetting",
    "GetAutoDraftForEmail",
    "GetCalendarEvent",
    "GetEmailSummary",
    "GetForwardedAttachments",
    "GetReplyContext",
    "GetReplyDraft",
    "GoogleCalendarMoveEvent",
    "ImportEmlContent",
    "ImportMboxContent",
    "ImportPgpKey",
    "ImportSmimeIdentity",
    "IsThreadMuted",
    "ListAgentSendQueue",
    "ListBySmartCategory",
    "ListCalendarEvents",
    "ListContactGroups",
    "ListEmailLabels",
    "ListLabels",
    "ListMailRules",
    "ListMutedThreads",
    "ListOutbox",
    "ListPgpKeys",
    "ListPinnedEmails",
    "ListReminders",
    "ListSavedSearches",
    "ListScheduledSends",
    "ListSignatures",
    "ListSmimeIdentities",
    "ListSnoozedEmails",
    "ListTemplates",
    "ListVipContacts",
    "Md5Hash",
    "MuteThread",
    "NaturalLanguageSearch",
    "PinEmail",
    "QueueEmail",
    "RemoveLabelFromEmail",
    "ReorderMailRules",
    "RetryOutboxItem",
    "RetryScheduledSend",
    "SaveAiConfig",
    "SaveDraft",
    "SaveSearch",
    "ScheduleSend",
    "SearchCalendarEvents",
    "SearchContactGroups",
    "SearchContacts",
    "SendEmail",
    "SendMdnReceipt",
    "SetAppSetting",
    "SetDefaultPgpKey",
    "SetDefaultSmimeIdentity",
    "SetReminder",
    "SignEmailPgp",
    "SignEmailSmime",
    "SnoozeCalendarEvent",
    "SnoozeEmail",
    "StartAutoSync",
    "StartIdleMonitor",
    "StartScheduler",
    "StopAutoSync",
    "StopIdleMonitor",
    "StopScheduler",
    "SyncGoogleCalendar",
    "TestAiConnection",
    "ToggleVip",
    "TranslateText",
    "UnmuteThread",
    "UnpinEmail",
    "UnsnoozeEmail",
    "UpdateAutoDraftStatus",
    "UpdateCalendarEvent",
    "UpdateContactGroup",
    "UpdateDraft",
    "UpdateMailRule",
    "UpdateRsvp",
    "UpdateSignature",
    "UpdateTemplate",
    "VerifyEmailPgp",
    "VerifyEmailSmime",
];

/// Runs one mail method. For a mojom method `args` is the positional argument array the UI
/// passed (`handler.listEmails(accountId, folderId, limit, offset)`); for a `CallBackend`
/// command it is the command's JSON body object. Success is the backend's JSON result, parsed.
pub async fn dispatch(method: &str, args: Value) -> Result<Value, DispatchError> {
    let args = Args(args);
    let pending = match method {
        "AddAccount" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailAddAccount(request_json.as_ptr(), cb, ud)
            })
        }
        "AddLabelToEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            let label_id = cstr(args.str(1, "label_id")?)?;
            call(method, |cb, ud| {
                MahoMailAddLabelToEmail(email_id.as_ptr(), label_id.as_ptr(), cb, ud)
            })
        }
        // Agent-facing reads (`ferryx-cli mail list/search/read`): unlike the owner's
        // ListEmails/SearchEmails/GetEmail they honor `mail.ai_excluded_accounts` (A3).
        "AgentGetEmail" => {
            let email_id = args.str(0, "email_id")?;
            return crate::read::assistant::get(email_id)
                .await
                .map_err(assistant_error);
        }
        "AgentListInbox" => {
            let limit = args.i64(0, "limit")?;
            let offset = args.i64(1, "offset")?;
            let limit = if limit <= 0 { 50 } else { limit };
            return crate::read::assistant::list_inbox(limit, offset)
                .await
                .map_err(assistant_error);
        }
        "AgentSearchEmails" => {
            let query_json = args.str(0, "query_json")?;
            return crate::read::assistant::search(query_json)
                .await
                .map_err(assistant_error);
        }
        "AdjustTone" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailAdjustTone(request_json.as_ptr(), cb, ud)
            })
        }
        "ApproveSender" => {
            let account_id = args.str(0, "account_id")?;
            let sender_email = args.str(1, "sender_email")?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let approved = tokio::task::spawn_blocking(move || {
                crate::ffi::gatekeeper_api::approve_sender(&ctx, &account_id, &sender_email)
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("ApproveSender join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(approved)
                .map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "AutoImportCalendarEvents" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let email_id = cstr(args.str(1, "email_id")?)?;
            let body_html = cstr(args.str(2, "body_html")?)?;
            let body_text = cstr(args.str(3, "body_text")?)?;
            call(method, |cb, ud| {
                MahoMailAutoImportCalendarEvents(
                    account_id.as_ptr(),
                    email_id.as_ptr(),
                    body_html.as_ptr(),
                    body_text.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "BatchDelete" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailBatchDelete(request_json.as_ptr(), cb, ud)
            })
        }
        "BlockSender" => {
            let account_id = args.str(0, "account_id")?;
            let sender_email = args.str(1, "sender_email")?;
            let move_existing = match args.at(2) {
                None | Some(Value::Null) => true,
                _ => args.bool(2, "move_existing")?,
            };
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let moved = tokio::task::spawn_blocking(move || {
                crate::ffi::gatekeeper_api::block_sender(
                    &ctx,
                    &account_id,
                    &sender_email,
                    move_existing,
                )
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("BlockSender join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return Ok(serde_json::json!({ "moved": moved }));
        }
        "BatchPermanentDelete" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailBatchPermanentDelete(request_json.as_ptr(), cb, ud)
            })
        }
        "BatchMarkRead" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailBatchMarkRead(request_json.as_ptr(), cb, ud)
            })
        }
        "BatchMarkUnread" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailBatchMarkUnread(request_json.as_ptr(), cb, ud)
            })
        }
        "BatchMove" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailBatchMove(request_json.as_ptr(), cb, ud)
            })
        }
        "BatchToggleStar" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailBatchToggleStar(request_json.as_ptr(), cb, ud)
            })
        }
        "CancelScheduledSend" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailCancelScheduledSend(id.as_ptr(), cb, ud)
            })
        }
        "CheckEventConflict" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let dtstart = cstr(args.str(1, "dtstart")?)?;
            let dtend = cstr(args.str(2, "dtend")?)?;
            let exclude_event_id = cstr(args.str(3, "exclude_event_id")?)?;
            call(method, |cb, ud| {
                MahoMailCheckEventConflict(
                    account_id.as_ptr(),
                    dtstart.as_ptr(),
                    dtend.as_ptr(),
                    exclude_event_id.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ClassifyEmail" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let request_json = cstr(args.str(1, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailClassifyEmail(account_id.as_ptr(), request_json.as_ptr(), cb, ud)
            })
        }
        "CleanupSmimeForAccount" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailCleanupSmimeForAccount(account_id.as_ptr(), cb, ud)
            })
        }
        "ClearReminder" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailClearReminder(email_id.as_ptr(), cb, ud)
            })
        }
        "ConfigureCaldav" => {
            let account_id = args.str(0, "account_id")?;
            let url = args.str(1, "url")?;
            let username = args.str(2, "username")?;
            let password = args.str(3, "password")?;
            let password_opt = if password.is_empty() {
                None
            } else {
                Some(password)
            };
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let config = tokio::task::spawn_blocking(move || {
                crate::ffi::calendar_providers::caldav::configure_caldav(
                    &ctx,
                    &account_id,
                    &url,
                    &username,
                    password_opt.as_deref(),
                )
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("ConfigureCaldav join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(config).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "CreateCalendarCategory" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let name = cstr(args.str(1, "name")?)?;
            let color = cstr(args.str(2, "color")?)?;
            call(method, |cb, ud| {
                MahoMailCreateCalendarCategory(
                    account_id.as_ptr(),
                    name.as_ptr(),
                    color.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "CreateCalendarEvent" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailCreateCalendarEvent(request_json.as_ptr(), cb, ud)
            })
        }
        "CreateContactGroup" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let name = cstr(args.str(1, "name")?)?;
            let member_emails_json = cstr(args.str(2, "member_emails_json")?)?;
            call(method, |cb, ud| {
                MahoMailCreateContactGroup(
                    account_id.as_ptr(),
                    name.as_ptr(),
                    member_emails_json.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "CreateFolder" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let folder_name = cstr(args.str(1, "folder_name")?)?;
            call(method, |cb, ud| {
                MahoMailCreateFolder(account_id.as_ptr(), folder_name.as_ptr(), cb, ud)
            })
        }
        "CreateLabel" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailCreateLabel(request_json.as_ptr(), cb, ud)
            })
        }
        "CreateMailRule" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailCreateMailRule(request_json.as_ptr(), cb, ud)
            })
        }
        "CreateSignature" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailCreateSignature(request_json.as_ptr(), cb, ud)
            })
        }
        "CreateTemplate" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailCreateTemplate(request_json.as_ptr(), cb, ud)
            })
        }
        "DecryptEmailPgp" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailDecryptEmailPgp(request_json.as_ptr(), cb, ud)
            })
        }
        "DecryptEmailSmime" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailDecryptEmailSmime(request_json.as_ptr(), cb, ud)
            })
        }
        "DeleteAccount" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteAccount(account_id.as_ptr(), cb, ud)
            })
        }
        "DeleteAiConfig" => {
            let feature = cstr(args.str(0, "feature")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteAiConfig(feature.as_ptr(), cb, ud)
            })
        }
        "DeleteCalendarCategory" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteCalendarCategory(id.as_ptr(), cb, ud)
            })
        }
        "DeleteCalendarEvent" => {
            let event_id = cstr(args.str(0, "event_id")?)?;
            let delete_scope = cstr(args.str(1, "delete_scope")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteCalendarEvent(event_id.as_ptr(), delete_scope.as_ptr(), cb, ud)
            })
        }
        "DeleteContactGroup" => {
            let group_id = cstr(args.str(0, "group_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteContactGroup(group_id.as_ptr(), cb, ud)
            })
        }
        "DeleteEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteEmail(email_id.as_ptr(), cb, ud)
            })
        }
        "DeleteFolder" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let folder_id = cstr(args.str(1, "folder_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteFolder(account_id.as_ptr(), folder_id.as_ptr(), cb, ud)
            })
        }
        "DeleteLabel" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| MahoMailDeleteLabel(id.as_ptr(), cb, ud))
        }
        "DeleteMailRule" => {
            let rule_id = cstr(args.str(0, "rule_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteMailRule(rule_id.as_ptr(), cb, ud)
            })
        }
        "DeleteOutboxItem" => {
            let item_id = cstr(args.str(0, "item_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteOutboxItem(item_id.as_ptr(), cb, ud)
            })
        }
        "DeletePgpKey" => {
            let key_id = cstr(args.str(0, "key_id")?)?;
            call(method, |cb, ud| {
                MahoMailDeletePgpKey(key_id.as_ptr(), cb, ud)
            })
        }
        "DeleteSavedSearch" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteSavedSearch(id.as_ptr(), cb, ud)
            })
        }
        "DeleteSignature" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteSignature(id.as_ptr(), cb, ud)
            })
        }
        "DeleteSmimeIdentity" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailDeleteSmimeIdentity(id.as_ptr(), cb, ud)
            })
        }
        "DeleteTemplate" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| MahoMailDeleteTemplate(id.as_ptr(), cb, ud))
        }
        "DownloadAttachment" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let email_uid = args.i64(1, "email_uid")?;
            let folder_id = cstr(args.str(2, "folder_id")?)?;
            let part_id = cstr(args.str(3, "part_id")?)?;
            let filename = cstr(args.str(4, "filename")?)?;
            call(method, |cb, ud| {
                MahoMailDownloadAttachment(
                    account_id.as_ptr(),
                    email_uid,
                    folder_id.as_ptr(),
                    part_id.as_ptr(),
                    filename.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "DuplicateCalendarEvent" => {
            let event_id = cstr(args.str(0, "event_id")?)?;
            call(method, |cb, ud| {
                MahoMailDuplicateCalendarEvent(event_id.as_ptr(), cb, ud)
            })
        }
        "EncryptAttachmentPgp" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailEncryptAttachmentPgp(request_json.as_ptr(), cb, ud)
            })
        }
        "EncryptEmailPgp" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailEncryptEmailPgp(request_json.as_ptr(), cb, ud)
            })
        }
        "EncryptEmailSmime" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailEncryptEmailSmime(request_json.as_ptr(), cb, ud)
            })
        }
        "ExportCalendarIcs" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailExportCalendarIcs(request_json.as_ptr(), cb, ud)
            })
        }
        "ExportPgpKey" => {
            let key_id = cstr(args.str(0, "key_id")?)?;
            let include_private = args.bool(1, "include_private")?;
            call(method, |cb, ud| {
                MahoMailExportPgpKey(key_id.as_ptr(), include_private, cb, ud)
            })
        }
        "ExportSmimeCert" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailExportSmimeCert(id.as_ptr(), cb, ud)
            })
        }
        // Autofill only: the requesting page's origin (arg 4) is required so the backend
        // can bind a code to it; the look-back is clamped and excluded accounts are skipped
        // in `otp_api`.
        "ExtractOtp" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let folder_id = cstr(args.str(1, "folder_id")?)?;
            let query = cstr(args.str(2, "query")?)?;
            let max_age_seconds = args.i64(3, "max_age_seconds")?;
            let origin = args.str(4, "page_origin")?;
            if origin.trim().is_empty() {
                return Err(DispatchError::InvalidArgument {
                    name: "page_origin".into(),
                    reason: "the requesting page origin is required".into(),
                });
            }
            if max_age_seconds < 0 {
                return Err(DispatchError::InvalidArgument {
                    name: "max_age_seconds".into(),
                    reason: "must not be negative".into(),
                });
            }
            let page_origin = cstr(origin)?;
            call(method, |cb, ud| {
                MahoMailExtractOtp(
                    account_id.as_ptr(),
                    folder_id.as_ptr(),
                    query.as_ptr(),
                    max_age_seconds,
                    page_origin.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "FilterMutedMessageIds" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let message_ids_json = cstr(args.str(1, "message_ids_json")?)?;
            call(method, |cb, ud| {
                MahoMailFilterMutedMessageIds(
                    account_id.as_ptr(),
                    message_ids_json.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "FlushOutbox" => call(method, |cb, ud| MahoMailFlushOutbox(cb, ud)),
        "FlushPendingMutations" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailFlushPendingMutations(account_id.as_ptr(), cb, ud)
            })
        }
        "GeneratePgpKey" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailGeneratePgpKey(request_json.as_ptr(), cb, ud)
            })
        }
        "GenerateRsvpReply" => {
            let event_id = cstr(args.str(0, "event_id")?)?;
            let rsvp_status = cstr(args.str(1, "rsvp_status")?)?;
            let account_email = cstr(args.str(2, "account_email")?)?;
            call(method, |cb, ud| {
                MahoMailGenerateRsvpReply(
                    event_id.as_ptr(),
                    rsvp_status.as_ptr(),
                    account_email.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        // Which actions reach the account's server, so the UI can hide the others.
        "GetAccountCapabilities" => {
            let account_id = args.str(0, "account_id")?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let capabilities = tokio::task::spawn_blocking(move || {
                ctx.with_db(|conn| crate::capabilities::account_capabilities(conn, &account_id))
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("GetAccountCapabilities join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(capabilities)
                .map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "ProbeMicrosoftAccess" => {
            let account_id = args.str(0, "account_id")?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let access = tokio::task::spawn_blocking(move || {
                crate::graph::access::probe_microsoft_access(
                    &ctx.pool,
                    &ctx.credential_key,
                    &account_id,
                )
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("ProbeMicrosoftAccess join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(access).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "GetAccount" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailGetAccount(account_id.as_ptr(), cb, ud)
            })
        }
        "GetAiActionHistory" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let limit = args.i64(1, "limit")?;
            call(method, |cb, ud| {
                MahoMailGetAiActionHistory(account_id.as_ptr(), limit, cb, ud)
            })
        }
        "GetAiConfig" => {
            let feature = cstr(args.str(0, "feature")?)?;
            call(method, |cb, ud| {
                MahoMailGetAiConfig(feature.as_ptr(), cb, ud)
            })
        }
        "GetAppSetting" => {
            let key = cstr(args.str(0, "key")?)?;
            call(method, |cb, ud| MahoMailGetAppSetting(key.as_ptr(), cb, ud))
        }
        "GetAutoDraftForEmail" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let email_id = cstr(args.str(1, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailGetAutoDraftForEmail(account_id.as_ptr(), email_id.as_ptr(), cb, ud)
            })
        }
        "GetCalendarEvent" => {
            let event_id = cstr(args.str(0, "event_id")?)?;
            call(method, |cb, ud| {
                MahoMailGetCalendarEvent(event_id.as_ptr(), cb, ud)
            })
        }
        "GetEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| MahoMailGetEmail(email_id.as_ptr(), cb, ud))
        }
        // Ferryx additions, not in the Maho mojom: the owner's private note on a message.
        "GetEmailNote" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailGetEmailNote(email_id.as_ptr(), cb, ud)
            })
        }
        "SetEmailNote" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            let body = cstr(args.str(1, "body")?)?;
            call(method, |cb, ud| {
                MahoMailSetEmailNote(email_id.as_ptr(), body.as_ptr(), cb, ud)
            })
        }
        "GetEmailSummary" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let request_json = cstr(args.str(1, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailGetEmailSummary(account_id.as_ptr(), request_json.as_ptr(), cb, ud)
            })
        }
        "GetFolderCounts" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailGetFolderCounts(account_id.as_ptr(), cb, ud)
            })
        }
        "GetPendingMutationCount" => call(method, |cb, ud| MahoMailGetPendingMutationCount(cb, ud)),
        "GetReplyContext" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailGetReplyContext(email_id.as_ptr(), cb, ud)
            })
        }
        "GetReplyDraft" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let request_json = cstr(args.str(1, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailGetReplyDraft(account_id.as_ptr(), request_json.as_ptr(), cb, ud)
            })
        }
        "GetUnreadSummary" => {
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let summary =
                tokio::task::spawn_blocking(move || crate::read::get_unread_summary(&ctx))
                    .await
                    .map_err(|e| {
                        DispatchError::Failed(format!("GetUnreadSummary join error: {e}"))
                    })?
                    .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(summary).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "GoogleCalendarFreeBusy" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailGoogleCalendarFreeBusy(request_json.as_ptr(), cb, ud)
            })
        }
        "GoogleCalendarMoveEvent" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let calendar_id = cstr(args.str(1, "calendar_id")?)?;
            let event_id = cstr(args.str(2, "event_id")?)?;
            let destination_calendar_id = cstr(args.str(3, "destination_calendar_id")?)?;
            call(method, |cb, ud| {
                MahoMailGoogleCalendarMoveEvent(
                    account_id.as_ptr(),
                    calendar_id.as_ptr(),
                    event_id.as_ptr(),
                    destination_calendar_id.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ImportCalendarEvent" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let email_id = cstr(args.str(1, "email_id")?)?;
            let ics_data = cstr(args.str(2, "ics_data")?)?;
            call(method, |cb, ud| {
                MahoMailImportCalendarEvent(
                    account_id.as_ptr(),
                    email_id.as_ptr(),
                    ics_data.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ImportPgpKey" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailImportPgpKey(request_json.as_ptr(), cb, ud)
            })
        }
        "ImportSmimeIdentity" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailImportSmimeIdentity(request_json.as_ptr(), cb, ud)
            })
        }
        "IsThreadMuted" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let message_id = cstr(args.str(1, "message_id")?)?;
            call(method, |cb, ud| {
                MahoMailIsThreadMuted(account_id.as_ptr(), message_id.as_ptr(), cb, ud)
            })
        }
        "ListAccountCalendars" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListAccountCalendars(account_id.as_ptr(), cb, ud)
            })
        }
        "ListAccounts" => call(method, |cb, ud| MahoMailListAccounts(cb, ud)),
        "ListCalendarCategories" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListCalendarCategories(account_id.as_ptr(), cb, ud)
            })
        }
        "ListCalendarEvents" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let from_date = cstr(args.str(1, "from_date")?)?;
            let to_date = cstr(args.str(2, "to_date")?)?;
            call(method, |cb, ud| {
                MahoMailListCalendarEvents(
                    account_id.as_ptr(),
                    from_date.as_ptr(),
                    to_date.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ListContactGroups" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListContactGroups(account_id.as_ptr(), cb, ud)
            })
        }
        "ListEmailLabels" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailListEmailLabels(email_id.as_ptr(), cb, ud)
            })
        }
        "ListEmails" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let folder_id = cstr(args.str(1, "folder_id")?)?;
            let limit = args.i64(2, "limit")?;
            let offset = args.i64(3, "offset")?;
            call(method, |cb, ud| {
                MahoMailListEmails(
                    account_id.as_ptr(),
                    folder_id.as_ptr(),
                    limit,
                    offset,
                    cb,
                    ud,
                )
            })
        }
        "ListFolders" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListFolders(account_id.as_ptr(), cb, ud)
            })
        }
        "ListGatekeeperPending" => {
            let account_id = args.str(0, "account_id")?;
            let account_opt = if account_id.trim().is_empty() {
                None
            } else {
                Some(account_id)
            };
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let items = tokio::task::spawn_blocking(move || {
                crate::ffi::gatekeeper_api::list_gatekeeper_pending(&ctx, account_opt.as_deref())
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("ListGatekeeperPending join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(items).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "ListLabels" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListLabels(account_id.as_ptr(), cb, ud)
            })
        }
        "ListMailRules" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListMailRules(account_id.as_ptr(), cb, ud)
            })
        }
        "ListMutedThreads" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListMutedThreads(account_id.as_ptr(), cb, ud)
            })
        }
        "ListOutbox" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListOutbox(account_id.as_ptr(), cb, ud)
            })
        }
        "ListPendingMutations" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListPendingMutations(account_id.as_ptr(), cb, ud)
            })
        }
        "ListPgpKeys" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListPgpKeys(account_id.as_ptr(), cb, ud)
            })
        }
        "ListPinnedEmails" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListPinnedEmails(account_id.as_ptr(), cb, ud)
            })
        }
        "ListReminders" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListReminders(account_id.as_ptr(), cb, ud)
            })
        }
        "ListSavedSearches" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListSavedSearches(account_id.as_ptr(), cb, ud)
            })
        }
        "ListScheduledSends" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListScheduledSends(account_id.as_ptr(), cb, ud)
            })
        }
        "ListScreenedSenders" => {
            let account_id = args.str(0, "account_id")?;
            let status = args.str(1, "status")?;
            let account_opt = if account_id.trim().is_empty() {
                None
            } else {
                Some(account_id)
            };
            let status_opt = if status.trim().is_empty() {
                None
            } else {
                Some(status)
            };
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let items = tokio::task::spawn_blocking(move || {
                crate::ffi::gatekeeper_api::list_screened_senders(
                    &ctx,
                    account_opt.as_deref(),
                    status_opt.as_deref(),
                )
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("ListScreenedSenders join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(items).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "ListSignatures" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListSignatures(account_id.as_ptr(), cb, ud)
            })
        }
        "ListSmimeIdentities" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListSmimeIdentities(account_id.as_ptr(), cb, ud)
            })
        }
        "ListSnoozedEmails" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListSnoozedEmails(account_id.as_ptr(), cb, ud)
            })
        }
        "ListTemplates" => call(method, |cb, ud| MahoMailListTemplates(cb, ud)),
        "ListThread" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let message_id = cstr(args.str(1, "message_id")?)?;
            call(method, |cb, ud| {
                MahoMailListThread(account_id.as_ptr(), message_id.as_ptr(), cb, ud)
            })
        }
        "ListVipContacts" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailListVipContacts(account_id.as_ptr(), cb, ud)
            })
        }
        "MarkRead" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| MahoMailMarkRead(email_id.as_ptr(), cb, ud))
        }
        "MarkUnread" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailMarkUnread(email_id.as_ptr(), cb, ud)
            })
        }
        "Md5Hash" => {
            let input = cstr(args.str(0, "input")?)?;
            call(method, |cb, ud| MahoMailMd5Hash(input.as_ptr(), cb, ud))
        }
        "MoveEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            let target_folder_id = cstr(args.str(1, "target_folder_id")?)?;
            call(method, |cb, ud| {
                MahoMailMoveEmail(email_id.as_ptr(), target_folder_id.as_ptr(), cb, ud)
            })
        }
        "MuteThread" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let message_id = cstr(args.str(1, "message_id")?)?;
            call(method, |cb, ud| {
                MahoMailMuteThread(account_id.as_ptr(), message_id.as_ptr(), cb, ud)
            })
        }
        "NaturalLanguageSearch" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailNaturalLanguageSearch(request_json.as_ptr(), cb, ud)
            })
        }
        "OAuthComplete" => {
            let state = cstr(args.str(0, "state")?)?;
            let code = cstr(args.str(1, "code")?)?;
            call(method, |cb, ud| {
                MahoMailOAuthComplete(state.as_ptr(), code.as_ptr(), cb, ud)
            })
        }
        "OAuthStartUrl" => {
            let provider = cstr(args.str(0, "provider")?)?;
            let client_id = cstr(args.str(1, "client_id")?)?;
            let redirect_uri = cstr(args.str(2, "redirect_uri")?)?;
            call(method, |cb, ud| {
                MahoMailOAuthStartUrl(
                    provider.as_ptr(),
                    client_id.as_ptr(),
                    redirect_uri.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        // Confirmed permanent delete (B10): the UI calls this only after the user
        // accepted a `MAIL_NO_TRASH` refusal of `DeleteEmail`.
        "PermanentDeleteEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailPermanentDeleteEmail(email_id.as_ptr(), cb, ud)
            })
        }
        "PinEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| MahoMailPinEmail(email_id.as_ptr(), cb, ud))
        }
        "PopulateContactsFromHistory" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailPopulateContactsFromHistory(account_id.as_ptr(), cb, ud)
            })
        }
        "QueueEmail" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailQueueEmail(request_json.as_ptr(), cb, ud)
            })
        }
        "ReconnectAccount" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailReconnectAccount(account_id.as_ptr(), cb, ud)
            })
        }
        "RefreshOAuthToken" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailRefreshOAuthToken(account_id.as_ptr(), cb, ud)
            })
        }
        "RemoveLabelFromEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            let label_id = cstr(args.str(1, "label_id")?)?;
            call(method, |cb, ud| {
                MahoMailRemoveLabelFromEmail(email_id.as_ptr(), label_id.as_ptr(), cb, ud)
            })
        }
        "RenameFolder" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let folder_id = cstr(args.str(1, "folder_id")?)?;
            let new_name = cstr(args.str(2, "new_name")?)?;
            call(method, |cb, ud| {
                MahoMailRenameFolder(
                    account_id.as_ptr(),
                    folder_id.as_ptr(),
                    new_name.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ReorderMailRules" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let rule_ids_json = cstr(args.str(1, "rule_ids_json")?)?;
            call(method, |cb, ud| {
                MahoMailReorderMailRules(account_id.as_ptr(), rule_ids_json.as_ptr(), cb, ud)
            })
        }
        "RetryOutboxItem" => {
            let item_id = cstr(args.str(0, "item_id")?)?;
            call(method, |cb, ud| {
                MahoMailRetryOutboxItem(item_id.as_ptr(), cb, ud)
            })
        }
        "RescheduleScheduledSend" => {
            let id = cstr(args.str(0, "id")?)?;
            let scheduled_at = cstr(args.str(1, "scheduled_at")?)?;
            call(method, |cb, ud| {
                MahoMailRescheduleScheduledSend(id.as_ptr(), scheduled_at.as_ptr(), cb, ud)
            })
        }
        "SendScheduledNow" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailSendScheduledNow(id.as_ptr(), cb, ud)
            })
        }
        "RetryScheduledSend" => {
            let id = cstr(args.str(0, "id")?)?;
            call(method, |cb, ud| {
                MahoMailRetryScheduledSend(id.as_ptr(), cb, ud)
            })
        }
        "SaveAiConfig" => {
            let config_json = cstr(args.str(0, "config_json")?)?;
            call(method, |cb, ud| {
                MahoMailSaveAiConfig(config_json.as_ptr(), cb, ud)
            })
        }
        "SaveDraft" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailSaveDraft(request_json.as_ptr(), cb, ud)
            })
        }
        "SaveSearch" => {
            let name = cstr(args.str(0, "name")?)?;
            let query = cstr(args.str(1, "query")?)?;
            let account_id = cstr(args.str(2, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailSaveSearch(name.as_ptr(), query.as_ptr(), account_id.as_ptr(), cb, ud)
            })
        }
        "AcceptScheduleHandoff" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailAcceptScheduleHandoff(request_json.as_ptr(), cb, ud)
            })
        }
        "QueryScheduleHandoff" => {
            let id = cstr(args.str(0, "schedule_id")?)?;
            call(method, |cb, ud| {
                MahoMailQueryScheduleHandoff(id.as_ptr(), cb, ud)
            })
        }
        "CancelScheduleHandoff" => {
            let id = cstr(args.str(0, "schedule_id")?)?;
            call(method, |cb, ud| {
                MahoMailCancelScheduleHandoff(id.as_ptr(), cb, ud)
            })
        }
        "BeginScheduleHandoff" => {
            let id = cstr(args.str(0, "id")?)?;
            let host = cstr(args.str(1, "host")?)?;
            let label = cstr(args.str(2, "label")?)?;
            let resume = cstr(args.str(3, "resume")?)?;
            call(method, |cb, ud| {
                MahoMailBeginScheduleHandoff(
                    id.as_ptr(),
                    host.as_ptr(),
                    label.as_ptr(),
                    resume.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "SettleScheduleHandoff" => {
            let id = cstr(args.str(0, "id")?)?;
            let handoff_id = cstr(args.str(1, "handoff_id")?)?;
            let state = cstr(args.str(2, "state")?)?;
            let scheduled_at = cstr(args.str(3, "scheduled_at")?)?;
            call(method, |cb, ud| {
                MahoMailSettleScheduleHandoff(
                    id.as_ptr(),
                    handoff_id.as_ptr(),
                    state.as_ptr(),
                    scheduled_at.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ScheduleSend" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailScheduleSend(request_json.as_ptr(), cb, ud)
            })
        }
        "SearchCalendarEvents" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let query = cstr(args.str(1, "query")?)?;
            let limit = args.i64(2, "limit")?;
            call(method, |cb, ud| {
                MahoMailSearchCalendarEvents(account_id.as_ptr(), query.as_ptr(), limit, cb, ud)
            })
        }
        "SearchContactGroups" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let query = cstr(args.str(1, "query")?)?;
            call(method, |cb, ud| {
                MahoMailSearchContactGroups(account_id.as_ptr(), query.as_ptr(), cb, ud)
            })
        }
        "SearchContacts" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let query = cstr(args.str(1, "query")?)?;
            let limit = args.i64(2, "limit")?;
            call(method, |cb, ud| {
                MahoMailSearchContacts(account_id.as_ptr(), query.as_ptr(), limit, cb, ud)
            })
        }
        "SearchEmails" => {
            let query_json = cstr(args.str(0, "query_json")?)?;
            call(method, |cb, ud| {
                MahoMailSearchEmails(query_json.as_ptr(), cb, ud)
            })
        }
        "SearchEmailsRemote" => {
            let query_json = args.str(0, "query_json")?;
            let params: crate::read::SearchParams =
                serde_json::from_str(&query_json).map_err(|e| DispatchError::InvalidArgument {
                    name: "query_json".into(),
                    reason: e.to_string(),
                })?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let result = crate::read::search_emails_remote(ctx, params)
                .await
                .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(result).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "SendEmail" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailSendEmail(request_json.as_ptr(), cb, ud)
            })
        }
        "SetAppSetting" => {
            let key = cstr(args.str(0, "key")?)?;
            let value = cstr(args.str(1, "value")?)?;
            call(method, |cb, ud| {
                MahoMailSetAppSetting(key.as_ptr(), value.as_ptr(), cb, ud)
            })
        }
        "SetCalendarVisibility" => {
            let calendar_row_id = cstr(args.str(0, "calendar_row_id")?)?;
            let visible = args.bool(1, "visible")?;
            call(method, |cb, ud| {
                MahoMailSetCalendarVisibility(calendar_row_id.as_ptr(), visible, cb, ud)
            })
        }
        "SetDefaultPgpKey" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let key_id = cstr(args.str(1, "key_id")?)?;
            call(method, |cb, ud| {
                MahoMailSetDefaultPgpKey(account_id.as_ptr(), key_id.as_ptr(), cb, ud)
            })
        }
        "SetDefaultSmimeIdentity" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let identity_id = cstr(args.str(1, "identity_id")?)?;
            call(method, |cb, ud| {
                MahoMailSetDefaultSmimeIdentity(account_id.as_ptr(), identity_id.as_ptr(), cb, ud)
            })
        }
        "SetGatekeeperEnabled" => {
            let enabled = args.bool(0, "enabled")?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let value = tokio::task::spawn_blocking(move || {
                crate::ffi::gatekeeper_api::set_gatekeeper_enabled(&ctx, enabled)
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("SetGatekeeperEnabled join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return Ok(serde_json::json!({ "enabled": value }));
        }
        "SetReminder" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            let reminder_at = cstr(args.str(1, "reminder_at")?)?;
            call(method, |cb, ud| {
                MahoMailSetReminder(email_id.as_ptr(), reminder_at.as_ptr(), cb, ud)
            })
        }
        "SignEmailPgp" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailSignEmailPgp(request_json.as_ptr(), cb, ud)
            })
        }
        "SignEmailSmime" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailSignEmailSmime(request_json.as_ptr(), cb, ud)
            })
        }
        "SnoozeEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            let snooze_until = cstr(args.str(1, "snooze_until")?)?;
            call(method, |cb, ud| {
                MahoMailSnoozeEmail(email_id.as_ptr(), snooze_until.as_ptr(), cb, ud)
            })
        }
        "StartScheduler" => call(method, |cb, ud| MahoMailStartScheduler(cb, ud)),
        "StopScheduler" => call(method, |cb, ud| MahoMailStopScheduler(cb, ud)),
        "SubscribeHolidayCalendar" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let locale_code = cstr(args.str(1, "locale_code")?)?;
            call(method, |cb, ud| {
                MahoMailSubscribeHolidayCalendar(account_id.as_ptr(), locale_code.as_ptr(), cb, ud)
            })
        }
        "SyncAccountCalendar" => {
            let account_id = args.str(0, "account_id")?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            let result = crate::ffi::calendar_providers::sync_account_calendar(&ctx, &account_id)
                .await
                .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(result).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "SyncFolder" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let folder_id = cstr(args.str(1, "folder_id")?)?;
            call(method, |cb, ud| {
                MahoMailSyncFolder(account_id.as_ptr(), folder_id.as_ptr(), cb, ud)
            })
        }
        "SyncFolders" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            call(method, |cb, ud| {
                MahoMailSyncFolders(account_id.as_ptr(), cb, ud)
            })
        }
        "SyncGoogleCalendar" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let _full_sync = args.bool(1, "_full_sync")?;
            call(method, |cb, ud| {
                MahoMailSyncGoogleCalendar(account_id.as_ptr(), _full_sync, cb, ud)
            })
        }
        "TestAiConnection" => {
            let config_json = cstr(args.str(0, "config_json")?)?;
            call(method, |cb, ud| {
                MahoMailTestAiConnection(config_json.as_ptr(), cb, ud)
            })
        }
        "DiscoverExchange" => {
            let request = serde_json::from_str::<crate::ews::autodiscover::DiscoverRequest>(
                &args.str(0, "params_json")?,
            )
            .map_err(|e| DispatchError::InvalidArgument {
                name: "params_json".into(),
                // The parse error could quote the password.
                reason: format!("invalid request at column {}", e.column()),
            })?;
            let discovery =
                tokio::task::spawn_blocking(move || crate::ews::autodiscover::discover(&request))
                    .await
                    .map_err(|e| {
                        DispatchError::Failed(format!("DiscoverExchange join error: {e}"))
                    })?
                    .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(discovery)
                .map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "DiscoverMailSettings" => {
            let email = args.str(0, "email")?;
            let discovery = crate::discovery::discover_mail_settings(&email)
                .await
                .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(discovery)
                .map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "ProbeServerCertificate" => {
            let params = serde_json::from_str::<crate::account::CertificateProbeParams>(
                &args.str(0, "params_json")?,
            )
            .map_err(|e| DispatchError::InvalidArgument {
                name: "params_json".into(),
                reason: e.to_string(),
            })?;
            let probe = tokio::task::spawn_blocking(move || {
                crate::account::probe_server_certificate(&params)
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("ProbeServerCertificate join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return serde_json::to_value(probe).map_err(|e| DispatchError::Failed(e.to_string()));
        }
        "TestConnection" => {
            let params_json = cstr(args.str(0, "params_json")?)?;
            call(method, |cb, ud| {
                MahoMailTestConnection(params_json.as_ptr(), cb, ud)
            })
        }
        "ToggleStar" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailToggleStar(email_id.as_ptr(), cb, ud)
            })
        }
        "ToggleVip" => {
            let contact_id = cstr(args.str(0, "contact_id")?)?;
            call(method, |cb, ud| {
                MahoMailToggleVip(contact_id.as_ptr(), cb, ud)
            })
        }
        "TranslateText" => {
            let text = cstr(args.str(0, "text")?)?;
            let target_lang = cstr(args.str(1, "target_lang")?)?;
            let source_lang = cstr(args.str(2, "source_lang")?)?;
            call(method, |cb, ud| {
                MahoMailTranslateText(
                    text.as_ptr(),
                    target_lang.as_ptr(),
                    source_lang.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "UnblockSender" => {
            let account_id = args.str(0, "account_id")?;
            let sender_email = args.str(1, "sender_email")?;
            let ctx = crate::state::ctx().map_err(|e| DispatchError::Failed(e.to_string()))?;
            tokio::task::spawn_blocking(move || {
                crate::ffi::gatekeeper_api::unblock_sender(&ctx, &account_id, &sender_email)
            })
            .await
            .map_err(|e| DispatchError::Failed(format!("UnblockSender join error: {e}")))?
            .map_err(|e| DispatchError::Failed(e.to_string()))?;
            return Ok(serde_json::json!({}));
        }
        "UnmuteThread" => {
            let account_id = cstr(args.str(0, "account_id")?)?;
            let message_id = cstr(args.str(1, "message_id")?)?;
            call(method, |cb, ud| {
                MahoMailUnmuteThread(account_id.as_ptr(), message_id.as_ptr(), cb, ud)
            })
        }
        "UnpinEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailUnpinEmail(email_id.as_ptr(), cb, ud)
            })
        }
        "UnsnoozeEmail" => {
            let email_id = cstr(args.str(0, "email_id")?)?;
            call(method, |cb, ud| {
                MahoMailUnsnoozeEmail(email_id.as_ptr(), cb, ud)
            })
        }
        "UpdateAccount" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateAccount(request_json.as_ptr(), cb, ud)
            })
        }
        "UpdateAutoDraftStatus" => {
            let draft_id = cstr(args.str(0, "draft_id")?)?;
            let status = cstr(args.str(1, "status")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateAutoDraftStatus(draft_id.as_ptr(), status.as_ptr(), cb, ud)
            })
        }
        "UpdateCalendarCategory" => {
            let id = cstr(args.str(0, "id")?)?;
            let name = cstr(args.str(1, "name")?)?;
            let color = cstr(args.str(2, "color")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateCalendarCategory(id.as_ptr(), name.as_ptr(), color.as_ptr(), cb, ud)
            })
        }
        "UpdateCalendarEvent" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateCalendarEvent(request_json.as_ptr(), cb, ud)
            })
        }
        "UpdateContactGroup" => {
            let group_id = cstr(args.str(0, "group_id")?)?;
            let name = cstr(args.str(1, "name")?)?;
            let member_emails_json = cstr(args.str(2, "member_emails_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateContactGroup(
                    group_id.as_ptr(),
                    name.as_ptr(),
                    member_emails_json.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "UpdateDraft" => {
            let draft_id = cstr(args.str(0, "draft_id")?)?;
            let request_json = cstr(args.str(1, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateDraft(draft_id.as_ptr(), request_json.as_ptr(), cb, ud)
            })
        }
        "UpdateMailRule" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateMailRule(request_json.as_ptr(), cb, ud)
            })
        }
        "UpdateRsvp" => {
            let event_id = cstr(args.str(0, "event_id")?)?;
            let rsvp_status = cstr(args.str(1, "rsvp_status")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateRsvp(event_id.as_ptr(), rsvp_status.as_ptr(), cb, ud)
            })
        }
        "UpdateSignature" => {
            let id = cstr(args.str(0, "id")?)?;
            let request_json = cstr(args.str(1, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateSignature(id.as_ptr(), request_json.as_ptr(), cb, ud)
            })
        }
        "UpdateTemplate" => {
            let id = cstr(args.str(0, "id")?)?;
            let request_json = cstr(args.str(1, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailUpdateTemplate(id.as_ptr(), request_json.as_ptr(), cb, ud)
            })
        }
        "VerifyEmailPgp" => {
            let request_json = cstr(args.str(0, "request_json")?)?;
            call(method, |cb, ud| {
                MahoMailVerifyEmailPgp(request_json.as_ptr(), cb, ud)
            })
        }
        "VerifyEmailSmime" => {
            let signed_body = cstr(args.str(0, "signed_body")?)?;
            // Optional second argument: the message's From, for `signer_matches_from` (B11).
            let from_address = cstr(args.str(1, "from_address")?)?;
            call(method, |cb, ud| {
                // SAFETY: both pointers come from `CString`s that outlive this synchronous call;
                // `cb` and `ud` are the matching pair `call` provides for it.
                unsafe {
                    MahoMailVerifyEmailSmimeFrom(
                        signed_body.as_ptr(),
                        from_address.as_ptr(),
                        cb,
                        ud,
                    )
                }
            })
        }
        "MailSyncConfigure" | "MailSyncCreate" | "MailSyncDisable" | "MailSyncJoin"
        | "MailSyncNow" | "MailSyncRecovery" | "MailSyncReset" | "MailSyncStatus" => {
            return decision_sync(method, &args).await;
        }
        "CallBackend" => {
            let command = args.str(0, "command")?;
            let body: Value = match args.str(1, "args_json")?.as_str() {
                "" => Value::Object(Default::default()),
                raw => serde_json::from_str(raw).map_err(|e| DispatchError::InvalidArgument {
                    name: "args_json".into(),
                    reason: e.to_string(),
                })?,
            };
            return call_backend(&command, Body(body)).await;
        }
        // The Chromium page handler drove these two around its OAuth tab; Ferryx's mail
        // transport opens the consent page in the system browser and calls them directly.
        "OAuthLoopbackSignIn" => {
            let provider = cstr(args.str(0, "provider")?)?;
            let options_json = cstr(match args.str(1, "options_json")?.as_str() {
                "" => "{}".to_string(),
                raw => raw.to_string(),
            })?;
            call(method, |cb, ud| {
                crate::ffi::onboarding_api::MahoMailOAuthLoopbackSignIn(
                    provider.as_ptr(),
                    options_json.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "OAuthCancel" => {
            let state = cstr(args.str(0, "state")?)?;
            return if crate::ffi::onboarding_api::MahoMailOAuthCancel(state.as_ptr()) {
                Ok(Value::Null)
            } else {
                Err(DispatchError::Rejected(method.to_string()))
            };
        }
        // The Settings surface's behavior-pref compare-and-set (Maho's settings page handler
        // called it on the helper directly).
        "UpdateBehaviorSetting" => {
            let expected_revision = args.i64(0, "expected_revision")?.max(0) as u64;
            let key = cstr(args.str(1, "key")?)?;
            let value_json = cstr(args.str(2, "value_json")?)?;
            call(method, |cb, ud| {
                crate::ffi::io_api::MahoMailUpdateBehaviorSetting(
                    expected_revision,
                    key.as_ptr(),
                    value_json.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "StartAllAccountSync" => {
            return if crate::ffi::MahoMailStartAllAccountSync() {
                Ok(Value::Null)
            } else {
                Err(DispatchError::Rejected(method.to_string()))
            };
        }
        other => return Err(DispatchError::UnknownMethod(other.to_string())),
    }?;
    settle(method, pending).await
}

/// One `CallBackend` command, with its JSON body, the way Maho's mail helper answered it.
async fn call_backend(command: &str, body: Body) -> Result<Value, DispatchError> {
    let pending = match command {
        "AddLabelToEmail" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            let a1 = cstr(body.str_or_empty("label_id"))?;
            call(command, |cb, ud| {
                MahoMailAddLabelToEmail(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "AdjustTone" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailAdjustTone(a0.as_ptr(), cb, ud))
        }
        "AgentSendEmail" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailAgentSendEmail(a0.as_ptr(), cb, ud)
            })
        }
        "AutoImportCalendarEvents" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("email_id"))?;
            let a2 = cstr(body.str_or_empty("body_html"))?;
            let a3 = cstr(body.str_or_empty("body_text"))?;
            call(command, |cb, ud| {
                MahoMailAutoImportCalendarEvents(
                    a0.as_ptr(),
                    a1.as_ptr(),
                    a2.as_ptr(),
                    a3.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "CancelAgentSend" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            call(command, |cb, ud| {
                MahoMailCancelAgentSend(a0.as_ptr(), cb, ud)
            })
        }
        "CancelScheduledSend" => {
            let a0 = cstr(body.str_or_empty("item_id"))?;
            call(command, |cb, ud| {
                MahoMailCancelScheduledSend(a0.as_ptr(), cb, ud)
            })
        }
        "ClassifyEmail" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailClassifyEmail(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "ClassifyEmailsSmart" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailClassifyEmailsSmart(a0.as_ptr(), cb, ud)
            })
        }
        "CleanupSmimeForAccount" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailCleanupSmimeForAccount(a0.as_ptr(), cb, ud)
            })
        }
        "ClearReminder" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| MahoMailClearReminder(a0.as_ptr(), cb, ud))
        }
        "CreateCalendarEvent" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailCreateCalendarEvent(a0.as_ptr(), cb, ud)
            })
        }
        "CreateContactGroup" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("name"))?;
            let a2 = cstr(body.json_or_empty_array("members"))?;
            call(command, |cb, ud| {
                MahoMailCreateContactGroup(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "CreateLabel" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailCreateLabel(a0.as_ptr(), cb, ud))
        }
        "CreateMailRule" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailCreateMailRule(a0.as_ptr(), cb, ud)
            })
        }
        "CreateSignature" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailCreateSignature(a0.as_ptr(), cb, ud)
            })
        }
        "CreateTemplate" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailCreateTemplate(a0.as_ptr(), cb, ud)
            })
        }
        "DecryptEmailPgp" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailDecryptEmailPgp(a0.as_ptr(), cb, ud)
            })
        }
        "DecryptEmailSmime" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailDecryptEmailSmime(a0.as_ptr(), cb, ud)
            })
        }
        "DelegateEmail" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailDelegateEmail(a0.as_ptr(), cb, ud))
        }
        "DeleteAiConfig" => {
            let a0 = cstr(body.str_or_empty("feature"))?;
            call(command, |cb, ud| {
                MahoMailDeleteAiConfig(a0.as_ptr(), cb, ud)
            })
        }
        "DeleteCalendarEvent" => {
            let a0 = cstr(body.str_or_empty("event_id"))?;
            let a1 = cstr(body.str_or_empty("delete_scope"))?;
            call(command, |cb, ud| {
                MahoMailDeleteCalendarEvent(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "DeleteContactGroup" => {
            let a0 = cstr(body.str_or_empty("group_id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteContactGroup(a0.as_ptr(), cb, ud)
            })
        }
        "DeleteLabel" => {
            let a0 = cstr(body.str_or_empty("label_id"))?;
            call(command, |cb, ud| MahoMailDeleteLabel(a0.as_ptr(), cb, ud))
        }
        "DeleteMailRule" => {
            let a0 = cstr(body.str_or_empty("rule_id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteMailRule(a0.as_ptr(), cb, ud)
            })
        }
        "DeleteOutboxItem" => {
            let a0 = cstr(body.str_or_empty("item_id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteOutboxItem(a0.as_ptr(), cb, ud)
            })
        }
        "DeletePgpKey" => {
            let a0 = cstr(body.str_or_empty("key_id"))?;
            call(command, |cb, ud| MahoMailDeletePgpKey(a0.as_ptr(), cb, ud))
        }
        "DeleteSavedSearch" => {
            let a0 = cstr(body.str_or_empty("search_id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteSavedSearch(a0.as_ptr(), cb, ud)
            })
        }
        "DeleteSignature" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteSignature(a0.as_ptr(), cb, ud)
            })
        }
        "DeleteSmimeIdentity" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteSmimeIdentity(a0.as_ptr(), cb, ud)
            })
        }
        "DeleteTemplate" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            call(command, |cb, ud| {
                MahoMailDeleteTemplate(a0.as_ptr(), cb, ud)
            })
        }
        "DownloadAttachment" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = body.int_or("email_uid", 0);
            let a2 = cstr(body.str_or_empty("folder_id"))?;
            let a3 = cstr(body.str_or_empty("part_id"))?;
            let a4 = cstr(body.str_or_empty("filename"))?;
            call(command, |cb, ud| {
                MahoMailDownloadAttachment(
                    a0.as_ptr(),
                    a1,
                    a2.as_ptr(),
                    a3.as_ptr(),
                    a4.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "EncryptAttachmentPgp" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailEncryptAttachmentPgp(a0.as_ptr(), cb, ud)
            })
        }
        "EncryptEmailPgp" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailEncryptEmailPgp(a0.as_ptr(), cb, ud)
            })
        }
        "EncryptEmailSmime" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailEncryptEmailSmime(a0.as_ptr(), cb, ud)
            })
        }
        "ExportSmimeCert" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            call(command, |cb, ud| {
                MahoMailExportSmimeCert(a0.as_ptr(), cb, ud)
            })
        }
        "FilterMutedMessageIds" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.json_or_empty_array("message_ids"))?;
            call(command, |cb, ud| {
                MahoMailFilterMutedMessageIds(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "FlushOutbox" => call(command, |cb, ud| MahoMailFlushOutbox(cb, ud)),
        "GeneratePgpKey" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailGeneratePgpKey(a0.as_ptr(), cb, ud)
            })
        }
        "GenerateRsvpReply" => {
            let a0 = cstr(body.str_or_empty("event_id"))?;
            let a1 = cstr(body.str_or_empty("rsvp_status"))?;
            let a2 = cstr(body.str_or_empty("account_email"))?;
            call(command, |cb, ud| {
                MahoMailGenerateRsvpReply(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "GetAiActionHistory" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = body.int_or("limit", 20);
            call(command, |cb, ud| {
                MahoMailGetAiActionHistory(a0.as_ptr(), a1, cb, ud)
            })
        }
        "GetAiConfig" => {
            let a0 = cstr(body.str_or_empty("feature"))?;
            call(command, |cb, ud| MahoMailGetAiConfig(a0.as_ptr(), cb, ud))
        }
        "GetAppSetting" => {
            let a0 = cstr(body.str_or_empty("key"))?;
            call(command, |cb, ud| MahoMailGetAppSetting(a0.as_ptr(), cb, ud))
        }
        "GetAutoDraftForEmail" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| {
                MahoMailGetAutoDraftForEmail(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "GetCalendarEvent" => {
            let a0 = cstr(body.str_or_empty("event_id"))?;
            call(command, |cb, ud| {
                MahoMailGetCalendarEvent(a0.as_ptr(), cb, ud)
            })
        }
        "GetEmailSummary" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailGetEmailSummary(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "GetForwardedAttachments" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailGetForwardedAttachments(a0.as_ptr(), cb, ud)
            })
        }
        "GetReplyContext" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| {
                MahoMailGetReplyContext(a0.as_ptr(), cb, ud)
            })
        }
        "GetReplyDraft" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailGetReplyDraft(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "GoogleCalendarMoveEvent" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("calendar_id"))?;
            let a2 = cstr(body.str_or_empty("event_id"))?;
            let a3 = cstr(body.str_or_empty("destination_calendar_id"))?;
            call(command, |cb, ud| {
                MahoMailGoogleCalendarMoveEvent(
                    a0.as_ptr(),
                    a1.as_ptr(),
                    a2.as_ptr(),
                    a3.as_ptr(),
                    cb,
                    ud,
                )
            })
        }
        "ImportEmlContent" => {
            let a0 = cstr(body.str_or_empty("content_base64"))?;
            let a1 = cstr(body.str_or_empty("account_id"))?;
            let a2 = cstr(body.str_or_empty("folder_id"))?;
            call(command, |cb, ud| {
                MahoMailImportEmlContent(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "ImportMboxContent" => {
            let a0 = cstr(body.str_or_empty("content_base64"))?;
            let a1 = cstr(body.str_or_empty("account_id"))?;
            let a2 = cstr(body.str_or_empty("folder_id"))?;
            call(command, |cb, ud| {
                MahoMailImportMboxContent(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "ImportPgpKey" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailImportPgpKey(a0.as_ptr(), cb, ud))
        }
        "ImportSmimeIdentity" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailImportSmimeIdentity(a0.as_ptr(), cb, ud)
            })
        }
        "IsThreadMuted" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("message_id"))?;
            call(command, |cb, ud| {
                MahoMailIsThreadMuted(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "ListAgentSendQueue" => call(command, |cb, ud| MahoMailListAgentSendQueue(cb, ud)),
        "ListBySmartCategory" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("category"))?;
            let a2 = body.int_or("limit", 50);
            let a3 = body.int_or("offset", 0);
            call(command, |cb, ud| {
                MahoMailListBySmartCategory(a0.as_ptr(), a1.as_ptr(), a2, a3, cb, ud)
            })
        }
        "ListCalendarEvents" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("from_date"))?;
            let a2 = cstr(body.str_or_empty("to_date"))?;
            call(command, |cb, ud| {
                MahoMailListCalendarEvents(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "ListContactGroups" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListContactGroups(a0.as_ptr(), cb, ud)
            })
        }
        "ListEmailLabels" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| {
                MahoMailListEmailLabels(a0.as_ptr(), cb, ud)
            })
        }
        "ListLabels" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| MahoMailListLabels(a0.as_ptr(), cb, ud))
        }
        "ListMailRules" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| MahoMailListMailRules(a0.as_ptr(), cb, ud))
        }
        "ListMutedThreads" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListMutedThreads(a0.as_ptr(), cb, ud)
            })
        }
        "ListOutbox" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| MahoMailListOutbox(a0.as_ptr(), cb, ud))
        }
        "ListPgpKeys" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| MahoMailListPgpKeys(a0.as_ptr(), cb, ud))
        }
        "ListPinnedEmails" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListPinnedEmails(a0.as_ptr(), cb, ud)
            })
        }
        "ListReminders" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| MahoMailListReminders(a0.as_ptr(), cb, ud))
        }
        "ListSavedSearches" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListSavedSearches(a0.as_ptr(), cb, ud)
            })
        }
        "ListScheduledSends" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListScheduledSends(a0.as_ptr(), cb, ud)
            })
        }
        "ListSignatures" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListSignatures(a0.as_ptr(), cb, ud)
            })
        }
        "ListSmimeIdentities" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListSmimeIdentities(a0.as_ptr(), cb, ud)
            })
        }
        "ListSnoozedEmails" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListSnoozedEmails(a0.as_ptr(), cb, ud)
            })
        }
        "ListTemplates" => call(command, |cb, ud| MahoMailListTemplates(cb, ud)),
        "ListVipContacts" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailListVipContacts(a0.as_ptr(), cb, ud)
            })
        }
        "Md5Hash" => {
            let a0 = cstr(body.str_or_empty("input"))?;
            call(command, |cb, ud| MahoMailMd5Hash(a0.as_ptr(), cb, ud))
        }
        "MuteThread" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("message_id"))?;
            call(command, |cb, ud| {
                MahoMailMuteThread(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "NaturalLanguageSearch" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailNaturalLanguageSearch(a0.as_ptr(), cb, ud)
            })
        }
        "PinEmail" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| MahoMailPinEmail(a0.as_ptr(), cb, ud))
        }
        "QueueEmail" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailQueueEmail(a0.as_ptr(), cb, ud))
        }
        "RemoveLabelFromEmail" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            let a1 = cstr(body.str_or_empty("label_id"))?;
            call(command, |cb, ud| {
                MahoMailRemoveLabelFromEmail(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "ReorderMailRules" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.json_or_empty_array("rule_ids"))?;
            call(command, |cb, ud| {
                MahoMailReorderMailRules(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "RetryOutboxItem" => {
            let a0 = cstr(body.str_or_empty("item_id"))?;
            call(command, |cb, ud| {
                MahoMailRetryOutboxItem(a0.as_ptr(), cb, ud)
            })
        }
        "RetryScheduledSend" => {
            let a0 = cstr(body.str_or_empty("item_id"))?;
            call(command, |cb, ud| {
                MahoMailRetryScheduledSend(a0.as_ptr(), cb, ud)
            })
        }
        "SaveAiConfig" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailSaveAiConfig(a0.as_ptr(), cb, ud))
        }
        "SaveDraft" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailSaveDraft(a0.as_ptr(), cb, ud))
        }
        "SaveSearch" => {
            let a0 = cstr(body.str_or_empty("name"))?;
            let a1 = cstr(body.str_or_empty("query"))?;
            let a2 = cstr(body.str_or_empty("account_id"))?;
            call(command, |cb, ud| {
                MahoMailSaveSearch(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "ScheduleSend" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailScheduleSend(a0.as_ptr(), cb, ud))
        }
        "SearchCalendarEvents" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("query"))?;
            let a2 = body.int_or("limit", 50);
            call(command, |cb, ud| {
                MahoMailSearchCalendarEvents(a0.as_ptr(), a1.as_ptr(), a2, cb, ud)
            })
        }
        "SearchContactGroups" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("query"))?;
            call(command, |cb, ud| {
                MahoMailSearchContactGroups(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "SearchContacts" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("query"))?;
            let a2 = body.int_or("limit", 20);
            call(command, |cb, ud| {
                MahoMailSearchContacts(a0.as_ptr(), a1.as_ptr(), a2, cb, ud)
            })
        }
        "SendEmail" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailSendEmail(a0.as_ptr(), cb, ud))
        }
        "SendMdnReceipt" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailSendMdnReceipt(a0.as_ptr(), cb, ud)
            })
        }
        "SetAppSetting" => {
            let a0 = cstr(body.str_or_empty("key"))?;
            let a1 = cstr(body.str_or_empty("value"))?;
            call(command, |cb, ud| {
                MahoMailSetAppSetting(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "SetDefaultPgpKey" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("key_id"))?;
            call(command, |cb, ud| {
                MahoMailSetDefaultPgpKey(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "SetDefaultSmimeIdentity" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("identity_id"))?;
            call(command, |cb, ud| {
                MahoMailSetDefaultSmimeIdentity(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "SetReminder" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            let a1 = cstr(body.str_or_empty("reminder_at"))?;
            call(command, |cb, ud| {
                MahoMailSetReminder(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "SignEmailPgp" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| MahoMailSignEmailPgp(a0.as_ptr(), cb, ud))
        }
        "SignEmailSmime" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailSignEmailSmime(a0.as_ptr(), cb, ud)
            })
        }
        "SnoozeCalendarEvent" => {
            let a0 = cstr(body.str_or_empty("event_id"))?;
            let a1 = body.int_or("minutes", 0);
            call(command, |cb, ud| {
                MahoMailSnoozeCalendarEvent(a0.as_ptr(), a1, cb, ud)
            })
        }
        "SnoozeEmail" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            let a1 = cstr(body.str_or_empty("snooze_until"))?;
            call(command, |cb, ud| {
                MahoMailSnoozeEmail(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "StartScheduler" => call(command, |cb, ud| MahoMailStartScheduler(cb, ud)),
        "StopScheduler" => call(command, |cb, ud| MahoMailStopScheduler(cb, ud)),
        "SyncGoogleCalendar" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = body.bool_or("full_sync", false);
            call(command, |cb, ud| {
                MahoMailSyncGoogleCalendar(a0.as_ptr(), a1, cb, ud)
            })
        }
        "TestAiConnection" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailTestAiConnection(a0.as_ptr(), cb, ud)
            })
        }
        "ToggleVip" => {
            let a0 = cstr(body.str_or_empty("contact_id"))?;
            call(command, |cb, ud| MahoMailToggleVip(a0.as_ptr(), cb, ud))
        }
        "TranslateText" => {
            let a0 = cstr(body.str_or_empty("text"))?;
            let a1 = cstr(body.str_or_empty("target_lang"))?;
            let a2 = cstr(body.str_or_empty("source_lang"))?;
            call(command, |cb, ud| {
                MahoMailTranslateText(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "UnmuteThread" => {
            let a0 = cstr(body.str_or_empty("account_id"))?;
            let a1 = cstr(body.str_or_empty("message_id"))?;
            call(command, |cb, ud| {
                MahoMailUnmuteThread(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "UnpinEmail" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| MahoMailUnpinEmail(a0.as_ptr(), cb, ud))
        }
        "UnsnoozeEmail" => {
            let a0 = cstr(body.str_or_empty("email_id"))?;
            call(command, |cb, ud| MahoMailUnsnoozeEmail(a0.as_ptr(), cb, ud))
        }
        "UpdateAutoDraftStatus" => {
            let a0 = cstr(body.str_or_empty("draft_id"))?;
            let a1 = cstr(body.str_or_empty("status"))?;
            call(command, |cb, ud| {
                MahoMailUpdateAutoDraftStatus(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "UpdateCalendarEvent" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailUpdateCalendarEvent(a0.as_ptr(), cb, ud)
            })
        }
        "UpdateContactGroup" => {
            let a0 = cstr(body.str_or_empty("group_id"))?;
            let a1 = cstr(body.str_or_empty("name"))?;
            let a2 = cstr(body.json_or_empty_array("members"))?;
            call(command, |cb, ud| {
                MahoMailUpdateContactGroup(a0.as_ptr(), a1.as_ptr(), a2.as_ptr(), cb, ud)
            })
        }
        "UpdateDraft" => {
            let a0 = cstr(body.str_or_empty("draft_id"))?;
            let a1 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailUpdateDraft(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "UpdateMailRule" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailUpdateMailRule(a0.as_ptr(), cb, ud)
            })
        }
        "UpdateRsvp" => {
            let a0 = cstr(body.str_or_empty("event_id"))?;
            let a1 = cstr(body.str_or_empty("rsvp_status"))?;
            call(command, |cb, ud| {
                MahoMailUpdateRsvp(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "UpdateSignature" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            let a1 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailUpdateSignature(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "UpdateTemplate" => {
            let a0 = cstr(body.str_or_empty("id"))?;
            let a1 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailUpdateTemplate(a0.as_ptr(), a1.as_ptr(), cb, ud)
            })
        }
        "VerifyEmailPgp" => {
            let a0 = cstr(body.raw())?;
            call(command, |cb, ud| {
                MahoMailVerifyEmailPgp(a0.as_ptr(), cb, ud)
            })
        }
        "VerifyEmailSmime" => {
            let a0 = cstr(body.str_or_empty("signed_body"))?;
            let a1 = cstr(body.str_or_empty("from_address"))?;
            call(command, |cb, ud| {
                // SAFETY: both pointers come from `CString`s that outlive this synchronous call;
                // `cb` and `ud` are the matching pair `call` provides for it.
                unsafe { MahoMailVerifyEmailSmimeFrom(a0.as_ptr(), a1.as_ptr(), cb, ud) }
            })
        }
        "StartAutoSync" => {
            let minutes = body.int_or("interval_minutes", 15);
            let started = minutes > 0
                && crate::ffi::MahoMailSetSyncIntervalMinutes(minutes as u64)
                && crate::ffi::MahoMailStartAllAccountSync();
            return if started {
                Ok(serde_json::json!({}))
            } else {
                Err(DispatchError::Failed("Failed to start sync".into()))
            };
        }
        // Sync belongs to the daemon (contract C2): it runs for every client whether or not a
        // mail window is open, so one window unmounting must not stop it for all of them.
        // Answered for older UIs that still call it; an account's workers stop when the
        // account is removed, and all of them when the daemon stops (`host::stop`).
        "StopAutoSync" => {
            log::debug!("StopAutoSync ignored: the daemon owns mail sync");
            return Ok(serde_json::json!({}));
        }
        "StartIdleMonitor" => {
            // IMAP IDLE runs inside the per-account sync worker; starting sync arms it.
            let account_id = body.str_or_empty("account_id");
            let account = cstr(account_id.clone())?;
            return if !account_id.is_empty() && crate::ffi::MahoMailStartSync(account.as_ptr()) {
                Ok(serde_json::json!({}))
            } else {
                Err(DispatchError::Failed("Failed to start idle monitor".into()))
            };
        }
        "StopIdleMonitor" => {
            return Err(DispatchError::Failed(
                "StopIdleMonitor not supported: no per-account idle-stop backend primitive".into(),
            ));
        }
        "ExportPgpKey" => {
            return Err(DispatchError::Failed(
                "generic PGP export is not permitted".into(),
            ))
        }
        other => return Err(DispatchError::UnknownMethod(other.to_string())),
    }?;
    settle(command, pending).await
}

type Pending = tokio::sync::oneshot::Receiver<(bool, String)>;

async fn settle(method: &str, pending: Pending) -> Result<Value, DispatchError> {
    let (ok, payload) = pending
        .await
        .map_err(|_| DispatchError::Failed(format!("{method} ended without an answer")))?;
    if !ok {
        return Err(DispatchError::Failed(payload));
    }
    if payload.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_str(&payload).unwrap_or(Value::String(payload)))
}

/// Hands `start` a completion callback and its context. The backend invokes the callback
/// exactly once for a call it accepted and never for one it refused (returns `false`).
fn call(
    method: &str,
    start: impl FnOnce(MahoMailReadCallback, *mut c_void) -> bool,
) -> Result<Pending, DispatchError> {
    let (sender, receiver) = tokio::sync::oneshot::channel::<(bool, String)>();
    let context = Box::into_raw(Box::new(sender)).cast::<c_void>();
    if start(Some(complete), context) {
        Ok(receiver)
    } else {
        // SAFETY: a refused call never invokes the callback, so `context` is still the box
        // created above and owned here.
        drop(unsafe {
            Box::from_raw(context.cast::<tokio::sync::oneshot::Sender<(bool, String)>>())
        });
        Err(DispatchError::Rejected(method.to_string()))
    }
}

unsafe extern "C" fn complete(ok: bool, payload: *const c_char, context: *mut c_void) {
    // SAFETY: `context` is the box `call` leaked for this call; the backend invokes this at
    // most once, so the box is reclaimed exactly once.
    let sender =
        unsafe { Box::from_raw(context.cast::<tokio::sync::oneshot::Sender<(bool, String)>>()) };
    let payload = if payload.is_null() {
        String::new()
    } else {
        // SAFETY: the backend passes a NUL-terminated string valid for this call.
        unsafe { CStr::from_ptr(payload) }
            .to_string_lossy()
            .into_owned()
    };
    let _ = sender.send((ok, payload));
}

fn cstr(value: String) -> Result<CString, DispatchError> {
    CString::new(value).map_err(|_| DispatchError::InvalidArgument {
        name: "string".into(),
        reason: "contains a NUL byte".into(),
    })
}

/// A refused or failed agent-facing read keeps the backend's message (`ASSISTANT_EXCLUDED: ...`
/// when the owner keeps the account from the assistant).
fn assistant_error(error: crate::error::MailFfiError) -> DispatchError {
    match error {
        crate::error::MailFfiError::NotInitialized | crate::error::MailFfiError::KeysMissing => {
            DispatchError::Rejected(error.to_string())
        }
        other => DispatchError::Failed(other.to_string()),
    }
}

/// The positional arguments of a mojom method.
/// The `MailSync*` methods ([`crate::decision_sync`]).
async fn decision_sync(method: &str, args: &Args) -> Result<Value, DispatchError> {
    use crate::decision_sync as sync;

    let failed = |error: sync::SyncError| DispatchError::Failed(error.to_string());
    let ctx = crate::state::ctx().map_err(|error| DispatchError::Failed(error.to_string()))?;
    let status = match method {
        "MailSyncConfigure" => {
            let origin = args.str(0, "origin")?;
            let token = args.str(1, "session_token")?;
            sync::configure(&ctx, &origin, &token).await
        }
        "MailSyncCreate" => sync::create(&ctx).await,
        "MailSyncJoin" => sync::join(&ctx, &args.str(0, "recovery_code")?).await,
        "MailSyncDisable" => sync::disable(&ctx).await,
        "MailSyncReset" => sync::reset(&ctx).await,
        "MailSyncNow" => match sync::sync(&ctx).await {
            Ok(()) => sync::status(&ctx).await,
            Err(error) => Err(error),
        },
        "MailSyncRecovery" => {
            let recovery = sync::recovery(&ctx).await.map_err(failed)?;
            return serde_json::to_value(recovery)
                .map_err(|error| DispatchError::Failed(error.to_string()));
        }
        _ => sync::status(&ctx).await,
    }
    .map_err(failed)?;
    serde_json::to_value(status).map_err(|error| DispatchError::Failed(error.to_string()))
}

struct Args(Value);

impl Args {
    fn at(&self, index: usize) -> Option<&Value> {
        self.0.as_array().and_then(|values| values.get(index))
    }

    fn missing(name: &str, reason: &str) -> DispatchError {
        DispatchError::InvalidArgument {
            name: name.to_string(),
            reason: reason.to_string(),
        }
    }

    fn str(&self, index: usize, name: &str) -> Result<String, DispatchError> {
        match self.at(index) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(_) => Err(Self::missing(name, "expected a string")),
        }
    }

    fn i64(&self, index: usize, name: &str) -> Result<i64, DispatchError> {
        match self.at(index) {
            Some(Value::Number(n)) => n
                .as_i64()
                .ok_or_else(|| Self::missing(name, "expected an integer")),
            Some(Value::String(s)) => s
                .parse()
                .map_err(|_| Self::missing(name, "expected an integer")),
            None | Some(Value::Null) => Ok(0),
            Some(_) => Err(Self::missing(name, "expected an integer")),
        }
    }

    fn bool(&self, index: usize, name: &str) -> Result<bool, DispatchError> {
        match self.at(index) {
            Some(Value::Bool(b)) => Ok(*b),
            None | Some(Value::Null) => Ok(false),
            Some(_) => Err(Self::missing(name, "expected a boolean")),
        }
    }
}

/// The JSON body of a `CallBackend` command.
struct Body(Value);

impl Body {
    fn bool_or(&self, name: &str, default: bool) -> bool {
        self.key(name).and_then(Value::as_bool).unwrap_or(default)
    }

    /// A value the backend reads as JSON text: a string is passed through, anything else is
    /// serialized, and an absent key is an empty array.
    fn json_or_empty_array(&self, name: &str) -> String {
        match self.key(name) {
            None => "[]".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    }

    fn key(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    fn raw(&self) -> String {
        self.0.to_string()
    }

    fn str_or_empty(&self, name: &str) -> String {
        self.key(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn int_or(&self, name: &str, default: i64) -> i64 {
        self.key(name).and_then(Value::as_i64).unwrap_or(default)
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod dispatch_tests;
