// Every call the screens make to the mail engine (crates/ferryx-mail/src/dispatch.rs), by the name the
// engine knows it. Only types: `MailSource.call` sends them. An object among the arguments travels as
// JSON text.
import type * as Wire from "./wire";

type Method<Args extends readonly unknown[], Result> = { args: Args; result: Result };
type Id = [emailId: string];
type OfAccount = [accountId: string];

export type MailMethods = {
  // Accounts
  ListAccounts: Method<[], Wire.AccountSummary[]>;
  GetAccount: Method<OfAccount, Wire.Account>;
  GetAccountCapabilities: Method<OfAccount, Wire.AccountCapabilities>;
  AddAccount: Method<[request: Wire.CreateAccountRequest], Wire.AccountSummary>;
  UpdateAccount: Method<[request: Wire.UpdateAccountRequest], Wire.Account>;
  DeleteAccount: Method<OfAccount, null>;
  ReconnectAccount: Method<OfAccount, null>;
  TestConnection: Method<[request: Wire.CreateAccountRequest], { ok: boolean }>;
  DiscoverMailSettings: Method<[email: string], Wire.Discovery>;
  /** Autodiscover receives the password: only after the person agreed. */
  DiscoverExchange: Method<[request: { email: string; username: string; password: string; url?: string; redirects?: number }], Wire.ExchangeDiscovery>;
  ProbeServerCertificate: Method<[request: Wire.Servers], { fingerprint: string }>;
  ProbeMicrosoftAccess: Method<OfAccount, Wire.MicrosoftAccess>;
  GetUnreadSummary: Method<[], Wire.UnreadSummary>;

  // Folders, lists, threads and bodies
  ListFolders: Method<OfAccount, Wire.Folder[]>;
  GetFolderCounts: Method<OfAccount, Wire.FolderCount[]>;
  SyncFolders: Method<OfAccount, Wire.Folder[]>;
  SyncFolder: Method<[accountId: string, folderId: string], Wire.EmailSummary[]>;
  CreateFolder: Method<[accountId: string, name: string], null>;
  RenameFolder: Method<[accountId: string, folderId: string, name: string], null>;
  DeleteFolder: Method<[accountId: string, folderId: string], null>;
  ListEmails: Method<[accountId: string, folderId: string, limit: number, offset: number], Wire.EmailSummary[]>;
  ListThread: Method<[accountId: string, messageId: string], Wire.EmailSummary[]>;
  GetEmail: Method<Id, Wire.EmailDetail>;
  SearchEmails: Method<[query: Wire.SearchQuery], Wire.SearchResult>;
  SearchEmailsRemote: Method<[query: Wire.SearchQuery], Wire.RemoteSearchResult>;
  /** An empty account id names every account, here and below. */
  ListSnoozedEmails: Method<OfAccount, Wire.EmailSummary[]>;
  ListPinnedEmails: Method<OfAccount, Wire.EmailSummary[]>;
  ListReminders: Method<OfAccount, Wire.EmailSummary[]>;
  SaveSearch: Method<[name: string, query: string, accountId: string], Wire.SavedSearch>;
  ListSavedSearches: Method<OfAccount, Wire.SavedSearch[]>;
  DeleteSavedSearch: Method<[id: string], null>;
  /** Resolves with the token that `MailSource` opens, saves and reads. */
  DownloadAttachment: Method<[accountId: string, emailUid: number, folderId: string, partId: string, filename: string], string>;

  // Changes of messages
  MarkRead: Method<Id, null>;
  MarkUnread: Method<Id, null>;
  ToggleStar: Method<Id, null>;
  /** Refuses with MAIL_NO_TRASH where deleting would be for good. */
  DeleteEmail: Method<Id, null>;
  PermanentDeleteEmail: Method<Id, null>;
  MoveEmail: Method<[emailId: string, folderId: string], null>;
  BatchMarkRead: Method<[request: Wire.BatchActionRequest], null>;
  BatchMarkUnread: Method<[request: Wire.BatchActionRequest], null>;
  BatchToggleStar: Method<[request: Wire.BatchActionRequest], null>;
  BatchDelete: Method<[request: Wire.BatchActionRequest], null>;
  BatchPermanentDelete: Method<[request: Wire.BatchActionRequest], null>;
  BatchMove: Method<[request: Wire.BatchMoveRequest], null>;
  UnsnoozeEmail: Method<Id, null>;
  ClearReminder: Method<Id, null>;
  PinEmail: Method<Id, null>;
  UnpinEmail: Method<Id, null>;
  GetEmailNote: Method<Id, Wire.EmailNote | null>;
  /** A blank body removes the note. */
  SetEmailNote: Method<[emailId: string, body: string], Wire.EmailNote | null>;
  MuteThread: Method<[accountId: string, messageId: string], null>;
  UnmuteThread: Method<[accountId: string, messageId: string], null>;
  IsThreadMuted: Method<[accountId: string, messageId: string], boolean>;
  ListMutedThreads: Method<OfAccount, Wire.MutedThread[]>;
  FilterMutedMessageIds: Method<[accountId: string, messageIds: readonly string[]], string[]>;
  ListPendingMutations: Method<OfAccount, Wire.PendingMutation[]>;
  GetPendingMutationCount: Method<[], number>;
  FlushPendingMutations: Method<OfAccount, number>;
  ListLabels: Method<OfAccount, Wire.Label[]>;
  CreateLabel: Method<[request: Wire.CreateLabelRequest], Wire.Label>;
  DeleteLabel: Method<[id: string], null>;
  AddLabelToEmail: Method<[emailId: string, labelId: string], null>;
  RemoveLabelFromEmail: Method<[emailId: string, labelId: string], null>;
  ListEmailLabels: Method<Id, Wire.Label[]>;
  ListMailRules: Method<OfAccount, Wire.MailRule[]>;
  CreateMailRule: Method<[rule: Wire.CreateRuleRequest], Wire.MailRule>;
  UpdateMailRule: Method<[rule: Wire.UpdateRuleRequest], Wire.MailRule>;
  DeleteMailRule: Method<[id: string], null>;
  ReorderMailRules: Method<[accountId: string, ruleIds: readonly string[]], null>;
  ListGatekeeperPending: Method<OfAccount, Wire.ScreenedSender[]>;
  ListScreenedSenders: Method<[accountId: string, status: "pending" | "approved" | "blocked" | ""], Wire.ScreenedSender[]>;
  ApproveSender: Method<[accountId: string, sender: string], Wire.ScreenedSender>;
  BlockSender: Method<[accountId: string, sender: string, moveExisting: boolean], { moved: number }>;
  UnblockSender: Method<[accountId: string, sender: string], null>;
  SetGatekeeperEnabled: Method<[enabled: boolean], { enabled: boolean }>;

  // Writing
  GetReplyContext: Method<Id, Wire.ReplyContext>;
  SaveDraft: Method<[draft: Wire.ComposeEmailRequest], string>;
  UpdateDraft: Method<[draftId: string, draft: Wire.ComposeEmailRequest], null>;
  SendEmail: Method<[message: Wire.ComposeEmailRequest], Wire.SendEmailResult>;
  QueueEmail: Method<[message: Wire.QueueEmailRequest], Wire.OutboxItem>;
  ListOutbox: Method<OfAccount, Wire.OutboxItem[]>;
  RetryOutboxItem: Method<[id: string], null>;
  DeleteOutboxItem: Method<[id: string], null>;
  FlushOutbox: Method<[], number>;
  StartScheduler: Method<[], null>;
  ScheduleSend: Method<[message: Wire.ScheduleSendRequest], Wire.SendLaterItem>;
  ListScheduledSends: Method<OfAccount, Wire.SendLaterItem[]>;
  CancelScheduledSend: Method<[id: string], Wire.SendLaterChange>;
  /** `changed` is false when another tap has already taken it. */
  SendScheduledNow: Method<[id: string], Wire.SendLaterChange>;
  RescheduleScheduledSend: Method<[id: string, at: string], Wire.SendLaterChange>;
  RetryScheduledSend: Method<[id: string], Wire.SendLaterChange>;
  /** On the phone, for the computer with the key `host`. From then on the phone does not send it. */
  BeginScheduleHandoff: Method<[id: string, host: string, label: string, resume: string], Wire.HandoffRequest>;
  SettleScheduleHandoff: Method<[id: string, handoffId: string, state: string, at: string], Wire.SendLaterChange>;
  /** On the computer. */
  AcceptScheduleHandoff: Method<[request: Wire.HandoffRequest], Wire.HandoffState>;
  QueryScheduleHandoff: Method<[handoffId: string], Wire.HandoffState>;
  CancelScheduleHandoff: Method<[handoffId: string], Wire.HandoffState>;
  SearchContacts: Method<[accountId: string, query: string, limit: number], Wire.Contact[]>;
  ListVipContacts: Method<OfAccount, Wire.Contact[]>;
  ToggleVip: Method<[contactId: string], null>;
  ListContactGroups: Method<OfAccount, Wire.ContactGroup[]>;
  SearchContactGroups: Method<[accountId: string, query: string], Wire.ContactGroup[]>;
  CreateContactGroup: Method<[accountId: string, name: string, members: readonly string[]], Wire.ContactGroup>;
  UpdateContactGroup: Method<[id: string, name: string, members: readonly string[]], Wire.ContactGroup>;
  DeleteContactGroup: Method<[id: string], null>;
  ListSignatures: Method<OfAccount, Wire.Signature[]>;
  CreateSignature: Method<[request: Wire.CreateSignatureRequest], Wire.Signature>;
  UpdateSignature: Method<[id: string, request: Wire.CreateSignatureRequest], Wire.Signature>;
  DeleteSignature: Method<[id: string], null>;
  ListTemplates: Method<[], Wire.EmailTemplate[]>;
  CreateTemplate: Method<[request: Wire.CreateTemplateRequest], Wire.EmailTemplate>;
  UpdateTemplate: Method<[id: string, request: Wire.CreateTemplateRequest], Wire.EmailTemplate>;
  DeleteTemplate: Method<[id: string], null>;

  // Settings
  GetAppSetting: Method<[key: string], string | null>;
  SetAppSetting: Method<[key: string, value: string], null>;
  MailSyncConfigure: Method<[origin: string, sessionToken: string], Wire.DecisionSync>;
  MailSyncCreate: Method<[], Wire.DecisionSync>;
  MailSyncJoin: Method<[recoveryCode: string], Wire.DecisionSync>;
  MailSyncNow: Method<[], Wire.DecisionSync>;
  MailSyncRecovery: Method<[], { code: string; qrSvg: string }>;
  MailSyncDisable: Method<[], Wire.DecisionSync>;
  MailSyncReset: Method<[], Wire.DecisionSync>;

  // Assistant
  GetAiConfig: Method<[feature: string], Wire.AiConfigResponse | null>;
  SaveAiConfig: Method<[config: Wire.AiConfig], null>;
  DeleteAiConfig: Method<[feature: string], null>;
  TestAiConnection: Method<[config: Wire.AiConfig], Wire.TestAiConnectionResult>;
  GetAiActionHistory: Method<[accountId: string, limit: number], Wire.AiActionLog[]>;
  GetEmailSummary: Method<[accountId: string, request: Wire.SummaryRequest], Wire.SummaryResponse>;
  GetReplyDraft: Method<[accountId: string, request: Wire.ReplyDraftRequest], Wire.ReplyDraftResponse>;
  GetAutoDraftForEmail: Method<[accountId: string, emailId: string], Wire.AutoDraft | null>;
  UpdateAutoDraftStatus: Method<[draftId: string, status: "accepted" | "dismissed"], null>;
  AdjustTone: Method<[request: Wire.ToneRequest], Wire.ToneResponse>;
  ClassifyEmail: Method<[accountId: string, request: Wire.ClassifyRequest], Wire.ClassifyResponse>;
  NaturalLanguageSearch: Method<[request: Wire.NlSearchRequest], Wire.SearchResult>;

  // PGP and S/MIME
  GeneratePgpKey: Method<[request: { account_id: string; email: string; name: string; key_type: string; passphrase?: string }], Wire.PgpKeyInfo>;
  ImportPgpKey: Method<[request: { account_id: string; key_data: string; passphrase?: string }], Wire.PgpKeyInfo>;
  ExportPgpKey: Method<[keyId: string, includePrivate: boolean], { key_data: string }>;
  ListPgpKeys: Method<OfAccount, Wire.PgpKeyInfo[]>;
  DeletePgpKey: Method<[keyId: string], null>;
  SetDefaultPgpKey: Method<[accountId: string, keyId: string], null>;
  EncryptEmailPgp: Method<[request: { account_id: string; recipient_emails: string[]; plaintext: string }], { armored: string }>;
  /** Base64 on both ways. */
  EncryptAttachmentPgp: Method<[request: { account_id: string; recipient_emails: string[]; plaintext: string }], { encrypted_data: string }>;
  /** `passphrase` answers MAIL_PGP_PASSPHRASE_REQUIRED. */
  DecryptEmailPgp: Method<[request: { account_id: string; ciphertext: string; passphrase?: string }], { plaintext: string }>;
  SignEmailPgp: Method<[request: { account_id: string; message: string }], { armored: string }>;
  VerifyEmailPgp: Method<[request: { sender_email: string; message: string; signature: string }], Wire.PgpVerifyResult>;
  ImportSmimeIdentity: Method<[request: { account_id: string; p12_data: string; password: string }], Wire.SmimeIdentity>;
  ListSmimeIdentities: Method<OfAccount, Wire.SmimeIdentity[]>;
  DeleteSmimeIdentity: Method<[id: string], null>;
  SetDefaultSmimeIdentity: Method<[accountId: string, id: string], null>;
  ExportSmimeCert: Method<[id: string], { cert_pem: string }>;
  SignEmailSmime: Method<[request: { account_id: string; body: string }], { smime: string }>;
  EncryptEmailSmime: Method<
    [
      request: {
        account_id: string;
        recipient_emails: string[];
        recipient_certs_pem: string[];
        body: string;
        body_html?: string;
        attachments?: Wire.ComposeAttachment[];
        sign: boolean;
      },
    ],
    { smime: string }
  >;
  DecryptEmailSmime: Method<[request: { account_id: string; encrypted_body: string }], { decrypted: string }>;
  VerifyEmailSmime: Method<[signedBody: string, from: string], Wire.SmimeVerifyResult>;
  CleanupSmimeForAccount: Method<OfAccount, null>;

  // Calendar
  ListAccountCalendars: Method<OfAccount, Wire.GoogleCalendarEntry[]>;
  SetCalendarVisibility: Method<[rowId: string, visible: boolean], null>;
  SubscribeHolidayCalendar: Method<[accountId: string, locale: string], Wire.GoogleCalendarSyncResult>;
  SyncAccountCalendar: Method<OfAccount, Wire.GoogleCalendarSyncResult>;
  ConfigureCaldav: Method<[accountId: string, url: string, username: string, password: string], Wire.CaldavConfig>;
  ListCalendarEvents: Method<[accountId: string, from: string, to: string], Wire.CalendarEvent[]>;
  SearchCalendarEvents: Method<[accountId: string, query: string, limit: number], Wire.CalendarEvent[]>;
  GetCalendarEvent: Method<[eventId: string], Wire.CalendarEvent>;
  CreateCalendarEvent: Method<[request: Wire.CreateCalendarEventRequest], Wire.CalendarEvent>;
  UpdateCalendarEvent: Method<[request: Wire.UpdateCalendarEventRequest], Wire.CalendarEvent>;
  DeleteCalendarEvent: Method<[eventId: string, scope: "single" | "all"], null>;
  DuplicateCalendarEvent: Method<[eventId: string], Wire.CalendarEvent>;
  CheckEventConflict: Method<[accountId: string, start: string, end: string, exceptEventId: string], Wire.CalendarEvent[]>;
  /** MAIL_RSVP_REPLY_QUEUED says that the answer is kept and only its mail waits. */
  UpdateRsvp: Method<[eventId: string, answer: string], Wire.CalendarEvent>;
  GenerateRsvpReply: Method<[eventId: string, answer: string, accountEmail: string], string>;
  AutoImportCalendarEvents: Method<[accountId: string, emailId: string, html: string, text: string], Wire.CalendarEvent[]>;
  GoogleCalendarFreeBusy: Method<[request: { account_id: string; emails: string[]; time_min: string; time_max: string }], Wire.GoogleCalendarFreeBusyResponse>;
  GoogleCalendarMoveEvent: Method<[accountId: string, calendarId: string, eventId: string, toCalendarId: string], Wire.CalendarEvent>;
  ExportCalendarIcs: Method<[request: { account_id: string; calendar_ids?: string[]; from_date?: string; to_date?: string }], string>;
  ListCalendarCategories: Method<OfAccount, Wire.CalendarCategory[]>;
  CreateCalendarCategory: Method<[accountId: string, name: string, color: string], Wire.CalendarCategory>;
  UpdateCalendarCategory: Method<[id: string, name: string, color: string], null>;
  DeleteCalendarCategory: Method<[id: string], null>;
};

type Command<Body, Result> = { body: Body; result: Result };

/** Calls that take one body (`call_backend` of the engine). */
export type MailCommands = {
  GetForwardedAttachments: Command<{ account_id: string; email_uid: number; folder_id: string }, Wire.ComposeAttachment[]>;
  StartAutoSync: Command<{ account_id: string | null; interval_minutes: number }, null>;
  StopAutoSync: Command<Record<string, never>, null>;
  SnoozeEmail: Command<Wire.SnoozeRequest, null>;
  SetReminder: Command<Wire.ReminderRequest, null>;
  ListBySmartCategory: Command<{ category: Wire.SmartCategory; account_id?: string; limit?: number; offset?: number }, Wire.EmailSummary[]>;
  ClassifyEmailsSmart: Command<{ account_id: string }, null>;
  /** What agents send waits for its undo window here. */
  ListAgentSendQueue: Command<Record<string, never>, Wire.AgentSendQueueItem[]>;
  CancelAgentSend: Command<{ id: string }, { cancelled: boolean }>;
  DelegateEmail: Command<{ emailId: string; accountId: string; delegateTo: string; note: string }, null>;
  SendMdnReceipt: Command<{ emailId: string; accountId: string }, null>;
  SnoozeCalendarEvent: Command<{ event_id: string; minutes: number }, null>;
  ImportEmlContent: Command<{ content_base64: string; filename: string; account_id: string; folder_id: string }, Wire.Email>;
  ImportMboxContent: Command<{ content_base64: string; filename: string; account_id: string; folder_id: string }, Wire.ImportResult>;
};
