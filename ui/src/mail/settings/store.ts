// The settings handler the Mail panes call (`store.getHandler().mailListAccounts()` ...), served by
// the same daemon-owned mail backend as the mail client. Maho's settings page handler made these
// calls on the mail service; each one here is that call through `callMail`.

import { callMail, onMailEvent } from "../app/mojo_client";
import { MailCallError, type MailErrorInfo } from "../app/mail_errors";
import { reconnectMailAccount } from "../app/reconnect";
import {
  MailBehaviorUpdateStatus,
  MailNotificationPermission,
  type MailBehaviorSnapshot,
  type MailBehaviorUpdateResult,
  type SettingValue,
} from "./models";

type Result = { ok: boolean; resultJson: string; error?: MailErrorInfo };

async function okOnly(method: string, args: unknown[]): Promise<{ ok: boolean }> {
  return { ok: (await callMail(method, args)).ok };
}

/** The structured error of a failed call; the panes pick a translated message by its code. */
async function okOrError(method: string, args: unknown[]): Promise<{ ok: boolean; error: MailErrorInfo | null; resultJson: string }> {
  const result = await callMail(method, args);
  return { ok: result.ok, error: result.ok ? null : result.error ?? null, resultJson: result.ok ? result.resultJson : "" };
}

function permission(): MailNotificationPermission {
  if (typeof Notification === "undefined") return MailNotificationPermission.kUnsupported;
  switch (Notification.permission) {
    case "granted":
      return MailNotificationPermission.kGranted;
    case "denied":
      return MailNotificationPermission.kDenied;
    default:
      return MailNotificationPermission.kNotDetermined;
  }
}

function snapshotFrom(stored: unknown): MailBehaviorSnapshot {
  const record = stored && typeof stored === "object" ? (stored as Record<string, unknown>) : {};
  const revision = typeof record.revision === "number" ? record.revision : 0;
  return {
    version: typeof record.version === "number" ? record.version : 1,
    revision: BigInt(revision),
    valueJson: JSON.stringify(record),
    notificationPermission: permission(),
  };
}

/** `GetAppSetting` answers the JSON encoding of an `Option<String>`. */
function decodeAppSetting(resultJson: string): string | null {
  try {
    const value = JSON.parse(resultJson) as unknown;
    return typeof value === "string" ? value : null;
  } catch {
    return null;
  }
}

const CALENDAR_PREF_KEYS = {
  hide_weekends: "calendar.hide_weekends",
  week_start: "calendar.week_start",
  working_hours_start: "calendar.working_hours_start",
  working_hours_end: "calendar.working_hours_end",
  default_reminder_minutes: "calendar.default_reminder_minutes",
} as const;

/** Each calendar pref as Maho's settings handler served it: typed, with its default. */
function calendarPrefs(rows: Partial<Record<keyof typeof CALENDAR_PREF_KEYS, string>>) {
  const int = (raw: string | undefined, fallback: number) => {
    const value = raw === undefined ? Number.NaN : Number.parseInt(raw, 10);
    return Number.isFinite(value) ? value : fallback;
  };
  return {
    hide_weekends: (rows.hide_weekends ?? "false") === "true",
    week_start: int(rows.week_start, 0),
    working_hours_start: rows.working_hours_start ?? "09:00",
    working_hours_end: rows.working_hours_end ?? "18:00",
    default_reminder_minutes: int(rows.default_reminder_minutes, 10),
  };
}

function upsert(create: string, update: string) {
  return async (requestJson: string) => {
    let id: unknown;
    try {
      id = (JSON.parse(requestJson) as { id?: unknown }).id;
    } catch {
      return { ok: false, error: null, resultJson: "" };
    }
    return typeof id === "string" && id
      ? okOrError(update, update === "UpdateSignature" ? [id, requestJson] : [requestJson])
      : okOrError(create, [requestJson]);
  };
}

export const mailSettingsHandler = {
  mailListAccounts: (): Promise<Result> => callMail("ListAccounts", []),
  mailAddAccount: (requestJson: string): Promise<Result> => callMail("AddAccount", [requestJson]),
  mailDeleteAccount: (accountId: string): Promise<Result> => callMail("DeleteAccount", [accountId]),
  mailReconnectAccount: async (accountId: string): Promise<Result> => {
    try {
      await reconnectMailAccount(accountId);
      return { ok: true, resultJson: "null" };
    } catch (error) {
      if (error instanceof MailCallError) return { ok: false, resultJson: error.message, error };
      throw error;
    }
  },
  mailTestConnection: (paramsJson: string): Promise<Result> => callMail("TestConnection", [paramsJson]),
  mailProbeServerCertificate: (paramsJson: string): Promise<Result> => callMail("ProbeServerCertificate", [paramsJson]),
  /** Starts the loopback OAuth flow; the transport opens the consent page in the system browser. */
  mailBeginOAuth: async (provider: string): Promise<Result> => {
    const { handler } = await import("../app/mojo_client");
    const started = await handler.beginOAuth(provider, "");
    return started.ok
      ? { ok: true, resultJson: JSON.stringify({ state: started.state }) }
      : { ok: false, resultJson: started.errorJson, error: started.error };
  },
  mailOAuthCancel: (state: string) => okOnly("OAuthCancel", [state]),

  mailListSignatures: (accountId: string | null): Promise<Result> => callMail("ListSignatures", [accountId ?? ""]),
  mailUpsertSignature: upsert("CreateSignature", "UpdateSignature"),
  mailDeleteSignature: (id: string) => okOnly("DeleteSignature", [id]),

  mailListRules: (accountId: string): Promise<Result> => callMail("ListMailRules", [accountId]),
  mailUpsertRule: upsert("CreateMailRule", "UpdateMailRule"),
  mailDeleteRule: (id: string) => okOnly("DeleteMailRule", [id]),
  mailReorderRules: (accountId: string, ruleIdsJson: string) => okOnly("ReorderMailRules", [accountId, ruleIdsJson]),

  mailGetCalendarPrefs: async (): Promise<Result> => {
    const entries = Object.entries(CALENDAR_PREF_KEYS) as [keyof typeof CALENDAR_PREF_KEYS, string][];
    const reads = await Promise.all(
      entries.map(async ([field, key]) => {
        const read = await callMail("GetAppSetting", [key]);
        const value = read.ok ? decodeAppSetting(read.resultJson) : null;
        return [field, value] as const;
      }),
    );
    const rows: Partial<Record<keyof typeof CALENDAR_PREF_KEYS, string>> = {};
    for (const [field, value] of reads) {
      if (value !== null) rows[field] = value;
    }
    return { ok: true, resultJson: JSON.stringify(calendarPrefs(rows)) };
  },
  mailSetCalendarPrefs: async (prefsJson: string): Promise<{ ok: boolean }> => {
    let prefs: Record<string, unknown>;
    try {
      prefs = JSON.parse(prefsJson) as Record<string, unknown>;
    } catch {
      return { ok: false };
    }
    const writes: Array<Promise<Result>> = [];
    for (const [field, key] of Object.entries(CALENDAR_PREF_KEYS)) {
      const value = prefs[field];
      if (value === undefined) continue;
      writes.push(callMail("SetAppSetting", [key, String(value)]));
    }
    const results = await Promise.all(writes);
    return { ok: results.every((written) => written.ok) };
  },
  mailListAccountCalendars: (accountId: string): Promise<Result> => callMail("ListAccountCalendars", [accountId]),
  mailSetCalendarVisibility: (calendarRowId: string, visible: boolean) =>
    okOnly("SetCalendarVisibility", [calendarRowId, visible]),

  mailGetBehaviorPrefs: async (): Promise<{ ok: boolean; snapshot: MailBehaviorSnapshot }> => {
    const read = await callMail("GetAppSetting", ["mail_behavior_prefs"]);
    const stored = read.ok ? decodeAppSetting(read.resultJson) : null;
    let parsed: unknown = {};
    try {
      parsed = stored ? JSON.parse(stored) : {};
    } catch {
      return { ok: false, snapshot: snapshotFrom({}) };
    }
    return { ok: read.ok, snapshot: snapshotFrom(parsed) };
  },
  /** Answers `{ result }`, the shape of Maho's settings mojom binding. */
  mailSetBehaviorPref: async (expectedRevision: bigint, key: string, value: string): Promise<{ result: MailBehaviorUpdateResult }> => {
    const write = await callMail("UpdateBehaviorSetting", [expectedRevision, key, value]);
    if (!write.ok) return { result: { status: MailBehaviorUpdateStatus.kRejected, snapshot: snapshotFrom({}) } };
    const result = write;
    const parsed = JSON.parse(result.resultJson) as { status?: string; snapshot?: unknown };
    const status =
      parsed.status === "applied"
        ? MailBehaviorUpdateStatus.kApplied
        : parsed.status === "conflict"
          ? MailBehaviorUpdateStatus.kConflict
          : MailBehaviorUpdateStatus.kInvalid;
    const snapshot = snapshotFrom(parsed.snapshot);
    notifySection("behavior");
    return { result: { status, snapshot } };
  },
  mailRequestNotificationPermission: async (): Promise<{ permission: MailNotificationPermission }> => {
    if (typeof Notification !== "undefined" && Notification.permission === "default") {
      await Notification.requestPermission();
    }
    return { permission: permission() };
  },

  mailGeneratePgpKey: (accountId: string, email: string, passphrase: string) =>
    okOrError("GeneratePgpKey", [
      JSON.stringify({ account_id: accountId, email, name: email, key_type: "rsa2048", ...(passphrase ? { passphrase } : {}) }),
    ]),
  mailImportPgpKey: (accountId: string, keyBlock: string, passphrase: string | null) =>
    okOrError("ImportPgpKey", [JSON.stringify({ account_id: accountId, key_data: keyBlock, ...(passphrase ? { passphrase } : {}) })]),
  mailListPgpKeys: (accountId: string): Promise<Result> => callMail("ListPgpKeys", [accountId]),
  mailDeletePgpKey: (keyId: string) => okOnly("DeletePgpKey", [keyId]),
  mailImportSmimeIdentity: (accountId: string, p12DataBase64: string, passphrase: string) =>
    okOrError("ImportSmimeIdentity", [JSON.stringify({ account_id: accountId, p12_data: p12DataBase64, password: passphrase })]),
  mailListSmimeIdentities: (accountId: string): Promise<Result> => callMail("ListSmimeIdentities", [accountId]),
  mailDeleteSmimeIdentity: (id: string) => okOnly("DeleteSmimeIdentity", [id]),
};

export type MailSettingsHandler = typeof mailSettingsHandler;

/** App-level Mail switches the overview pane reads (`mail.enabled`, `ai.mail_read_allowed`). */
const SETTING_KEYS = ["mail.enabled", "ai.mail_read_allowed"] as const;

type Listenable = { addListener(listener: () => void): number };

export interface MahoSettingsStore {
  getHandler(): MailSettingsHandler;
  getCallbackRouter(): {
    onMailAccountsChanged: Listenable;
    onMailBehaviorChanged: Listenable;
    onMailCalendarChanged: Listenable;
    onMailRulesChanged: Listenable;
    onMailSecurityChanged: Listenable;
    onMailSignaturesChanged: Listenable;
    removeListener(id: number): void;
  };
  commitSettingValue(key: string, value: string): Promise<boolean>;
  readSettings(): Promise<SettingValue[]>;
}

let nextId = 1;
const unsubscribers = new Map<number, () => void>();

type Section = "behavior" | "calendar" | "rules" | "security" | "signatures";
const sectionListeners = new Map<Section, Set<() => void>>();

/** Tells every open settings pane of `section` that its data changed (another window wrote it). */
function notifySection(section: Section): void {
  for (const listener of sectionListeners.get(section) ?? []) listener();
}

function sectionEvent(section: Section): Listenable {
  return {
    addListener(listener: () => void) {
      const id = nextId++;
      const listeners = sectionListeners.get(section) ?? new Set();
      listeners.add(listener);
      sectionListeners.set(section, listeners);
      unsubscribers.set(id, () => listeners.delete(listener));
      return id;
    },
  };
}

export const mailSettingsStore: MahoSettingsStore = {
  getHandler: () => mailSettingsHandler,
  getCallbackRouter: () => ({
    onMailAccountsChanged: {
      addListener(listener: () => void) {
        const id = nextId++;
        unsubscribers.set(id, onMailEvent((event) => {
          if (event.kind === "accountsChanged") listener();
        }));
        return id;
      },
    },
    onMailBehaviorChanged: sectionEvent("behavior"),
    onMailCalendarChanged: sectionEvent("calendar"),
    onMailRulesChanged: sectionEvent("rules"),
    onMailSecurityChanged: sectionEvent("security"),
    onMailSignaturesChanged: sectionEvent("signatures"),
    removeListener(id: number) {
      unsubscribers.get(id)?.();
      unsubscribers.delete(id);
    },
  }),
  async commitSettingValue(key: string, value: string) {
    return (await callMail("SetAppSetting", [key, value])).ok;
  },
  async readSettings() {
    return Promise.all(
      SETTING_KEYS.map(async (key): Promise<SettingValue> => {
        const read = await callMail("GetAppSetting", [key]);
        const value = read.ok ? decodeAppSetting(read.resultJson) : null;
        // Mail is on in Ferryx unless the owner turned it off.
        return { key, value: value ?? (key === "mail.enabled" ? "true" : "false") };
      }),
    );
  },
};
