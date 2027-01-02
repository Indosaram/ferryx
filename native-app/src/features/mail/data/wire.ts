// The shapes of the mail engine, which the desktop app names too. Only types: no code of the desktop
// app is part of this one.
import type { AccountResponse as AccountRecord } from "../../../../../ui/src/mail/app/types";

export type * from "../../../../../ui/src/mail/app/types";
export type { GoogleCalendarFreeBusyResponse, SendEmailResult } from "../../../../../ui/src/mail/app/mail_types";
/** One account as the engine keeps it, without its secrets. */
export type Account = AccountRecord;

export type Encryption = AccountRecord["imap_encryption"];

export type Servers = {
  imap_host: string;
  imap_port: number;
  imap_encryption: Encryption;
  smtp_host: string;
  smtp_port: number;
  smtp_encryption: Encryption;
};

/** `manual` with `refused` says that the domain does not want its settings guessed. */
export type Discovery =
  | ({ status: "found"; username: string | null; redirected_to: string | null } & Servers)
  | { status: "manual"; refused: boolean };

export type ExchangeDiscovery =
  | { status: "found"; url: string }
  | { status: "redirect"; url: string | null; email: string | null }
  | { status: "manual"; reason: string };

export type UnreadSummary = { total_unread: number; by_account: { account_id: string; unread: number }[] };

/** End-to-end encrypted sync of mail decisions between the devices of one Ferryx account. */
export type DecisionSync = {
  state: "signedOut" | "notSetUp" | "needsKey" | "on";
  /** Milliseconds since 1970; 0 before the first sync. */
  lastSyncedAt: number;
  error: string | null;
};
