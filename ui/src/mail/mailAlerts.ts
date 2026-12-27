// New-mail alerts of this phone's own accounts (`mobile/src-tauri/src/mail/alerts/settings.rs`),
// and the paired computer that can watch one of them.
import { createContext } from "react";

export type AlertMode = "off" | "all" | "people";
export type AlertPreview = "sender_subject" | "sender_only" | "generic";
export type AlertState = "off" | "immediate" | "computer" | "fast" | "bestEffort" | "unavailable";
export type AlertReason =
  | "permission"
  | "periodic"
  | "alertsSwitchedOff"
  | "notSetUp"
  | "needsSignIn"
  | "unconfigured"
  | "notRegistered"
  | "otherDevice"
  | "downgraded"
  | "gmailDelayed"
  | "computerLost"
  | "computerPending"
  | "fastPending"
  | "loginRejected"
  | "providerRefused"
  | "providerUnconfirmed"
  | "serverRefused"
  | "watchDisabled"
  | "watchUnreachable"
  | "watchMissing";

export interface AccountAlert {
  readonly accountId: string;
  readonly email: string;
  readonly provider: "gmail" | "outlook" | "imap" | "pop3";
  readonly mode: AlertMode;
  readonly preview: AlertPreview;
  readonly state: AlertState;
  readonly reason: AlertReason | null;
  /** Unix seconds. */
  readonly lastChecked: number | null;
  /** `handle` is present while the relay holds the computer's capability. */
  readonly computer: { readonly key: string; readonly label: string; readonly handle: string | null } | null;
  readonly removalPending: boolean;
  /** Present for a password IMAP or POP3 account. */
  readonly fast?: {
    readonly on: boolean;
    /** The code saying why this build cannot offer fast alerts. */
    readonly unavailable: string | null;
    /** Checked about every 5 minutes rather than within 1 to 2. */
    readonly slow: boolean;
    readonly server: string;
    readonly consentVersion: number;
  } | null;
}

export interface AlertOverview {
  /** Null when the system could not be asked. */
  readonly permission: boolean | null;
  readonly platform: "ios" | "android" | "other";
  /** The iPhone notification extension may show nothing (Apple's filtering entitlement). */
  readonly filtering: boolean;
  readonly accounts: readonly AccountAlert[];
  /** The server has not yet removed the record of an account that is no longer here. */
  readonly removedPending?: boolean;
}

export interface AlertChange {
  readonly problem: string | null;
  readonly revokedHandle: string | null;
}

/** Android: whether FCM downgraded a mail signal, and the accounts that depend on those signals. */
export interface AlertDelivery {
  readonly bestEffort: boolean;
  readonly accountIds: readonly string[];
  /** Best effort whatever FCM did; each already says why on its own account. */
  readonly lateAccountIds: readonly string[];
}

export interface HostWatchRequest {
  readonly accountEmail: string;
  readonly phoneAccountId: string;
  readonly mailboxHandle: string;
  readonly relayUrl: string;
  readonly capability: string;
}

export interface MailAlertsApi {
  overview(): Promise<AlertOverview>;
  delivery(): Promise<AlertDelivery>;
  /** The accounts whose watch waits for the user. */
  attention(): Promise<readonly string[]>;
  set(accountId: string, mode: AlertMode, preview: AlertPreview, newMail: string, googleIdToken?: string): Promise<AlertChange>;
  /** Shows the system prompt when it still can; only from a user action. */
  requestPermission(): Promise<void>;
  openSettings(screen: "notifications" | "battery"): Promise<void>;
  /** The separate Outlook consent new-mail alerts need. */
  graphConsent(accountId: string): Promise<void>;
  googleIdToken(nonce: string): Promise<string>;
  hostSelect(accountId: string, googleIdToken?: string): Promise<HostWatchRequest>;
  hostRemove(accountId: string): Promise<void>;
  setComputer(accountId: string, computer: { readonly key: string; readonly label: string } | null): Promise<void>;
  /** `consentVersion` is the one the consent screen showed; required to turn on. */
  setFast(accountId: string, on: boolean, consentVersion?: number): Promise<AlertChange>;
}

/** The mail watcher routes of one paired computer. */
export interface MailAlertWatcher {
  /** Resolves with the refusal code, or null when the computer took the watch. */
  watch(request: HostWatchRequest): Promise<string | null>;
  unwatch(mailboxHandle: string): Promise<void>;
}

export interface AlertComputerSource {
  readonly key: string;
  readonly label: string;
  readonly watcher: MailAlertWatcher;
}

/** The connected paired computer, if it has mail. */
export const AlertComputerContext = createContext<AlertComputerSource | null>(null);
