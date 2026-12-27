import { useSyncExternalStore } from "react";
import * as api from "./api";
import { getMailTransport, type MailTransport } from "../shellTransport";

/** How one account shows in the unified mail list: its colour, a short name, its place. */
export interface AccountDisplay {
  readonly color: string;
  readonly alias?: string;
}

/** The palette accounts take colours from, in order of connection. Readable on light and dark. */
export const ACCOUNT_PALETTE = ["#3b82f6", "#f97316", "#10b981", "#a855f7", "#ef4444", "#eab308", "#06b6d4", "#ec4899"] as const;

/** What each palette colour is called where it is chosen. */
export const ACCOUNT_COLOR_NAMES: Readonly<Record<string, string>> = {
  "#3b82f6": "Blue", "#f97316": "Orange", "#10b981": "Green", "#a855f7": "Purple",
  "#ef4444": "Red", "#eab308": "Yellow", "#06b6d4": "Cyan", "#ec4899": "Pink",
};

/** Black or white, whichever reads on `color` (WCAG relative luminance). */
export function inkOn(color: string): "#000000" | "#ffffff" {
  const channel = (offset: number) => {
    const value = parseInt(color.slice(offset, offset + 2), 16) / 255;
    return value <= 0.03928 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
  };
  const luminance = 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5);
  return luminance > 0.179 ? "#000000" : "#ffffff";
}

const SETTING_KEY = "mail.account_display";
/** Read by the mail backend (`ferryx_mail::read::AI_EXCLUDED_KEY`): accounts the assistant never reads. */
const AI_EXCLUDED_KEY = "mail.ai_excluded_accounts";

interface Stored {
  readonly order: readonly string[];
  readonly accounts: Readonly<Record<string, AccountDisplay>>;
  readonly aiExcluded: readonly string[];
}

const EMPTY: Stored = { order: [], accounts: {}, aiExcluded: [] };
let state: Stored = EMPTY;
/** The source these settings were read from; another source has its own store. */
let loadedFrom: MailTransport | null = null;
/** Counts loads: an answer to an older one belongs to a source that is no longer shown. */
let loadSequence = 0;
const listeners = new Set<() => void>();

function publish(next: Stored): void {
  state = next;
  for (const listener of listeners) listener();
}

function idList(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((id): id is string => typeof id === "string") : [];
}

function parseJson(raw: string | null): unknown {
  if (!raw) return null;
  try {
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

function parse(raw: string | null, aiExcludedRaw: string | null): Stored {
  const value = (parseJson(raw) ?? {}) as Partial<Stored>;
  return {
    order: idList(value.order),
    accounts: value.accounts && typeof value.accounts === "object" ? value.accounts : {},
    aiExcluded: idList(parseJson(aiExcludedRaw)),
  };
}

/** Reads the stored display settings once per mail source. */
export async function loadAccountDisplay(): Promise<void> {
  const source = getMailTransport();
  if (loadedFrom === source) return;
  if (loadedFrom !== null) publish(EMPTY);
  loadedFrom = source;
  const sequence = ++loadSequence;
  try {
    const [raw, aiExcluded] = await Promise.all([api.getAppSetting(SETTING_KEY), api.getAppSetting(AI_EXCLUDED_KEY)]);
    if (sequence === loadSequence) publish(parse(raw, aiExcluded));
  } catch (error) {
    if (sequence === loadSequence) loadedFrom = null;
    throw error;
  }
}

async function save(next: Stored): Promise<void> {
  const previous = state;
  const sequence = loadSequence;
  publish(next);
  try {
    if (next.aiExcluded !== previous.aiExcluded) {
      await api.setAppSetting(AI_EXCLUDED_KEY, JSON.stringify(next.aiExcluded));
    } else {
      await api.setAppSetting(SETTING_KEY, JSON.stringify({ order: next.order, accounts: next.accounts }));
    }
  } catch (error) {
    if (sequence === loadSequence) publish(previous);
    throw error;
  }
}

/** The colour and name an account shows with. Unset colours follow the account's position. */
export function displayFor(accountId: string, accountIds: readonly string[], stored: Stored = state): AccountDisplay {
  const own = stored.accounts[accountId];
  const index = Math.max(0, orderAccounts(accountIds, stored).indexOf(accountId));
  return { color: own?.color ?? ACCOUNT_PALETTE[index % ACCOUNT_PALETTE.length], ...(own?.alias ? { alias: own.alias } : {}) };
}

/** `accountIds` in the owner's order; accounts not ordered yet keep their connection order after. */
export function orderAccounts(accountIds: readonly string[], stored: Stored = state): string[] {
  const known = stored.order.filter((id) => accountIds.includes(id));
  return [...known, ...accountIds.filter((id) => !known.includes(id))];
}

export function setAccountColor(accountId: string, color: string): Promise<void> {
  return save({ ...state, accounts: { ...state.accounts, [accountId]: { ...state.accounts[accountId], color } } });
}

export function setAccountAlias(accountId: string, alias: string): Promise<void> {
  const trimmed = alias.trim();
  const current = { ...state.accounts[accountId] } as { color?: string; alias?: string };
  if (trimmed) current.alias = trimmed;
  else delete current.alias;
  return save({ ...state, accounts: { ...state.accounts, [accountId]: current as AccountDisplay } });
}

/** Keeps the account's mail away from the assistant (hub inbox, briefs, agents), or opens it again. */
export function setAccountAiAccess(accountId: string, allowed: boolean): Promise<void> {
  const rest = state.aiExcluded.filter((id) => id !== accountId);
  return save({ ...state, aiExcluded: allowed ? rest : [...rest, accountId] });
}

export function setAccountOrder(accountIds: readonly string[]): Promise<void> {
  return save({ ...state, order: [...accountIds] });
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The stored display settings; re-renders when they change. */
export function useAccountDisplay(): Stored {
  return useSyncExternalStore(subscribe, () => state, () => EMPTY);
}

/** Test hook: forget what this window loaded. */
export function resetAccountDisplayForTests(): void {
  loadedFrom = null;
  publish(EMPTY);
}
