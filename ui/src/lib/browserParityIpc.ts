// Typed Tauri IPC & local fallback bridge for Maho Browser Aside-parity surfaces:
//   - Adblock (global toggle, per-site exceptions, blocked domain breakdown)
//   - Ephemeral Sub-Profiles (multi-account isolation with TTL and notes)
//   - Context Awareness (local page index toggle and history search; never indexes private tabs)
//   - Routines (Hub cron bridge via `cmd_hub_cron` with local fallback when Hub is parked)
//   - Channels (Hub Slack/Telegram/Discord bridge; never exposes or stores tokens)
//
// IPC errors are always inspected via structured `{ code, message, details }` /
// `extractBrowserErrorCode` — never by matching message prose with regexes.

import { invoke, isTauri } from "@tauri-apps/api/core";

import { createBrowser, extractBrowserErrorCode, noteBrowserSession } from "./browserTauri";
import type { BrowserState } from "./types";
import {
  BROWSER_ADBLOCK_FALLBACK_STORAGE_KEY,
  BROWSER_CHANNELS_ROUTING_STORAGE_KEY,
  BROWSER_CONTEXT_AWARENESS_FALLBACK_STORAGE_KEY,
  BROWSER_ROUTINES_FALLBACK_STORAGE_KEY,
  BROWSER_SUB_PROFILES_FALLBACK_STORAGE_KEY,
} from "./storageKeys";
import { normalizeSnapshot } from "./supervisorModel";
import { safeRandomUUID } from "./uuid";

/** Canonical Tauri command names invoked by this module (for coordinator Rust wiring & tests). */
export const BROWSER_PARITY_COMMANDS = {
  adblockStatus: "cmd_browser_adblock_status",
  adblockSetEnabled: "cmd_browser_adblock_set_enabled",
  adblockSetSiteException: "cmd_browser_adblock_set_site_exception",
  subProfilesList: "cmd_browser_sub_profiles_list",
  subProfilesCreate: "cmd_browser_sub_profiles_create",
  subProfilesUpdateNote: "cmd_browser_sub_profiles_update_note",
  subProfilesRemove: "cmd_browser_sub_profiles_remove",
  subProfileOpenTab: "cmd_browser_open_sub_profile_tab",
  contextAwarenessStatus: "cmd_browser_context_awareness_status",
  contextAwarenessSetEnabled: "cmd_browser_context_awareness_set_enabled",
  contextAwarenessSearch: "cmd_browser_context_awareness_search",
  hubCron: "cmd_hub_cron",
  channelsList: "cmd_browser_channels_list",
  channelSetRouting: "cmd_browser_channel_set_routing",
  supervisorSnapshot: "cmd_supervisor_snapshot",
} as const;

export type BrowserParityIpcError = {
  code: string;
  message: string;
  details?: Record<string, unknown> | null;
};

/** Structured codes indicating a backend command or parked Hub is unavailable (safe for local fallback). */
const FALLBACK_UNAVAILABLE_CODES = new Set<string>([
  "UNKNOWN_COMMAND",
  "UNSUPPORTED",
  "UNSUPPORTED_CAPABILITY",
  "HUB_UNAVAILABLE",
  "HUB_STOPPED",
  "HUB_PARKED",
  "SUPERVISOR_NOT_HOSTED",
  "HOST_UNAVAILABLE",
  "DAEMON_UNAVAILABLE",
  "NOT_AVAILABLE",
]);

export function makeParityError(
  code: string,
  message: string,
  details: Record<string, unknown> | null = null,
): BrowserParityIpcError {
  return { code, message, details };
}

export function extractParityError(error: unknown, fallbackMessage = "Browser operation failed."): BrowserParityIpcError {
  const code = extractBrowserErrorCode(error);
  if (error && typeof error === "object") {
    const raw = error as { message?: unknown; details?: unknown };
    const message = typeof raw.message === "string" && raw.message.trim() ? raw.message.trim() : fallbackMessage;
    const details = raw.details && typeof raw.details === "object" && !Array.isArray(raw.details)
      ? (raw.details as Record<string, unknown>)
      : null;
    return { code, message, details };
  }
  return { code, message: fallbackMessage, details: null };
}

export function isParityFallbackUnavailableError(error: unknown): boolean {
  const code = extractBrowserErrorCode(error);
  if (FALLBACK_UNAVAILABLE_CODES.has(code)) return true;
  return code.startsWith("Command ") && code.endsWith(" not found");
}

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function readJsonStorage<T>(key: string, fallback: T): T {
  const storage = defaultStorage();
  if (!storage) return fallback;
  try {
    const raw = storage.getItem(key);
    if (!raw) return fallback;
    return JSON.parse(raw) as T;
  } catch {
    return fallback;
  }
}

function writeJsonStorage(key: string, value: unknown): void {
  const storage = defaultStorage();
  if (!storage) return;
  try {
    storage.setItem(key, JSON.stringify(value));
  } catch {
    // Ignore quota or disabled storage errors in fallback mode.
  }
}

function normalizeHost(raw: string): string {
  const trimmed = raw.trim().toLowerCase();
  if (!trimmed) return "";
  try {
    if (trimmed.includes("://")) {
      return new URL(trimmed).hostname.toLowerCase();
    }
    return new URL(`https://${trimmed}`).hostname.toLowerCase();
  } catch {
    return trimmed.replace(/^www\./, "").split("/")[0] ?? "";
  }
}

function encodeCronSegment(segment: string): string {
  return encodeURIComponent(segment).replace(/%3A/gi, ":");
}

// ============================================================================
// Adblock
// ============================================================================

export type BrowserAdblockBlockedDomain = {
  domain: string;
  count: number;
};

export type BrowserAdblockStatus = {
  enabled: boolean;
  browserId: string | null;
  host: string | null;
  siteAllowed: boolean;
  blockedCount: number;
  totalBlockedCount: number;
  blockedDomains: BrowserAdblockBlockedDomain[];
  allowedSites: string[];
};

type FallbackAdblockState = {
  enabled: boolean;
  allowedSites: string[];
  blockedDomains: BrowserAdblockBlockedDomain[];
  totalBlockedCount: number;
};

const DEFAULT_FALLBACK_ADBLOCK: FallbackAdblockState = {
  enabled: true,
  allowedSites: [],
  blockedDomains: [],
  totalBlockedCount: 0,
};

function readFallbackAdblock(): FallbackAdblockState {
  const stored = readJsonStorage<Partial<FallbackAdblockState>>(
    BROWSER_ADBLOCK_FALLBACK_STORAGE_KEY,
    DEFAULT_FALLBACK_ADBLOCK,
  );
  return {
    enabled: typeof stored.enabled === "boolean" ? stored.enabled : true,
    allowedSites: Array.isArray(stored.allowedSites)
      ? stored.allowedSites.filter((entry): entry is string => typeof entry === "string" && entry.trim().length > 0)
      : [],
    blockedDomains: Array.isArray(stored.blockedDomains)
      ? stored.blockedDomains.filter(
          (entry): entry is BrowserAdblockBlockedDomain =>
            Boolean(entry) && typeof entry.domain === "string" && typeof entry.count === "number",
        )
      : [],
    totalBlockedCount: typeof stored.totalBlockedCount === "number" && Number.isFinite(stored.totalBlockedCount)
      ? Math.max(0, Math.round(stored.totalBlockedCount))
      : 0,
  };
}

function toAdblockStatus(
  state: FallbackAdblockState,
  browserId: string | null,
  host: string | null,
): BrowserAdblockStatus {
  const normalizedHost = host ? normalizeHost(host) : null;
  const siteAllowed = Boolean(normalizedHost && state.allowedSites.includes(normalizedHost));
  const blockedCount = state.blockedDomains.reduce((sum, item) => sum + item.count, 0);
  return {
    enabled: state.enabled,
    browserId,
    host: normalizedHost,
    siteAllowed,
    blockedCount,
    totalBlockedCount: Math.max(state.totalBlockedCount, blockedCount),
    blockedDomains: state.blockedDomains,
    allowedSites: state.allowedSites,
  };
}

function normalizeAdblockStatus(raw: unknown, browserId: string | null): BrowserAdblockStatus {
  const obj = raw && typeof raw === "object" ? (raw as Record<string, unknown>) : {};
  const blockedDomains = Array.isArray(obj.blockedDomains)
    ? obj.blockedDomains
        .map((item) => {
          if (!item || typeof item !== "object") return null;
          const entry = item as { domain?: unknown; count?: unknown };
          if (typeof entry.domain !== "string" || !entry.domain.trim()) return null;
          const count = typeof entry.count === "number" && Number.isFinite(entry.count) ? Math.max(0, Math.round(entry.count)) : 0;
          return { domain: entry.domain.trim(), count };
        })
        .filter((entry): entry is BrowserAdblockBlockedDomain => entry !== null)
    : [];
  const allowedSites = Array.isArray(obj.allowedSites)
    ? obj.allowedSites.filter((entry): entry is string => typeof entry === "string" && entry.trim().length > 0)
    : [];
  const blockedCount = typeof obj.blockedCount === "number" && Number.isFinite(obj.blockedCount)
    ? Math.max(0, Math.round(obj.blockedCount))
    : blockedDomains.reduce((sum, entry) => sum + entry.count, 0);
  const totalBlockedCount = typeof obj.totalBlockedCount === "number" && Number.isFinite(obj.totalBlockedCount)
    ? Math.max(blockedCount, Math.round(obj.totalBlockedCount))
    : blockedCount;
  const host = typeof obj.host === "string" && obj.host.trim() ? normalizeHost(obj.host) : null;
  const siteAllowed = typeof obj.siteAllowed === "boolean"
    ? obj.siteAllowed
    : Boolean(host && allowedSites.includes(host));
  return {
    enabled: typeof obj.enabled === "boolean" ? obj.enabled : true,
    browserId: typeof obj.browserId === "string" ? obj.browserId : browserId,
    host,
    siteAllowed,
    blockedCount,
    totalBlockedCount,
    blockedDomains,
    allowedSites,
  };
}

export async function getBrowserAdblockStatus(
  browserId: string | null = null,
): Promise<BrowserAdblockStatus> {
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.adblockStatus, {
        browserId: browserId ?? null,
      });
      return normalizeAdblockStatus(reply, browserId);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not load Adblock status.");
      }
    }
  }
  return toAdblockStatus(readFallbackAdblock(), browserId, null);
}

export async function setBrowserAdblockEnabled(
  enabled: boolean,
  browserId: string | null = null,
): Promise<BrowserAdblockStatus> {
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.adblockSetEnabled, {
        enabled,
        browserId: browserId ?? null,
      });
      return normalizeAdblockStatus(reply, browserId);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not update Adblock state.");
      }
    }
  }
  const current = readFallbackAdblock();
  const next: FallbackAdblockState = { ...current, enabled };
  writeJsonStorage(BROWSER_ADBLOCK_FALLBACK_STORAGE_KEY, next);
  return toAdblockStatus(next, browserId, null);
}

export async function setBrowserAdblockSiteException(
  host: string,
  allowed: boolean,
  browserId: string | null = null,
): Promise<BrowserAdblockStatus> {
  const normalized = normalizeHost(host);
  if (!normalized) {
    throw makeParityError("INVALID_ARGUMENT", "A valid site host is required for an Adblock exception.");
  }
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.adblockSetSiteException, {
        host: normalized,
        allowed,
        browserId: browserId ?? null,
      });
      return normalizeAdblockStatus(reply, browserId);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not update the site Adblock exception.");
      }
    }
  }
  const current = readFallbackAdblock();
  const set = new Set(current.allowedSites);
  if (allowed) set.add(normalized);
  else set.delete(normalized);
  const next: FallbackAdblockState = { ...current, allowedSites: [...set].sort() };
  writeJsonStorage(BROWSER_ADBLOCK_FALLBACK_STORAGE_KEY, next);
  return toAdblockStatus(next, browserId, normalized);
}

// ============================================================================
// Sub-Profiles (Ephemeral Multi-Account Isolation)
// ============================================================================

export type BrowserSubProfile = {
  /** Deterministic CEF partition token (`subprofile:<parent>:<slug>`). */
  id: string;
  profileId: string;
  name: string;
  note: string | null;
  createdAtMs: number;
  expiresAtMs: number;
  ttlRemainingMs: number;
  activeTabCount: number;
};

const DEFAULT_SUB_PROFILE_TTL_MS = 2 * 60 * 60 * 1000;

function sanitizeSubProfileSlug(raw: string): string {
  return raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48) || "session";
}

function makeSubProfileId(profileId: string, name: string): string {
  return `subprofile:${sanitizeSubProfileSlug(profileId)}:${sanitizeSubProfileSlug(name)}`;
}

function normalizeSubProfile(raw: unknown, fallbackProfileId: string): BrowserSubProfile | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const name = typeof obj.name === "string" ? obj.name.trim() : "";
  if (!name) return null;
  const now = Date.now();
  const profileId = typeof obj.profileId === "string" && obj.profileId.trim()
    ? obj.profileId.trim()
    : fallbackProfileId;
  const id = typeof obj.id === "string" && obj.id.trim()
    ? obj.id.trim()
    : makeSubProfileId(profileId, name);
  const createdAtMs = typeof obj.createdAtMs === "number" && Number.isFinite(obj.createdAtMs) ? obj.createdAtMs : now;
  const expiresAtMs = typeof obj.expiresAtMs === "number" && Number.isFinite(obj.expiresAtMs)
    ? obj.expiresAtMs
    : createdAtMs + DEFAULT_SUB_PROFILE_TTL_MS;
  const ttlRemainingMs = typeof obj.ttlRemainingMs === "number" && Number.isFinite(obj.ttlRemainingMs)
    ? Math.max(0, obj.ttlRemainingMs)
    : Math.max(0, expiresAtMs - now);
  const activeTabCount = typeof obj.activeTabCount === "number" && Number.isFinite(obj.activeTabCount)
    ? Math.max(0, Math.round(obj.activeTabCount))
    : 0;
  return {
    id,
    profileId,
    name,
    note: typeof obj.note === "string" && obj.note.trim() ? obj.note.trim() : null,
    createdAtMs,
    expiresAtMs,
    ttlRemainingMs,
    activeTabCount,
  };
}

function readFallbackSubProfiles(): BrowserSubProfile[] {
  const now = Date.now();
  const raw = readJsonStorage<unknown[]>(BROWSER_SUB_PROFILES_FALLBACK_STORAGE_KEY, []);
  if (!Array.isArray(raw)) return [];
  return raw
    .map((entry) => normalizeSubProfile(entry, "default"))
    .filter((entry): entry is BrowserSubProfile => entry !== null && entry.expiresAtMs > now)
    .map((entry) => ({ ...entry, ttlRemainingMs: Math.max(0, entry.expiresAtMs - now) }));
}

function writeFallbackSubProfiles(items: readonly BrowserSubProfile[]): void {
  writeJsonStorage(BROWSER_SUB_PROFILES_FALLBACK_STORAGE_KEY, items);
}

export async function listBrowserSubProfiles(profileId = "default"): Promise<BrowserSubProfile[]> {
  const normalizedProfile = profileId.trim() || "default";
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.subProfilesList, {
        profileId: normalizedProfile,
      });
      if (!Array.isArray(reply)) return [];
      return reply
        .map((entry) => normalizeSubProfile(entry, normalizedProfile))
        .filter((entry): entry is BrowserSubProfile => entry !== null);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not list sub-profiles.");
      }
    }
  }
  return readFallbackSubProfiles().filter((item) => item.profileId === normalizedProfile);
}

export async function createBrowserSubProfile(
  profileId: string,
  name: string,
  note?: string,
): Promise<BrowserSubProfile> {
  const normalizedProfile = profileId.trim() || "default";
  if (normalizedProfile.toLowerCase() === "private") {
    throw makeParityError(
      "INVALID_ARGUMENT",
      "Ephemeral sub-profiles are not supported under the private profile.",
    );
  }
  const cleanedName = name.trim();
  if (!cleanedName) {
    throw makeParityError("INVALID_ARGUMENT", "Sub-profile name cannot be empty.");
  }
  const cleanedNote = note?.trim() ? note.trim() : null;
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.subProfilesCreate, {
        profileId: normalizedProfile,
        name: cleanedName,
        note: cleanedNote,
      });
      const parsed = normalizeSubProfile(reply, normalizedProfile);
      if (parsed) return parsed;
      throw makeParityError("PARSE_ERROR", "Backend returned an invalid sub-profile record.");
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not create sub-profile.");
      }
    }
  }
  const items = readFallbackSubProfiles();
  if (items.some((item) => item.profileId === normalizedProfile && item.name.toLowerCase() === cleanedName.toLowerCase())) {
    throw makeParityError("ALREADY_EXISTS", `Sub-profile "${cleanedName}" already exists.`);
  }
  const now = Date.now();
  const created: BrowserSubProfile = {
    id: makeSubProfileId(normalizedProfile, cleanedName),
    profileId: normalizedProfile,
    name: cleanedName,
    note: cleanedNote,
    createdAtMs: now,
    expiresAtMs: now + DEFAULT_SUB_PROFILE_TTL_MS,
    ttlRemainingMs: DEFAULT_SUB_PROFILE_TTL_MS,
    activeTabCount: 0,
  };
  writeFallbackSubProfiles([...items, created]);
  return created;
}

export async function updateBrowserSubProfileNote(
  profileId: string,
  name: string,
  note: string,
): Promise<BrowserSubProfile> {
  const normalizedProfile = profileId.trim() || "default";
  const cleanedName = name.trim();
  if (!cleanedName) {
    throw makeParityError("INVALID_ARGUMENT", "Sub-profile name is required.");
  }
  const cleanedNote = note.trim() || null;
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.subProfilesUpdateNote, {
        profileId: normalizedProfile,
        name: cleanedName,
        note: cleanedNote,
      });
      const parsed = normalizeSubProfile(reply, normalizedProfile);
      if (parsed) return parsed;
      throw makeParityError("PARSE_ERROR", "Backend returned an invalid sub-profile record.");
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not update sub-profile note.");
      }
    }
  }
  const items = readFallbackSubProfiles();
  const index = items.findIndex((item) => item.profileId === normalizedProfile && item.name === cleanedName);
  if (index < 0) {
    throw makeParityError("NOT_FOUND", `Sub-profile "${cleanedName}" was not found.`);
  }
  const updated: BrowserSubProfile = { ...items[index]!, note: cleanedNote };
  const next = [...items];
  next[index] = updated;
  writeFallbackSubProfiles(next);
  return updated;
}

export async function removeBrowserSubProfile(profileId: string, name: string): Promise<void> {
  const normalizedProfile = profileId.trim() || "default";
  const cleanedName = name.trim();
  if (!cleanedName) {
    throw makeParityError("INVALID_ARGUMENT", "Sub-profile name is required.");
  }
  if (isTauri()) {
    try {
      await invoke<void>(BROWSER_PARITY_COMMANDS.subProfilesRemove, {
        profileId: normalizedProfile,
        name: cleanedName,
      });
      return;
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not remove sub-profile.");
      }
    }
  }
  const items = readFallbackSubProfiles();
  writeFallbackSubProfiles(
    items.filter((item) => !(item.profileId === normalizedProfile && item.name === cleanedName)),
  );
}

export async function openBrowserSubProfileTab(
  profileId: string,
  subProfileName: string,
  url: string,
  options?: { browserId?: string; visible?: boolean },
): Promise<BrowserState> {
  const normalizedProfile = profileId.trim() || "default";
  if (normalizedProfile.toLowerCase() === "private") {
    throw makeParityError(
      "INVALID_ARGUMENT",
      "Ephemeral sub-profiles are not supported under the private profile.",
    );
  }
  const cleanedSubProfile = subProfileName.trim();
  const cleanedUrl = url.trim();
  if (!cleanedSubProfile) {
    throw makeParityError("INVALID_ARGUMENT", "Sub-profile name is required.");
  }
  if (!cleanedUrl) {
    throw makeParityError("INVALID_ARGUMENT", "A valid URL is required.");
  }
  if (isTauri()) {
    try {
      const state = await invoke<BrowserState>(BROWSER_PARITY_COMMANDS.subProfileOpenTab, {
        profileId: normalizedProfile,
        subProfileName: cleanedSubProfile,
        url: cleanedUrl,
        browserId: options?.browserId ?? null,
        visible: options?.visible ?? false,
      });
      if (state) noteBrowserSession(state);
      return state;
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not open tab in sub-profile.");
      }
    }
  }
  return createBrowser({
    ...(options?.browserId ? { browserId: options.browserId } : {}),
    url: cleanedUrl,
    profile: normalizedProfile,
    visible: options?.visible ?? false,
  });
}

// ============================================================================
// Context Awareness
// ============================================================================

export type BrowserContextAwarenessStatus = {
  enabled: boolean;
  indexedPages: number;
  lastIndexedAtMs: number | null;
  excludesPrivateTabs: true;
};

export type BrowserContextHistoryHit = {
  id: string;
  url: string;
  title: string;
  snippet: string;
  visitedAtMs: number;
  score: number;
};

type FallbackContextAwarenessState = {
  enabled: boolean;
  entries: BrowserContextHistoryHit[];
  lastIndexedAtMs: number | null;
};

function readFallbackContextAwareness(): FallbackContextAwarenessState {
  const stored = readJsonStorage<Partial<FallbackContextAwarenessState>>(
    BROWSER_CONTEXT_AWARENESS_FALLBACK_STORAGE_KEY,
    { enabled: false, entries: [], lastIndexedAtMs: null },
  );
  return {
    enabled: stored.enabled === true,
    entries: Array.isArray(stored.entries) ? stored.entries : [],
    lastIndexedAtMs: typeof stored.lastIndexedAtMs === "number" ? stored.lastIndexedAtMs : null,
  };
}

function normalizeContextAwarenessStatus(raw: unknown): BrowserContextAwarenessStatus {
  const obj = raw && typeof raw === "object" ? (raw as Record<string, unknown>) : {};
  return {
    enabled: obj.enabled === true,
    indexedPages: typeof obj.indexedPages === "number" && Number.isFinite(obj.indexedPages)
      ? Math.max(0, Math.round(obj.indexedPages))
      : 0,
    lastIndexedAtMs: typeof obj.lastIndexedAtMs === "number" && Number.isFinite(obj.lastIndexedAtMs)
      ? obj.lastIndexedAtMs
      : null,
    excludesPrivateTabs: true,
  };
}

function normalizeContextHit(raw: unknown): BrowserContextHistoryHit | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const url = typeof obj.url === "string" ? obj.url.trim() : "";
  if (!url) return null;
  const title = typeof obj.title === "string" && obj.title.trim() ? obj.title.trim() : url;
  return {
    id: typeof obj.id === "string" && obj.id.trim() ? obj.id.trim() : url,
    url,
    title,
    snippet: typeof obj.snippet === "string" ? obj.snippet : "",
    visitedAtMs: typeof obj.visitedAtMs === "number" && Number.isFinite(obj.visitedAtMs) ? obj.visitedAtMs : 0,
    score: typeof obj.score === "number" && Number.isFinite(obj.score) ? obj.score : 0,
  };
}

export async function getBrowserContextAwarenessStatus(): Promise<BrowserContextAwarenessStatus> {
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.contextAwarenessStatus);
      return normalizeContextAwarenessStatus(reply);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not load context awareness status.");
      }
    }
  }
  const fallback = readFallbackContextAwareness();
  return {
    enabled: fallback.enabled,
    indexedPages: fallback.entries.length,
    lastIndexedAtMs: fallback.lastIndexedAtMs,
    excludesPrivateTabs: true,
  };
}

export async function setBrowserContextAwarenessEnabled(
  enabled: boolean,
): Promise<BrowserContextAwarenessStatus> {
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.contextAwarenessSetEnabled, {
        enabled,
      });
      return normalizeContextAwarenessStatus(reply);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not update context awareness setting.");
      }
    }
  }
  const current = readFallbackContextAwareness();
  const next: FallbackContextAwarenessState = { ...current, enabled };
  writeJsonStorage(BROWSER_CONTEXT_AWARENESS_FALLBACK_STORAGE_KEY, next);
  return {
    enabled: next.enabled,
    indexedPages: next.entries.length,
    lastIndexedAtMs: next.lastIndexedAtMs,
    excludesPrivateTabs: true,
  };
}

export async function searchBrowserContextHistory(
  query: string,
  limit = 20,
): Promise<BrowserContextHistoryHit[]> {
  const cleaned = query.trim();
  const clampedLimit = Math.max(1, Math.min(100, Math.round(limit)));
  if (!cleaned) return [];
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.contextAwarenessSearch, {
        query: cleaned,
        limit: clampedLimit,
      });
      if (!Array.isArray(reply)) return [];
      return reply
        .map(normalizeContextHit)
        .filter((entry): entry is BrowserContextHistoryHit => entry !== null)
        .slice(0, clampedLimit);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not search browser context history.");
      }
    }
  }
  const fallback = readFallbackContextAwareness();
  if (!fallback.enabled) return [];
  const terms = cleaned.toLowerCase().split(/\s+/).filter(Boolean);
  return fallback.entries
    .filter((entry) => {
      const haystack = `${entry.title} ${entry.url} ${entry.snippet}`.toLowerCase();
      return terms.every((term) => haystack.includes(term));
    })
    .slice(0, clampedLimit);
}

// ============================================================================
// Routines (Hub Cron Bridge + Local Fallback)
// ============================================================================

export type BrowserRoutineLastRunStatus = "idle" | "running" | "succeeded" | "failed";

export type BrowserRoutine = {
  id: string;
  name: string;
  schedule: string;
  prompt: string;
  profileId: string;
  paused: boolean;
  lastRunStatus: BrowserRoutineLastRunStatus;
  lastRunAt: string | null;
  nextRunAt: string | null;
  lastError: string | null;
  source: "hub" | "local";
};

export type CreateBrowserRoutineInput = {
  name: string;
  schedule: string;
  prompt: string;
  profileId?: string;
};

const BROWSER_ROUTINE_ID_PREFIX = "browser-routine:";
const BROWSER_ROUTINE_CATEGORY = "browser-routine";

type HubCronIpcReply = {
  status: number;
  value: unknown;
};

type RawHubCronJob = {
  id?: unknown;
  expression?: unknown;
  enabled?: unknown;
  next_run_at?: unknown;
  error?: unknown;
  payload?: Record<string, unknown> | null;
};

function normalizeRoutineStatus(raw: unknown, errorText: string | null): BrowserRoutineLastRunStatus {
  if (typeof raw === "string") {
    const lower = raw.trim().toLowerCase();
    if (lower === "running" || lower === "in_progress") return "running";
    if (lower === "succeeded" || lower === "success" || lower === "ok" || lower === "completed") return "succeeded";
    if (lower === "failed" || lower === "error") return "failed";
  }
  return errorText ? "failed" : "idle";
}

function isBrowserRoutineCronJob(job: RawHubCronJob): boolean {
  const id = typeof job.id === "string" ? job.id : "";
  if (id.startsWith(BROWSER_ROUTINE_ID_PREFIX)) return true;
  const payload = job.payload;
  if (!payload || typeof payload !== "object") return false;
  return payload.kind === "browser_routine" || payload.preset_category === BROWSER_ROUTINE_CATEGORY;
}

function hubCronJobToRoutine(job: RawHubCronJob): BrowserRoutine | null {
  const id = typeof job.id === "string" && job.id.trim() ? job.id.trim() : "";
  const expression = typeof job.expression === "string" ? job.expression.trim() : "";
  if (!id || !expression) return null;
  const payload = job.payload && typeof job.payload === "object" ? job.payload : {};
  const name = typeof payload.name === "string" && payload.name.trim()
    ? payload.name.trim()
    : typeof payload.preset_name === "string" && payload.preset_name.trim()
      ? payload.preset_name.trim()
      : id.replace(/^browser-routine:/, "");
  const prompt = typeof payload.prompt === "string" ? payload.prompt : "";
  const profileId = typeof payload.profile_id === "string" && payload.profile_id.trim()
    ? payload.profile_id.trim()
    : "default";
  const lastError = typeof job.error === "string" && job.error.trim()
    ? job.error.trim()
    : typeof payload.last_error === "string" && payload.last_error.trim()
      ? payload.last_error.trim()
      : null;
  return {
    id,
    name,
    schedule: expression,
    prompt,
    profileId,
    paused: job.enabled === false,
    lastRunStatus: normalizeRoutineStatus(payload.last_status, lastError),
    lastRunAt: typeof payload.last_run_at === "string" && payload.last_run_at.trim() ? payload.last_run_at : null,
    nextRunAt: typeof job.next_run_at === "string" && job.next_run_at.trim() ? job.next_run_at : null,
    lastError,
    source: "hub",
  };
}

function isHubCronUnavailableStatus(status: number): boolean {
  return status === 502 || status === 503 || status === 504;
}

async function invokeHubCron(
  method: "GET" | "POST" | "PUT" | "DELETE",
  path: string,
  body?: unknown,
): Promise<HubCronIpcReply> {
  const payload = body === undefined ? { method, path } : { method, path, body };
  const reply = await invoke<HubCronIpcReply>(BROWSER_PARITY_COMMANDS.hubCron, payload);
  if (!reply || typeof reply.status !== "number") {
    throw makeParityError("PARSE_ERROR", "Invalid response from Hub cron service.");
  }
  return reply;
}

function readFallbackRoutines(): BrowserRoutine[] {
  const stored = readJsonStorage<unknown[]>(BROWSER_ROUTINES_FALLBACK_STORAGE_KEY, []);
  if (!Array.isArray(stored)) return [];
  return stored
    .filter((entry): entry is BrowserRoutine => {
      if (!entry || typeof entry !== "object") return false;
      const item = entry as Partial<BrowserRoutine>;
      return typeof item.id === "string" && typeof item.name === "string" && typeof item.schedule === "string";
    })
    .map((entry) => ({
      ...entry,
      source: "local",
    }));
}

function writeFallbackRoutines(routines: readonly BrowserRoutine[]): void {
  writeJsonStorage(BROWSER_ROUTINES_FALLBACK_STORAGE_KEY, routines);
}

export async function listBrowserRoutines(): Promise<BrowserRoutine[]> {
  if (isTauri()) {
    try {
      const reply = await invokeHubCron("GET", "/api/cron/jobs");
      if (reply.status >= 200 && reply.status < 300) {
        const value = reply.value && typeof reply.value === "object"
          ? (reply.value as { jobs?: unknown[]; items?: unknown[] })
          : {};
        const rawJobs = Array.isArray(value.jobs) ? value.jobs : Array.isArray(value.items) ? value.items : [];
        return rawJobs
          .filter((item): item is RawHubCronJob => Boolean(item) && typeof item === "object")
          .filter(isBrowserRoutineCronJob)
          .map(hubCronJobToRoutine)
          .filter((item): item is BrowserRoutine => item !== null);
      }
      if (!isHubCronUnavailableStatus(reply.status)) {
        const rawVal = reply.value && typeof reply.value === "object"
          ? (reply.value as { code?: unknown; message?: unknown; error?: unknown })
          : null;
        throw makeParityError(
          typeof rawVal?.code === "string" && rawVal.code ? rawVal.code : "HUB_CRON_ERROR",
          typeof rawVal?.message === "string"
            ? rawVal.message
            : typeof rawVal?.error === "string"
              ? rawVal.error
              : `Hub cron returned status ${reply.status}.`,
          { status: reply.status },
        );
      }
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not load browser routines.");
      }
    }
  }
  return readFallbackRoutines();
}

export async function createBrowserRoutine(input: CreateBrowserRoutineInput): Promise<BrowserRoutine> {
  const name = input.name.trim();
  const schedule = input.schedule.trim();
  const prompt = input.prompt.trim();
  const profileId = input.profileId?.trim() || "default";
  if (!name) {
    throw makeParityError("INVALID_ARGUMENT", "Routine name is required.");
  }
  if (!schedule) {
    throw makeParityError("INVALID_ARGUMENT", "Routine schedule is required.");
  }
  if (!prompt) {
    throw makeParityError("INVALID_ARGUMENT", "Routine prompt is required.");
  }

  const slug = name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 24) || "task";
  const id = `${BROWSER_ROUTINE_ID_PREFIX}${slug}-${safeRandomUUID().slice(0, 8)}`;

  if (isTauri()) {
    try {
      const reply = await invokeHubCron("POST", "/api/cron/jobs", {
        id,
        expression: schedule,
        enabled: true,
        payload: {
          kind: "browser_routine",
          preset_category: BROWSER_ROUTINE_CATEGORY,
          preset_name: name,
          name,
          prompt,
          profile_id: profileId,
        },
      });
      if (reply.status >= 200 && reply.status < 300) {
        const parsed = hubCronJobToRoutine(reply.value as RawHubCronJob);
        if (parsed) return parsed;
        return {
          id,
          name,
          schedule,
          prompt,
          profileId,
          paused: false,
          lastRunStatus: "idle",
          lastRunAt: null,
          nextRunAt: null,
          lastError: null,
          source: "hub",
        };
      }
      if (!isHubCronUnavailableStatus(reply.status)) {
        const rawVal = reply.value && typeof reply.value === "object"
          ? (reply.value as { code?: unknown; message?: unknown; error?: unknown })
          : null;
        throw makeParityError(
          typeof rawVal?.code === "string" && rawVal.code ? rawVal.code : "HUB_CRON_ERROR",
          typeof rawVal?.message === "string"
            ? rawVal.message
            : typeof rawVal?.error === "string"
              ? rawVal.error
              : `Could not create routine (status ${reply.status}).`,
          { status: reply.status },
        );
      }
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not create browser routine.");
      }
    }
  }

  const created: BrowserRoutine = {
    id,
    name,
    schedule,
    prompt,
    profileId,
    paused: false,
    lastRunStatus: "idle",
    lastRunAt: null,
    nextRunAt: null,
    lastError: null,
    source: "local",
  };
  writeFallbackRoutines([created, ...readFallbackRoutines()]);
  return created;
}

export async function toggleBrowserRoutine(id: string, paused: boolean): Promise<BrowserRoutine> {
  const cleanedId = id.trim();
  if (!cleanedId) {
    throw makeParityError("INVALID_ARGUMENT", "Routine ID is required.");
  }
  if (isTauri()) {
    try {
      const action = paused ? "pause" : "resume";
      const reply = await invokeHubCron("POST", `/api/cron/jobs/${encodeCronSegment(cleanedId)}/${action}`);
      if (reply.status >= 200 && reply.status < 300) {
        const parsed = hubCronJobToRoutine(reply.value as RawHubCronJob);
        if (parsed) return parsed;
      } else if (!isHubCronUnavailableStatus(reply.status)) {
        const rawVal = reply.value && typeof reply.value === "object"
          ? (reply.value as { code?: unknown; message?: unknown; error?: unknown })
          : null;
        throw makeParityError(
          typeof rawVal?.code === "string" && rawVal.code ? rawVal.code : "HUB_CRON_ERROR",
          typeof rawVal?.message === "string"
            ? rawVal.message
            : typeof rawVal?.error === "string"
              ? rawVal.error
              : `Could not update routine (status ${reply.status}).`,
          { status: reply.status },
        );
      }
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not update routine state.");
      }
    }
  }
  const list = readFallbackRoutines();
  const index = list.findIndex((item) => item.id === cleanedId);
  if (index < 0) {
    throw makeParityError("NOT_FOUND", "Routine was not found.");
  }
  const updated: BrowserRoutine = { ...list[index]!, paused };
  const next = [...list];
  next[index] = updated;
  writeFallbackRoutines(next);
  return updated;
}

export async function deleteBrowserRoutine(id: string): Promise<void> {
  const cleanedId = id.trim();
  if (!cleanedId) {
    throw makeParityError("INVALID_ARGUMENT", "Routine ID is required.");
  }
  if (isTauri()) {
    try {
      const reply = await invokeHubCron("DELETE", `/api/cron/jobs/${encodeCronSegment(cleanedId)}`);
      if (reply.status >= 200 && reply.status < 300) {
        return;
      }
      if (!isHubCronUnavailableStatus(reply.status)) {
        const rawVal = reply.value && typeof reply.value === "object"
          ? (reply.value as { code?: unknown; message?: unknown; error?: unknown })
          : null;
        throw makeParityError(
          typeof rawVal?.code === "string" && rawVal.code ? rawVal.code : "HUB_CRON_ERROR",
          typeof rawVal?.message === "string"
            ? rawVal.message
            : typeof rawVal?.error === "string"
              ? rawVal.error
              : `Could not delete routine (status ${reply.status}).`,
          { status: reply.status },
        );
      }
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not delete browser routine.");
      }
    }
  }
  const remaining = readFallbackRoutines().filter((item) => item.id !== cleanedId);
  writeFallbackRoutines(remaining);
}

// ============================================================================
// Channels (Hub Chat Bridge: Slack, Telegram, Discord — NEVER exposes tokens)
// ============================================================================

export type BrowserChannelProvider = "slack" | "telegram" | "discord";
export type BrowserChannelStatus = "online" | "disconnected" | "attention";

export type BrowserChannel = {
  id: string;
  provider: BrowserChannelProvider;
  name: string;
  status: BrowserChannelStatus;
  statusDetail: string | null;
  workspaceLabel: string | null;
  projectLabel: string | null;
  browserRoutingEnabled: boolean;
};

const CHANNEL_PROVIDERS: readonly { id: BrowserChannelProvider; label: string }[] = [
  { id: "slack", label: "Slack" },
  { id: "telegram", label: "Telegram" },
  { id: "discord", label: "Discord" },
];

function isBrowserChannelProvider(value: unknown): value is BrowserChannelProvider {
  return value === "slack" || value === "telegram" || value === "discord";
}

function readChannelRoutingMap(): Record<string, boolean> {
  const raw = readJsonStorage<Record<string, unknown>>(BROWSER_CHANNELS_ROUTING_STORAGE_KEY, {});
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
  const result: Record<string, boolean> = {};
  for (const [key, value] of Object.entries(raw)) {
    if (typeof value === "boolean") result[key] = value;
  }
  return result;
}

function writeChannelRoutingMap(map: Record<string, boolean>): void {
  writeJsonStorage(BROWSER_CHANNELS_ROUTING_STORAGE_KEY, map);
}

/** Explicit field allowlist guarantees bot tokens / secrets can never pass through to the UI. */
function normalizeChannelRecord(raw: unknown, routingMap: Record<string, boolean>): BrowserChannel | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const provider = isBrowserChannelProvider(obj.provider) ? obj.provider : null;
  if (!provider) return null;
  const id = typeof obj.id === "string" && obj.id.trim() ? obj.id.trim() : `hub:${provider}`;
  const defaultLabel = CHANNEL_PROVIDERS.find((item) => item.id === provider)?.label ?? provider;
  const name = typeof obj.name === "string" && obj.name.trim() ? obj.name.trim() : defaultLabel;
  const status: BrowserChannelStatus =
    obj.status === "online" || obj.status === "disconnected" || obj.status === "attention"
      ? obj.status
      : "disconnected";
  const statusDetail = typeof obj.statusDetail === "string" && obj.statusDetail.trim() ? obj.statusDetail.trim() : null;
  const workspaceLabel = typeof obj.workspaceLabel === "string" && obj.workspaceLabel.trim()
    ? obj.workspaceLabel.trim()
    : null;
  const projectLabel = typeof obj.projectLabel === "string" && obj.projectLabel.trim()
    ? obj.projectLabel.trim()
    : null;
  const browserRoutingEnabled = typeof obj.browserRoutingEnabled === "boolean"
    ? obj.browserRoutingEnabled
    : Boolean(routingMap[id]);
  return {
    id,
    provider,
    name,
    status,
    statusDetail,
    workspaceLabel,
    projectLabel,
    browserRoutingEnabled,
  };
}

function readRawProviderChannelState(
  rawSnapshot: unknown,
  provider: BrowserChannelProvider,
): Record<string, unknown> | null {
  if (!rawSnapshot || typeof rawSnapshot !== "object") return null;
  const hub = (rawSnapshot as Record<string, unknown>).hub;
  if (!hub || typeof hub !== "object") return null;
  const hubObj = hub as Record<string, unknown>;
  const direct = hubObj[provider];
  if (direct && typeof direct === "object" && !Array.isArray(direct)) {
    return direct as Record<string, unknown>;
  }
  const channels = hubObj.channels;
  if (channels && typeof channels === "object" && !Array.isArray(channels)) {
    const nested = (channels as Record<string, unknown>)[provider];
    if (nested && typeof nested === "object" && !Array.isArray(nested)) {
      return nested as Record<string, unknown>;
    }
  }
  return null;
}

function channelsFromSupervisorSnapshot(
  rawSnapshot: unknown,
  routingMap: Record<string, boolean>,
): BrowserChannel[] {
  const snapshot = normalizeSnapshot(rawSnapshot);
  const hubRunning = snapshot.hub.available && snapshot.hub.running;
  const firstProject = snapshot.supervisor?.projects?.[0]?.name ?? null;
  const hubProblems = snapshot.hub.chatProblems ?? [];

  return CHANNEL_PROVIDERS.map(({ id: provider, label }): BrowserChannel => {
    const channelId = `hub:${provider}`;
    if (provider === "telegram") {
      const tg = snapshot.hub.telegram;
      if (tg) {
        const hasIssue = Boolean(tg.conflict || tg.lastError || !tg.owner);
        const status: BrowserChannelStatus = tg.running && !hasIssue
          ? "online"
          : hasIssue
            ? "attention"
            : "disconnected";
        const statusDetail = tg.conflict
          ? tg.conflict
          : !tg.owner
            ? "Owner ID not set"
            : tg.lastError
              ? tg.lastError
              : tg.polling
                ? "Connected via Hub"
                : "Configured";
        return {
          id: channelId,
          provider,
          name: label,
          status,
          statusDetail,
          workspaceLabel: snapshot.hub.holderLabel ?? "Local Hub",
          projectLabel: firstProject,
          browserRoutingEnabled: Boolean(routingMap[channelId]),
        };
      }
    }

    // `hub.messengers` lists compile-time built-in adapters only; never treat an unconfigured
    // Slack/Discord adapter as online unless Hub reports explicit configured/running state.
    const problem = hubProblems.find((entry) => entry.code.toLowerCase().includes(provider));
    const channelState = readRawProviderChannelState(rawSnapshot, provider);
    if (channelState) {
      const configured = channelState.configured === true;
      const running = channelState.running === true || channelState.connected === true;
      const conflict = typeof channelState.conflict === "string" && channelState.conflict.trim()
        ? channelState.conflict.trim()
        : null;
      const lastError = typeof channelState.lastError === "string" && channelState.lastError.trim()
        ? channelState.lastError.trim()
        : typeof channelState.error === "string" && channelState.error.trim()
          ? channelState.error.trim()
          : null;
      const issue = conflict ?? lastError ?? problem?.message ?? null;
      const status: BrowserChannelStatus = !configured
        ? "disconnected"
        : issue
          ? "attention"
          : running && hubRunning
            ? "online"
            : "disconnected";
      const statusDetail = !configured
        ? "Not configured"
        : issue
          ? issue
          : running && hubRunning
            ? "Connected via Hub"
            : "Configured";
      const activeContext = configured && (status === "online" || status === "attention");
      return {
        id: channelId,
        provider,
        name: label,
        status,
        statusDetail,
        workspaceLabel: activeContext ? (snapshot.hub.holderLabel ?? "Local Hub") : null,
        projectLabel: activeContext ? firstProject : null,
        browserRoutingEnabled: Boolean(routingMap[channelId]),
      };
    }

    const status: BrowserChannelStatus = problem ? "attention" : "disconnected";
    const statusDetail = problem ? problem.message : "Not configured";
    return {
      id: channelId,
      provider,
      name: label,
      status,
      statusDetail,
      workspaceLabel: null,
      projectLabel: null,
      browserRoutingEnabled: Boolean(routingMap[channelId]),
    };
  });
}

function defaultDisconnectedChannels(routingMap: Record<string, boolean>): BrowserChannel[] {
  return CHANNEL_PROVIDERS.map(({ id: provider, label }) => {
    const channelId = `hub:${provider}`;
    return {
      id: channelId,
      provider,
      name: label,
      status: "disconnected",
      statusDetail: "Connect in Settings",
      workspaceLabel: null,
      projectLabel: null,
      browserRoutingEnabled: Boolean(routingMap[channelId]),
    };
  });
}

export async function listBrowserChannels(): Promise<BrowserChannel[]> {
  const routingMap = readChannelRoutingMap();
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.channelsList);
      if (Array.isArray(reply)) {
        return reply
          .map((item) => normalizeChannelRecord(item, routingMap))
          .filter((item): item is BrowserChannel => item !== null);
      }
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not load connected channels.");
      }
    }

    try {
      const snapshot = await invoke<unknown>(BROWSER_PARITY_COMMANDS.supervisorSnapshot);
      return channelsFromSupervisorSnapshot(snapshot, routingMap);
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not inspect Hub channel status.");
      }
    }
  }
  return defaultDisconnectedChannels(routingMap);
}

export async function toggleBrowserChannel(id: string, enabled: boolean): Promise<BrowserChannel> {
  const cleanedId = id.trim();
  if (!cleanedId) {
    throw makeParityError("INVALID_ARGUMENT", "Channel ID is required.");
  }
  const routingMap = readChannelRoutingMap();
  if (isTauri()) {
    try {
      const reply = await invoke<unknown>(BROWSER_PARITY_COMMANDS.channelSetRouting, {
        channelId: cleanedId,
        enabled,
      });
      const parsed = normalizeChannelRecord(reply, { ...routingMap, [cleanedId]: enabled });
      if (parsed) {
        writeChannelRoutingMap({ ...routingMap, [cleanedId]: parsed.browserRoutingEnabled });
        return parsed;
      }
    } catch (error) {
      if (!isParityFallbackUnavailableError(error)) {
        throw extractParityError(error, "Could not update channel routing.");
      }
    }
  }

  const nextMap = { ...routingMap, [cleanedId]: enabled };
  writeChannelRoutingMap(nextMap);
  const channels = await listBrowserChannels();
  const matched = channels.find((item) => item.id === cleanedId);
  if (matched) {
    return { ...matched, browserRoutingEnabled: enabled };
  }
  const providerMatch = CHANNEL_PROVIDERS.find((item) => cleanedId.includes(item.id));
  return {
    id: cleanedId,
    provider: providerMatch?.id ?? "slack",
    name: providerMatch?.label ?? cleanedId,
    status: "disconnected",
    statusDetail: null,
    workspaceLabel: null,
    projectLabel: null,
    browserRoutingEnabled: enabled,
  };
}
