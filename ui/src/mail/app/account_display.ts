import { useSyncExternalStore } from "react";
import * as api from "./api";

/** How one account shows in the unified mail list: its colour line, a short name, its place. */
export interface AccountDisplay {
  readonly color: string;
  readonly alias?: string;
}

/** The palette accounts take colours from, in order of connection. Readable on light and dark. */
export const ACCOUNT_PALETTE = ["#3b82f6", "#f97316", "#10b981", "#a855f7", "#ef4444", "#eab308", "#06b6d4", "#ec4899"] as const;

const SETTING_KEY = "mail.account_display";

interface Stored {
  readonly order: readonly string[];
  readonly accounts: Readonly<Record<string, AccountDisplay>>;
}

const EMPTY: Stored = { order: [], accounts: {} };
let state: Stored = EMPTY;
let loaded = false;
const listeners = new Set<() => void>();

function publish(next: Stored): void {
  state = next;
  for (const listener of listeners) listener();
}

function parse(raw: string | null): Stored {
  if (!raw) return EMPTY;
  try {
    const value = JSON.parse(raw) as Partial<Stored>;
    return {
      order: Array.isArray(value.order) ? value.order.filter((id): id is string => typeof id === "string") : [],
      accounts: value.accounts && typeof value.accounts === "object" ? value.accounts : {},
    };
  } catch {
    return EMPTY;
  }
}

/** Reads the stored display settings once per window. */
export async function loadAccountDisplay(): Promise<void> {
  if (loaded) return;
  loaded = true;
  try {
    publish(parse(await api.getAppSetting(SETTING_KEY)));
  } catch (error) {
    loaded = false;
    throw error;
  }
}

async function save(next: Stored): Promise<void> {
  const previous = state;
  publish(next);
  try {
    await api.setAppSetting(SETTING_KEY, JSON.stringify(next));
  } catch (error) {
    publish(previous);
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
  loaded = false;
  publish(EMPTY);
}
