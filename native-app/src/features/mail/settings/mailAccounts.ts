import { MailError, mailError } from "../data/errors";
import {
  type ConnectivityPort,
  DEFAULT_REQUEST_TIMEOUT_MS,
  IdempotentExecutor,
  OfflineMutationQueue,
  type SettingsClock,
  withTimeout,
} from "./runtime";

// ---------------------------------------------------------------------------
// Constants & Domain Types
// ---------------------------------------------------------------------------

export const MAX_ALIAS_LENGTH = 24;
export const DEFAULT_IMAP_PORT = "993";
export const DEFAULT_POP3_PORT = "995";
export const DEFAULT_SMTP_PORT = "587";
export const FOREGROUND_COALESCE_MS = 250;

export type AccountsView = "list" | "picker" | "oauth" | "imap" | "exchange";
export type OAuthProvider = "gmail" | "outlook";
export type AddAccountOption = "gmail" | "outlook" | "imap" | "exchange";
export type IncomingProtocol = "imap" | "pop3";
export type EncryptionMode = "Tls" | "StartTls" | "None";
export type Pop3EncryptionMode = "Tls" | "StartTls";

export const ADD_OPTIONS: readonly AddAccountOption[] = [
  "gmail",
  "outlook",
  "imap",
  "exchange",
];

export const POP3_ENCRYPTIONS: readonly Pop3EncryptionMode[] = ["Tls", "StartTls"];
export const IMAP_ENCRYPTIONS: readonly EncryptionMode[] = ["Tls", "StartTls", "None"];

export interface MailAccount {
  readonly id: string;
  readonly email: string;
  readonly displayName: string;
  readonly provider: string;
  readonly status: string;
}

export interface AccountDisplaySettings {
  readonly colors: Readonly<Record<string, string>>;
  readonly aliases: Readonly<Record<string, string>>;
  readonly aiExcluded: readonly string[];
  readonly order: readonly string[];
}

export const EMPTY_ACCOUNT_DISPLAY: AccountDisplaySettings = {
  colors: {},
  aliases: {},
  aiExcluded: [],
  order: [],
};

export type MailAccountsLoadState =
  | { readonly status: "loading" }
  | { readonly status: "unavailable"; readonly messageKey: string; readonly code?: string }
  | { readonly status: "error"; readonly messageKey: string; readonly code?: string }
  | { readonly status: "empty" }
  | { readonly status: "ready" };

export type AccountsFeedback =
  | null
  | {
      readonly kind: "error";
      readonly messageKey: string;
      readonly code?: string;
      readonly detail?: string;
    }
  | {
      readonly kind: "success";
      readonly messageKey: string;
      readonly params?: Readonly<Record<string, string>>;
    };

export interface ImapFormState {
  readonly email: string;
  readonly password: string;
  readonly protocol: IncomingProtocol;
  readonly deleteAfterDownload: boolean;
  readonly imapHost: string;
  readonly imapPort: string;
  readonly imapEncryption: EncryptionMode;
  readonly smtpHost: string;
  readonly smtpPort: string;
  readonly smtpEncryption: EncryptionMode;
  readonly showAdvanced: boolean;
}

export function createInitialImapForm(): ImapFormState {
  return {
    email: "",
    password: "",
    protocol: "imap",
    deleteAfterDownload: false,
    imapHost: "",
    imapPort: DEFAULT_IMAP_PORT,
    imapEncryption: "Tls",
    smtpHost: "",
    smtpPort: DEFAULT_SMTP_PORT,
    smtpEncryption: "StartTls",
    showAdvanced: false,
  };
}

export interface OAuthSession {
  readonly attemptId: number;
  readonly provider: OAuthProvider;
  readonly state: string | null;
  readonly authUrl: string | null;
}

export interface MailAccountsState {
  readonly loadState: MailAccountsLoadState;
  readonly hasLoaded: boolean;
  readonly accounts: readonly MailAccount[];
  readonly skippedMalformedCount: number;
  readonly display: AccountDisplaySettings;
  readonly view: AccountsView;
  readonly feedback: AccountsFeedback;
  readonly editingAccountId: string | null;
  readonly imapForm: ImapFormState;
  readonly oauth: OAuthSession | null;
  readonly oauthAttemptSeq: number;
  readonly busy: boolean;
  readonly pendingAccountIds: readonly string[];
  readonly offlineQueueSize: number;
}

// ---------------------------------------------------------------------------
// External / Unshown Port Interfaces
// ---------------------------------------------------------------------------

export interface HandlerError {
  readonly code?: string;
  readonly message?: string;
  readonly detail?: string;
}

export interface HandlerJsonResponse {
  readonly ok: boolean;
  readonly resultJson?: string;
  readonly error?: HandlerError;
}

export interface HandlerVoidResponse {
  readonly ok: boolean;
  readonly error?: HandlerError;
}

/**
 * Wraps the unshown `MailSettingsHandler` bridge calls.
 * `idempotencyKey` is passed on writes so the transport/backend can deduplicate retries.
 * CHECK: Original handler signatures in the contract did not include `idempotencyKey`;
 * the adapter can forward it as a header or ignore it if unsupported.
 */
export interface MailAccountsTransport {
  mailListAccounts(): Promise<HandlerJsonResponse>;
  mailBeginOAuth(provider: OAuthProvider): Promise<HandlerJsonResponse>;
  mailOAuthCancel(state: string): Promise<void>;
  mailProbeServerCertificate(requestJson: string): Promise<HandlerJsonResponse>;
  mailTestConnection(requestJson: string): Promise<HandlerJsonResponse>;
  mailAddAccount(requestJson: string, idempotencyKey: string): Promise<HandlerVoidResponse>;
  mailDeleteAccount(accountId: string, idempotencyKey: string): Promise<HandlerVoidResponse>;
  mailReconnectAccount(accountId: string, idempotencyKey: string): Promise<HandlerVoidResponse>;
  /**
   * CHECK: Defect #2 notes OAuth completion must be correlated by `state` rather than
   * diffing `preOAuthIds`. The contract does not show a dedicated OAuth status query
   * or success event carrying `state`, so this optional port allows polling/verifying
   * completion by `state` when available.
   */
  mailCheckOAuthState?(state: string): Promise<{ readonly status: "pending" | "completed" | "failed" }>;
}

/** Wraps the unshown `../app/account_display` store. */
export interface AccountDisplayPort {
  loadAccountDisplay(): Promise<AccountDisplaySettings>;
  setAccountColor(accountId: string, color: string, idempotencyKey: string): Promise<void>;
  setAccountAlias(accountId: string, alias: string, idempotencyKey: string): Promise<void>;
  setAccountAiAccess(accountId: string, allowed: boolean, idempotencyKey: string): Promise<void>;
  setAccountOrder(accountIds: readonly string[], idempotencyKey: string): Promise<void>;
}

/** Wraps the unshown `useMailServerTrust` / `<MailServerTrustPanel>` TLS pinning logic. */
export interface MailServerTrustPort {
  readonly blocked: boolean;
  readonly pin: string | null;
  reset(): void;
  noteFailure(failureText: string): boolean;
}

/** Wraps native Expo auth browser (replaces web `window.open`). */
export interface OAuthBrowserPort {
  openAuthUrl(url: string): Promise<void>;
}

/** Wraps native danger confirmation dialog (replaces `useConfirm`). */
export interface ConfirmPort {
  confirm(request: {
    readonly titleKey: string;
    readonly messageKey: string;
    readonly params?: Readonly<Record<string, string>>;
    readonly destructive?: boolean;
  }): Promise<boolean>;
}

/** Wraps error classification helpers marked `NOT SHOWN` in the contract. */
export interface MailSettingsErrorClassifier {
  classifyLoadFailure(
    error: HandlerError | undefined,
    fallbackKey: string,
    unavailableKey: string,
  ): { readonly status: "unavailable" | "error"; readonly messageKey: string };
  localizedOAuthError(code: string | undefined): string | null;
  failureKey(error: HandlerError | undefined, fallbackKey: string): string;
}

/** Wraps event subscriptions (`onMailAccountsChanged`, OAuth completion callback). */
export interface MailAccountsEventsPort {
  onMailAccountsChanged(listener: () => void): () => void;
  onOAuthCompleted?(listener: (event: { readonly state: string; readonly ok: boolean }) => void): () => void;
}

// ---------------------------------------------------------------------------
// Parsing, Validation & Ordering (Pure Functions)
// ---------------------------------------------------------------------------

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export type ParseAccountsResult =
  | {
      readonly ok: true;
      readonly accounts: readonly MailAccount[];
      readonly skippedCount: number;
    }
  | { readonly ok: false; readonly errorKey: "mailSettings.accounts.invalidData" };

/**
 * Parses `mailListAccounts` JSON.
 * Fixes Defect #11: skips individual malformed items and reports `skippedCount`
 * instead of failing the entire list when one item is bad.
 * CHECK: Requires non-empty string `id` and non-empty string `email`; verify whether
 * empty `email` is ever valid for partially-provisioned accounts.
 */
export function parseMailAccounts(rawJson: string | undefined): ParseAccountsResult {
  if (typeof rawJson !== "string") {
    return { ok: false, errorKey: "mailSettings.accounts.invalidData" };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawJson);
  } catch {
    return { ok: false, errorKey: "mailSettings.accounts.invalidData" };
  }
  if (!Array.isArray(parsed)) {
    return { ok: false, errorKey: "mailSettings.accounts.invalidData" };
  }

  const accounts: MailAccount[] = [];
  let skippedCount = 0;

  for (const item of parsed) {
    if (
      !isRecord(item) ||
      typeof item.id !== "string" ||
      item.id.length === 0 ||
      typeof item.email !== "string" ||
      item.email.length === 0
    ) {
      skippedCount += 1;
      continue;
    }
    accounts.push({
      id: item.id,
      email: item.email,
      displayName: typeof item.display_name === "string" ? item.display_name : "",
      provider: typeof item.provider === "string" ? item.provider : "",
      status: typeof item.status === "string" ? item.status : "",
    });
  }

  return { ok: true, accounts, skippedCount };
}

export function parseHttpsUrl(raw: string): string | null {
  try {
    const url = new URL(raw);
    if (url.protocol !== "https:" || url.hostname.length === 0) {
      return null;
    }
    return url.toString();
  } catch {
    return null;
  }
}

export type ParseOAuthStartResult =
  | { readonly ok: true; readonly state: string | null; readonly authUrl: string | null }
  | { readonly ok: false; readonly errorKey: "mailSettings.accounts.invalidAuthLink" };

/**
 * Parses `mailBeginOAuth` JSON per contract:
 * - optional non-empty string `state`
 * - optional `auth_url` (must be valid `https:` URL if present)
 * - if `auth_url` is absent, `state` must be non-null
 */
export function parseOAuthStartResponse(rawJson: string | undefined): ParseOAuthStartResult {
  if (typeof rawJson !== "string") {
    return { ok: false, errorKey: "mailSettings.accounts.invalidAuthLink" };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawJson);
  } catch {
    return { ok: false, errorKey: "mailSettings.accounts.invalidAuthLink" };
  }
  if (!isRecord(parsed)) {
    return { ok: false, errorKey: "mailSettings.accounts.invalidAuthLink" };
  }

  const state =
    typeof parsed.state === "string" && parsed.state.trim().length > 0
      ? parsed.state
      : null;

  let authUrl: string | null = null;
  if (parsed.auth_url !== undefined && parsed.auth_url !== null && parsed.auth_url !== "") {
    if (typeof parsed.auth_url !== "string") {
      return { ok: false, errorKey: "mailSettings.accounts.invalidAuthLink" };
    }
    authUrl = parseHttpsUrl(parsed.auth_url);
    if (authUrl === null) {
      return { ok: false, errorKey: "mailSettings.accounts.invalidAuthLink" };
    }
  }

  if (authUrl === null && state === null) {
    return { ok: false, errorKey: "mailSettings.accounts.invalidAuthLink" };
  }

  return { ok: true, state, authUrl };
}

export function validatePort(text: string): number | null {
  const trimmed = text.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const port = Number(trimmed);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  return port;
}

export function guessSmtpHost(imapHost: string): string {
  return imapHost.replace(/^(imap|pop|pop3)\./, "smtp.");
}

export interface ValidatedImapInput {
  readonly username: string;
  readonly password: string;
  readonly protocol: IncomingProtocol;
  readonly deleteAfterDownload: boolean;
  readonly imapHost: string;
  readonly imapPort: number;
  readonly imapEncryption: EncryptionMode;
  readonly smtpHost: string;
  readonly smtpPort: number;
  readonly smtpEncryption: EncryptionMode;
}

export type ImapValidationResult =
  | { readonly ok: true; readonly value: ValidatedImapInput }
  | { readonly ok: false; readonly errorKey: string; readonly expandAdvanced: boolean };

export function validateImapForm(form: ImapFormState): ImapValidationResult {
  const username = form.email.trim();
  const password = form.password; // Untrimmed per contract
  const imapHost = form.imapHost.trim();

  if (!username || !password || !imapHost) {
    return { ok: false, errorKey: "mailSettings.accounts.imapRequired", expandAdvanced: false };
  }

  const imapPort = validatePort(form.imapPort);
  const smtpPort = validatePort(form.smtpPort);
  if (imapPort === null || smtpPort === null) {
    return { ok: false, errorKey: "account.portRange", expandAdvanced: true };
  }

  if (form.protocol === "pop3" && form.imapEncryption === "None") {
    // Contract: POP3 sign-in is refused without encryption.
    return { ok: false, errorKey: "mailSettings.accounts.pop3EncryptionRequired", expandAdvanced: true };
  }

  const smtpHost = form.smtpHost.trim() || guessSmtpHost(imapHost);

  return {
    ok: true,
    value: {
      username,
      password,
      protocol: form.protocol,
      deleteAfterDownload: form.deleteAfterDownload,
      imapHost,
      imapPort,
      imapEncryption: form.imapEncryption,
      smtpHost,
      smtpPort,
      smtpEncryption: form.smtpEncryption,
    },
  };
}

export function buildTestConnectionPayload(
  input: ValidatedImapInput,
  tlsPinSha256: string | null,
): Record<string, unknown> {
  return {
    ...(input.protocol === "pop3"
      ? { protocol: input.protocol, pop3_delete_after_download: input.deleteAfterDownload }
      : {}),
    imap_host: input.imapHost,
    imap_port: input.imapPort,
    imap_encryption: input.imapEncryption,
    username: input.username,
    auth_type: "password",
    password: input.password,
    tls_pin_sha256: tlsPinSha256,
  };
}

export function buildAddAccountPayload(
  input: ValidatedImapInput,
  tlsPinSha256: string | null,
): Record<string, unknown> {
  return {
    ...(input.protocol === "pop3"
      ? { protocol: input.protocol, pop3_delete_after_download: input.deleteAfterDownload }
      : {}),
    email: input.username,
    display_name: input.username,
    auth_type: "password",
    imap_host: input.imapHost,
    imap_port: input.imapPort,
    imap_encryption: input.imapEncryption,
    smtp_host: input.smtpHost,
    smtp_port: input.smtpPort,
    smtp_encryption: input.smtpEncryption,
    username: input.username,
    password: input.password,
    tls_pin_sha256: tlsPinSha256,
  };
}

export function accountNeedsAttention(account: Pick<MailAccount, "status">): boolean {
  return account.status !== "" && account.status !== "connected" && account.status !== "ok";
}

export function accountSecondaryLabel(account: Pick<MailAccount, "displayName" | "provider">): string {
  return [account.displayName, account.provider].filter(Boolean).join(" · ");
}

export function accountAliasPlaceholder(email: string): string {
  return email.split("@")[0] ?? "";
}

export function normalizeAlias(raw: string): string {
  return raw.trim().slice(0, MAX_ALIAS_LENGTH);
}

/**
 * Fixes Defect #1: ignore Enter while Korean/CJK IME composition is active.
 */
export function shouldCommitAliasOnKey(key: string, isComposing: boolean): boolean {
  return key === "Enter" && !isComposing;
}

/**
 * Orders accounts according to `display.order`, appending any unordered accounts
 * in their server-returned order.
 * CHECK: The contract marks `orderAccounts` default sort algorithm as `NOT SHOWN`;
 * preserving server order for new accounts is deterministic and avoids jumping rows.
 */
export function orderAccounts(
  accounts: readonly MailAccount[],
  displayOrder: readonly string[],
): readonly MailAccount[] {
  const byId = new Map<string, MailAccount>();
  for (const account of accounts) {
    byId.set(account.id, account);
  }
  const ordered: MailAccount[] = [];
  const seen = new Set<string>();

  for (const id of displayOrder) {
    const found = byId.get(id);
    if (found && !seen.has(id)) {
      ordered.push(found);
      seen.add(id);
    }
  }
  for (const account of accounts) {
    if (!seen.has(account.id)) {
      ordered.push(account);
      seen.add(account.id);
    }
  }
  return ordered;
}

export function moveAccountId(
  orderedIds: readonly string[],
  index: number,
  delta: -1 | 1,
): string[] | null {
  const target = index + delta;
  if (index < 0 || index >= orderedIds.length || target < 0 || target >= orderedIds.length) {
    return null;
  }
  const next = [...orderedIds];
  const a = next[index];
  const b = next[target];
  if (a === undefined || b === undefined) return null;
  next[index] = b;
  next[target] = a;
  return next;
}

// ---------------------------------------------------------------------------
// State Machine / Pure Reducer
// ---------------------------------------------------------------------------

export function createInitialMailAccountsState(): MailAccountsState {
  return {
    loadState: { status: "loading" },
    hasLoaded: false,
    accounts: [],
    skippedMalformedCount: 0,
    display: EMPTY_ACCOUNT_DISPLAY,
    view: "list",
    feedback: null,
    editingAccountId: null,
    imapForm: createInitialImapForm(),
    oauth: null,
    oauthAttemptSeq: 0,
    busy: false,
    pendingAccountIds: [],
    offlineQueueSize: 0,
  };
}

export type MailAccountsAction =
  | { readonly type: "LOAD_START" }
  | {
      readonly type: "LOAD_SUCCESS";
      readonly accounts: readonly MailAccount[];
      readonly skippedMalformedCount: number;
    }
  | {
      readonly type: "LOAD_FAILURE";
      readonly status: "unavailable" | "error";
      readonly messageKey: string;
      readonly code?: string;
    }
  | { readonly type: "DISPLAY_LOADED"; readonly display: AccountDisplaySettings }
  | { readonly type: "SET_FEEDBACK"; readonly feedback: AccountsFeedback }
  | { readonly type: "SET_BUSY"; readonly busy: boolean }
  | { readonly type: "SET_ACCOUNT_PENDING"; readonly accountId: string; readonly pending: boolean }
  | { readonly type: "OPEN_PICKER" }
  | { readonly type: "CANCEL_PICKER" }
  | { readonly type: "OPEN_EXCHANGE" }
  | { readonly type: "BACK_TO_PICKER" }
  | { readonly type: "OPEN_IMAP" }
  | { readonly type: "BACK_FROM_IMAP" }
  | { readonly type: "IMAP_CHANGE_PROTOCOL"; readonly protocol: IncomingProtocol }
  | { readonly type: "IMAP_PATCH_FORM"; readonly patch: Partial<ImapFormState> }
  | { readonly type: "IMAP_RESET_FULL" }
  | { readonly type: "OAUTH_ATTEMPT_BUMP" }
  | { readonly type: "OAUTH_ENTER"; readonly session: OAuthSession }
  | { readonly type: "OAUTH_EXIT"; readonly feedback?: AccountsFeedback }
  | { readonly type: "SET_EDITING_ACCOUNT"; readonly accountId: string | null }
  | { readonly type: "SET_OFFLINE_QUEUE_SIZE"; readonly size: number };

export function mailAccountsReducer(
  state: MailAccountsState,
  action: MailAccountsAction,
): MailAccountsState {
  switch (action.type) {
    case "LOAD_START":
      if (state.hasLoaded) return state;
      return { ...state, loadState: { status: "loading" } };

    case "LOAD_SUCCESS":
      return {
        ...state,
        hasLoaded: true,
        accounts: action.accounts,
        skippedMalformedCount: action.skippedMalformedCount,
        loadState: action.accounts.length === 0 ? { status: "empty" } : { status: "ready" },
      };

    case "LOAD_FAILURE":
      // Fixes Defect #12: clear `accounts` when entering error/unavailable so stale rows
      // are never rendered alongside the error state.
      return {
        ...state,
        accounts: [],
        skippedMalformedCount: 0,
        loadState: { status: action.status, messageKey: action.messageKey, code: action.code },
      };

    case "DISPLAY_LOADED":
      return { ...state, display: action.display };

    case "SET_FEEDBACK":
      return { ...state, feedback: action.feedback };

    case "SET_BUSY":
      return { ...state, busy: action.busy };

    case "SET_ACCOUNT_PENDING": {
      const exists = state.pendingAccountIds.includes(action.accountId);
      if (action.pending && !exists) {
        return { ...state, pendingAccountIds: [...state.pendingAccountIds, action.accountId] };
      }
      if (!action.pending && exists) {
        return {
          ...state,
          pendingAccountIds: state.pendingAccountIds.filter((id) => id !== action.accountId),
        };
      }
      return state;
    }

    case "OPEN_PICKER":
      return { ...state, feedback: null, view: "picker" };

    case "CANCEL_PICKER":
      return {
        ...state,
        oauthAttemptSeq: state.oauthAttemptSeq + 1,
        oauth: null,
        view: "list",
      };

    case "OPEN_EXCHANGE":
      return { ...state, feedback: null, view: "exchange" };

    case "BACK_TO_PICKER":
      return { ...state, view: "picker" };

    case "OPEN_IMAP":
      return {
        ...state,
        feedback: null,
        imapForm: createInitialImapForm(),
        view: "imap",
      };

    case "BACK_FROM_IMAP":
      // Fixes Defect #13: full reset including email and imapHost on Back.
      return {
        ...state,
        imapForm: createInitialImapForm(),
        view: "picker",
      };

    case "IMAP_CHANGE_PROTOCOL":
      return {
        ...state,
        imapForm: {
          ...state.imapForm,
          protocol: action.protocol,
          imapHost: "",
          imapPort: action.protocol === "pop3" ? DEFAULT_POP3_PORT : DEFAULT_IMAP_PORT,
          imapEncryption: "Tls",
          deleteAfterDownload: action.protocol === "pop3" ? state.imapForm.deleteAfterDownload : false,
        },
      };

    case "IMAP_PATCH_FORM":
      return {
        ...state,
        imapForm: { ...state.imapForm, ...action.patch },
      };

    case "IMAP_RESET_FULL":
      return { ...state, imapForm: createInitialImapForm() };

    case "OAUTH_ATTEMPT_BUMP":
      return { ...state, oauthAttemptSeq: state.oauthAttemptSeq + 1 };

    case "OAUTH_ENTER":
      return { ...state, view: "oauth", oauth: action.session };

    case "OAUTH_EXIT":
      return {
        ...state,
        view: "list",
        oauth: null,
        feedback: action.feedback !== undefined ? action.feedback : state.feedback,
      };

    case "SET_EDITING_ACCOUNT":
      return { ...state, editingAccountId: action.accountId };

    case "SET_OFFLINE_QUEUE_SIZE":
      return { ...state, offlineQueueSize: action.size };
  }
}

// ---------------------------------------------------------------------------
// Offline Queue Payload for Display / Order Mutations
// ---------------------------------------------------------------------------

type DisplayMutation =
  | { readonly kind: "color"; readonly accountId: string; readonly color: string }
  | { readonly kind: "alias"; readonly accountId: string; readonly alias: string }
  | { readonly kind: "aiAccess"; readonly accountId: string; readonly allowed: boolean }
  | { readonly kind: "order"; readonly order: readonly string[] };

// ---------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------

export interface MailAccountsControllerDeps {
  readonly transport: MailAccountsTransport;
  readonly display: AccountDisplayPort;
  readonly trust: MailServerTrustPort;
  readonly browser: OAuthBrowserPort;
  readonly confirm: ConfirmPort;
  readonly classifier: MailSettingsErrorClassifier;
  readonly events: MailAccountsEventsPort;
  readonly clock: SettingsClock;
  readonly connectivity: ConnectivityPort;
  readonly timeoutMs?: number;
}

export interface MailAccountsController {
  getState(): MailAccountsState;
  getOrderedAccounts(): readonly MailAccount[];
  subscribe(listener: () => void): () => void;
  dispatch(action: MailAccountsAction): void;

  loadAccounts(): Promise<void>;
  loadDisplay(): Promise<void>;
  onForeground(): void;

  openPicker(): void;
  cancelPicker(): void;
  openImap(): void;
  backFromImap(): void;
  changeProtocol(next: IncomingProtocol): void;

  startOAuth(provider: OAuthProvider): Promise<void>;
  reopenOAuth(): Promise<void>;
  cancelOAuth(): Promise<void>;
  handleOAuthCallback(stateToken: string, ok: boolean): Promise<void>;

  connectImap(): Promise<boolean>;
  reconnectAccount(account: MailAccount): Promise<void>;
  removeAccount(account: MailAccount): Promise<void>;

  setAccountColor(accountId: string, color: string): Promise<void>;
  setAccountAlias(accountId: string, rawValue: string): Promise<void>;
  setAccountAiAccess(accountId: string, allowed: boolean): Promise<void>;
  moveAccount(index: number, delta: -1 | 1): Promise<void>;

  flushOfflineQueue(): Promise<void>;
  dispose(): void;
}

export function createMailAccountsController(
  deps: MailAccountsControllerDeps,
): MailAccountsController {
  const timeoutMs = deps.timeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
  const executor = new IdempotentExecutor(deps.clock, "mail-accounts");
  const listeners = new Set<() => void>();

  let state = createInitialMailAccountsState();
  let disposed = false;
  let loadSeq = 0;
  let cancelForegroundDebounce: (() => void) | null = null;

  const dispatch = (action: MailAccountsAction): void => {
    if (disposed) return;
    const next = mailAccountsReducer(state, action);
    if (next !== state) {
      state = next;
      for (const listener of [...listeners]) listener();
    }
  };

  const displayQueue = new OfflineMutationQueue<DisplayMutation>({
    clock: deps.clock,
    connectivity: deps.connectivity,
    send: async (mutation, idempotencyKey) => {
      await withTimeout(deps.clock, timeoutMs, async () => {
        switch (mutation.kind) {
          case "color":
            await deps.display.setAccountColor(mutation.accountId, mutation.color, idempotencyKey);
            break;
          case "alias":
            await deps.display.setAccountAlias(mutation.accountId, mutation.alias, idempotencyKey);
            break;
          case "aiAccess":
            await deps.display.setAccountAiAccess(mutation.accountId, mutation.allowed, idempotencyKey);
            break;
          case "order":
            await deps.display.setAccountOrder(mutation.order, idempotencyKey);
            break;
        }
      });
    },
    onPermanentFailure: () => {
      dispatch({
        type: "SET_FEEDBACK",
        feedback: { kind: "error", messageKey: "mailSettings.accounts.displaySaveFailed" },
      });
    },
    onChange: (size) => {
      dispatch({ type: "SET_OFFLINE_QUEUE_SIZE", size });
    },
  });

  async function safeCancelOAuthState(stateToken: string): Promise<void> {
    // Fixes Defect #3: never let a failed cancel reject and trap the user in OAuth view.
    try {
      await withTimeout(deps.clock, timeoutMs, () => deps.transport.mailOAuthCancel(stateToken));
    } catch {
      // Intentionally swallowed per Defect #3.
    }
  }

  async function loadAccounts(): Promise<void> {
    if (disposed) return;
    const seq = ++loadSeq;
    dispatch({ type: "LOAD_START" });

    try {
      const response = await withTimeout(deps.clock, timeoutMs, () =>
        deps.transport.mailListAccounts(),
      );
      // Fixes Defect #5 & #6: ignore stale or post-dispose responses.
      if (disposed || seq !== loadSeq) return;

      if (!response.ok) {
        const classified = deps.classifier.classifyLoadFailure(
          response.error,
          "mailSettings.accounts.loadFailed",
          "mailSettings.common.serviceUnavailable",
        );
        dispatch({
          type: "LOAD_FAILURE",
          status: classified.status,
          messageKey: classified.messageKey,
          code: response.error?.code,
        });
        return;
      }

      const parsed = parseMailAccounts(response.resultJson);
      if (!parsed.ok) {
        dispatch({
          type: "LOAD_FAILURE",
          status: "error",
          messageKey: parsed.errorKey,
        });
        return;
      }

      dispatch({
        type: "LOAD_SUCCESS",
        accounts: parsed.accounts,
        skippedMalformedCount: parsed.skippedCount,
      });

      // Fixes Defect #2: verify OAuth completion by `state` when waiting on OAuth,
      // rather than diffing `preOAuthIds` (which breaks re-auth).
      if (state.view === "oauth" && state.oauth?.state && deps.transport.mailCheckOAuthState) {
        const activeState = state.oauth.state;
        try {
          const check = await withTimeout(deps.clock, timeoutMs, () =>
            deps.transport.mailCheckOAuthState!(activeState),
          );
          if (disposed || state.oauth?.state !== activeState) return;
          if (check.status === "completed") {
            dispatch({
              type: "OAUTH_EXIT",
              feedback: { kind: "success", messageKey: "mailSettings.accounts.connected" },
            });
          } else if (check.status === "failed") {
            dispatch({
              type: "OAUTH_EXIT",
              feedback: { kind: "error", messageKey: "mailSettings.accounts.oauthUnavailable" },
            });
          }
        } catch {
          // Stay on OAuth waiting view if status probe transiently fails.
        }
      }
    } catch (rawError) {
      if (disposed || seq !== loadSeq) return;
      const err = mailError(rawError);
      dispatch({
        type: "LOAD_FAILURE",
        status: err.code === "MAIL_TIMEOUT" || err.code === "MAIL_UNAVAILABLE" ? "unavailable" : "error",
        messageKey: "mailSettings.accounts.loadFailed",
        code: err.code,
      });
    }
  }

  async function loadDisplay(): Promise<void> {
    if (disposed) return;
    try {
      const display = await withTimeout(deps.clock, timeoutMs, () =>
        deps.display.loadAccountDisplay(),
      );
      if (disposed) return;
      dispatch({ type: "DISPLAY_LOADED", display });
    } catch {
      if (disposed) return;
      dispatch({
        type: "SET_FEEDBACK",
        feedback: { kind: "error", messageKey: "mailSettings.accounts.displayLoadFailed" },
      });
    }
  }

  function onForeground(): void {
    if (disposed) return;
    // Fixes Defect #6: coalesce simultaneous visibilitychange + focus events.
    if (cancelForegroundDebounce) cancelForegroundDebounce();
    cancelForegroundDebounce = deps.clock.after(FOREGROUND_COALESCE_MS, () => {
      cancelForegroundDebounce = null;
      void loadAccounts();
    });
  }

  async function startOAuth(provider: OAuthProvider): Promise<void> {
    await executor.runExclusive("oauth:transition", async () => {
      if (disposed) return;
      dispatch({ type: "SET_BUSY", busy: true });
      dispatch({ type: "SET_FEEDBACK", feedback: null });
      dispatch({ type: "OAUTH_ATTEMPT_BUMP" });
      const attemptId = state.oauthAttemptSeq;

      try {
        const res = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailBeginOAuth(provider),
        );
        if (disposed || attemptId !== state.oauthAttemptSeq) {
          const parsedLate = parseOAuthStartResponse(res.resultJson);
          if (parsedLate.ok && parsedLate.state) {
            await safeCancelOAuthState(parsedLate.state);
          }
          return;
        }

        if (!res.ok) {
          const messageKey =
            deps.classifier.localizedOAuthError(res.error?.code) ??
            "mailSettings.accounts.oauthUnavailable";
          dispatch({
            type: "SET_FEEDBACK",
            feedback: {
              kind: "error",
              messageKey,
              code: res.error?.code,
              detail: res.error?.detail,
            },
          });
          return;
        }

        const parsed = parseOAuthStartResponse(res.resultJson);
        if (!parsed.ok) {
          dispatch({
            type: "SET_FEEDBACK",
            feedback: { kind: "error", messageKey: parsed.errorKey },
          });
          return;
        }

        if (parsed.authUrl) {
          await deps.browser.openAuthUrl(parsed.authUrl);
        }
        if (disposed || attemptId !== state.oauthAttemptSeq) {
          if (parsed.state) await safeCancelOAuthState(parsed.state);
          return;
        }

        dispatch({
          type: "OAUTH_ENTER",
          session: {
            attemptId,
            provider,
            state: parsed.state,
            authUrl: parsed.authUrl,
          },
        });
      } catch (rawError) {
        if (disposed) return;
        const err = mailError(rawError);
        dispatch({
          type: "SET_FEEDBACK",
          feedback: {
            kind: "error",
            messageKey: "mailSettings.accounts.oauthUnavailable",
            code: err.code,
            detail: err.message,
          },
        });
      } finally {
        if (!disposed) dispatch({ type: "SET_BUSY", busy: false });
      }
    });
  }

  async function cancelOAuth(): Promise<void> {
    await executor.runExclusive("oauth:transition", async () => {
      if (disposed) return;
      const activeState = state.oauth?.state ?? null;
      dispatch({ type: "OAUTH_ATTEMPT_BUMP" });
      dispatch({ type: "SET_BUSY", busy: true });
      try {
        if (activeState) {
          await safeCancelOAuthState(activeState);
        }
      } finally {
        if (!disposed) {
          dispatch({ type: "OAUTH_EXIT" });
          dispatch({ type: "SET_BUSY", busy: false });
        }
      }
    });
  }

  async function reopenOAuth(): Promise<void> {
    // Fixes Defect #3 & #4: guard under the same exclusive lock before cancelling.
    const provider = state.oauth?.provider;
    if (!provider) return;

    await executor.runExclusive("oauth:transition", async () => {
      if (disposed) return;
      const activeState = state.oauth?.state ?? null;
      dispatch({ type: "SET_BUSY", busy: true });
      dispatch({ type: "OAUTH_ATTEMPT_BUMP" });
      if (activeState) {
        await safeCancelOAuthState(activeState);
      }
    });

    if (!disposed) {
      await startOAuth(provider);
    }
  }

  async function handleOAuthCallback(stateToken: string, ok: boolean): Promise<void> {
    if (disposed) return;
    if (state.view !== "oauth" || !state.oauth || state.oauth.state !== stateToken) {
      return;
    }
    if (ok) {
      dispatch({
        type: "OAUTH_EXIT",
        feedback: { kind: "success", messageKey: "mailSettings.accounts.connected" },
      });
      await loadAccounts();
    } else {
      dispatch({
        type: "OAUTH_EXIT",
        feedback: { kind: "error", messageKey: "mailSettings.accounts.oauthUnavailable" },
      });
    }
  }

  async function connectImap(): Promise<boolean> {
    const result = await executor.runExclusive("imap:connect", async () => {
      if (disposed || deps.trust.blocked) return false;

      const validated = validateImapForm(state.imapForm);
      if (!validated.ok) {
        if (validated.expandAdvanced) {
          dispatch({ type: "IMAP_PATCH_FORM", patch: { showAdvanced: true } });
        }
        dispatch({
          type: "SET_FEEDBACK",
          feedback: { kind: "error", messageKey: validated.errorKey },
        });
        return false;
      }

      dispatch({ type: "SET_BUSY", busy: true });
      dispatch({ type: "SET_FEEDBACK", feedback: null });

      try {
        const testJson = JSON.stringify(buildTestConnectionPayload(validated.value, deps.trust.pin));
        const probe = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailTestConnection(testJson),
        );
        if (disposed) return false;

        if (!probe.ok) {
          const failureText = `${probe.error?.code ?? ""} ${probe.resultJson ?? ""}`;
          if (deps.trust.noteFailure(failureText)) {
            return false;
          }
          dispatch({
            type: "SET_FEEDBACK",
            feedback: {
              kind: "error",
              messageKey: deps.classifier.failureKey(
                probe.error,
                "mailSettings.accounts.imapConnectFailed",
              ),
              code: probe.error?.code,
              detail: probe.error?.detail,
            },
          });
          return false;
        }

        const addJson = JSON.stringify(buildAddAccountPayload(validated.value, deps.trust.pin));
        const idempotencyKey = executor.nextIdempotencyKey("add-account");
        const added = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailAddAccount(addJson, idempotencyKey),
        );
        if (disposed) return false;

        if (!added.ok) {
          if (deps.trust.noteFailure(added.error?.code ?? "")) {
            return false;
          }
          dispatch({
            type: "SET_FEEDBACK",
            feedback: {
              kind: "error",
              messageKey: deps.classifier.failureKey(
                added.error,
                "mailSettings.accounts.addFailed",
              ),
              code: added.error?.code,
              detail: added.error?.detail,
            },
          });
          return false;
        }

        deps.trust.reset();
        dispatch({ type: "IMAP_RESET_FULL" });
        dispatch({
          type: "OAUTH_EXIT",
          feedback: { kind: "success", messageKey: "mailSettings.accounts.connected" },
        });
        await loadAccounts();
        return true;
      } catch (rawError) {
        if (disposed) return false;
        const err = mailError(rawError);
        dispatch({
          type: "SET_FEEDBACK",
          feedback: {
            kind: "error",
            messageKey: "mailSettings.accounts.connectOrAddFailed",
            code: err.code,
            detail: err.message,
          },
        });
        return false;
      } finally {
        if (!disposed) dispatch({ type: "SET_BUSY", busy: false });
      }
    });

    return result.skipped ? false : result.value;
  }

  async function reconnectAccount(account: MailAccount): Promise<void> {
    // Fixes Defect #4: per-account lock prevents concurrent reconnect calls.
    await executor.runExclusive(`account:reconnect:${account.id}`, async () => {
      if (disposed) return;
      dispatch({ type: "SET_ACCOUNT_PENDING", accountId: account.id, pending: true });
      try {
        const key = executor.nextIdempotencyKey(`reconnect:${account.id}`);
        const res = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailReconnectAccount(account.id, key),
        );
        if (disposed) return;

        if (!res.ok) {
          dispatch({
            type: "SET_FEEDBACK",
            feedback: {
              kind: "error",
              messageKey: deps.classifier.failureKey(
                res.error,
                "mailSettings.accounts.reconnectFailed",
              ),
              code: res.error?.code,
              detail: res.error?.detail,
            },
          });
          return;
        }

        dispatch({
          type: "SET_FEEDBACK",
          feedback: {
            kind: "success",
            messageKey: "mailSettings.accounts.reconnecting",
            params: { email: account.email },
          },
        });
        await loadAccounts();
      } catch (rawError) {
        if (disposed) return;
        const err = mailError(rawError);
        dispatch({
          type: "SET_FEEDBACK",
          feedback: {
            kind: "error",
            messageKey: "mailSettings.accounts.reconnectFailed",
            code: err.code,
            detail: err.message,
          },
        });
      } finally {
        if (!disposed) {
          dispatch({ type: "SET_ACCOUNT_PENDING", accountId: account.id, pending: false });
        }
      }
    });
  }

  async function removeAccount(account: MailAccount): Promise<void> {
    // Fixes Defect #4: acquire lock BEFORE `confirm(...)` so double-tapping Trash
    // cannot open two confirmation dialogs.
    await executor.runExclusive(`account:remove:${account.id}`, async () => {
      if (disposed) return;
      const confirmed = await deps.confirm.confirm({
        titleKey: "mailSettings.accounts.removeTitle",
        messageKey: "mailSettings.accounts.removeConfirm",
        params: { email: account.email },
        destructive: true,
      });
      if (disposed || !confirmed) return;

      dispatch({ type: "SET_BUSY", busy: true });
      dispatch({ type: "SET_ACCOUNT_PENDING", accountId: account.id, pending: true });
      try {
        const key = executor.nextIdempotencyKey(`delete:${account.id}`);
        const res = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailDeleteAccount(account.id, key),
        );
        if (disposed) return;

        if (!res.ok) {
          dispatch({
            type: "SET_FEEDBACK",
            feedback: {
              kind: "error",
              messageKey: deps.classifier.failureKey(
                res.error,
                "mailSettings.accounts.removeFailed",
              ),
              code: res.error?.code,
              detail: res.error?.detail,
            },
          });
          return;
        }

        await loadAccounts();
      } catch (rawError) {
        if (disposed) return;
        const err = mailError(rawError);
        dispatch({
          type: "SET_FEEDBACK",
          feedback: {
            kind: "error",
            messageKey: "mailSettings.accounts.removeFailed",
            code: err.code,
            detail: err.message,
          },
        });
      } finally {
        if (!disposed) {
          dispatch({ type: "SET_ACCOUNT_PENDING", accountId: account.id, pending: false });
          dispatch({ type: "SET_BUSY", busy: false });
        }
      }
    });
  }

  async function enqueueDisplayUpdate(
    optimisticDisplay: AccountDisplaySettings,
    mutation: DisplayMutation,
    dedupeKey: string,
  ): Promise<void> {
    const previous = state.display;
    dispatch({ type: "DISPLAY_LOADED", display: optimisticDisplay });
    const idempotencyKey = executor.nextIdempotencyKey(dedupeKey);
    const outcome = await displayQueue.enqueue(mutation, idempotencyKey, dedupeKey);
    if (disposed) return;
    if (outcome.status === "failed") {
      dispatch({ type: "DISPLAY_LOADED", display: previous });
      dispatch({
        type: "SET_FEEDBACK",
        feedback: {
          kind: "error",
          messageKey: "mailSettings.accounts.displaySaveFailed",
          code: outcome.error.code,
        },
      });
    }
  }

  async function setAccountColor(accountId: string, color: string): Promise<void> {
    await executor.runExclusive(`display:color:${accountId}`, async () => {
      if (disposed) return;
      const next: AccountDisplaySettings = {
        ...state.display,
        colors: { ...state.display.colors, [accountId]: color },
      };
      await enqueueDisplayUpdate(
        next,
        { kind: "color", accountId, color },
        `display:color:${accountId}`,
      );
    });
  }

  async function setAccountAlias(accountId: string, rawValue: string): Promise<void> {
    const normalized = normalizeAlias(rawValue);
    const current = state.display.aliases[accountId] ?? "";
    if (normalized === current) return;

    await executor.runExclusive(`display:alias:${accountId}`, async () => {
      if (disposed) return;
      const nextAliases: Record<string, string> = { ...state.display.aliases };
      if (normalized.length === 0) {
        delete nextAliases[accountId];
      } else {
        nextAliases[accountId] = normalized;
      }
      const next: AccountDisplaySettings = { ...state.display, aliases: nextAliases };
      await enqueueDisplayUpdate(
        next,
        { kind: "alias", accountId, alias: normalized },
        `display:alias:${accountId}`,
      );
    });
  }

  async function setAccountAiAccess(accountId: string, allowed: boolean): Promise<void> {
    await executor.runExclusive(`display:ai:${accountId}`, async () => {
      if (disposed) return;
      const filtered = state.display.aiExcluded.filter((id) => id !== accountId);
      const nextExcluded = allowed ? filtered : [...filtered, accountId];
      const next: AccountDisplaySettings = { ...state.display, aiExcluded: nextExcluded };
      await enqueueDisplayUpdate(
        next,
        { kind: "aiAccess", accountId, allowed },
        `display:ai:${accountId}`,
      );
    });
  }

  async function moveAccount(index: number, delta: -1 | 1): Promise<void> {
    await executor.runExclusive("display:order", async () => {
      if (disposed) return;
      const orderedIds = orderAccounts(state.accounts, state.display.order).map((a) => a.id);
      const nextOrder = moveAccountId(orderedIds, index, delta);
      if (!nextOrder) return;
      const next: AccountDisplaySettings = { ...state.display, order: nextOrder };
      await enqueueDisplayUpdate(next, { kind: "order", order: nextOrder }, "display:order");
    });
  }

  const unsubAccountsChanged = deps.events.onMailAccountsChanged(() => {
    void loadAccounts();
  });
  const unsubOAuthCompleted = deps.events.onOAuthCompleted?.((event) => {
    void handleOAuthCallback(event.state, event.ok);
  });

  return {
    getState: () => state,
    getOrderedAccounts: () => orderAccounts(state.accounts, state.display.order),
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    dispatch,

    loadAccounts,
    loadDisplay,
    onForeground,

    openPicker: () => dispatch({ type: "OPEN_PICKER" }),
    cancelPicker: () => dispatch({ type: "CANCEL_PICKER" }),
    openImap: () => {
      deps.trust.reset();
      dispatch({ type: "OPEN_IMAP" });
    },
    backFromImap: () => {
      deps.trust.reset();
      dispatch({ type: "BACK_FROM_IMAP" });
    },
    changeProtocol: (next) => {
      deps.trust.reset();
      dispatch({ type: "IMAP_CHANGE_PROTOCOL", protocol: next });
    },

    startOAuth,
    reopenOAuth,
    cancelOAuth,
    handleOAuthCallback,

    connectImap,
    reconnectAccount,
    removeAccount,

    setAccountColor,
    setAccountAlias,
    setAccountAiAccess,
    moveAccount,

    flushOfflineQueue: () => displayQueue.flush(),
    dispose() {
      const activeState = state.oauth?.state ?? null;
      disposed = true;
      if (cancelForegroundDebounce) cancelForegroundDebounce();
      unsubAccountsChanged();
      unsubOAuthCompleted?.();
      displayQueue.dispose();
      listeners.clear();
      if (activeState) {
        void safeCancelOAuthState(activeState);
      }
    },
  };
}
