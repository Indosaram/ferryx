import {
  isPrivateBrowserProfileId,
  readLegacyBrowserProfilesFromStorage,
  type BrowserProfile,
} from "./browserSettings";
import {
  BROWSER_STORE_PRE_SYNC_STORAGE_KEY,
  BROWSER_STORE_STORAGE_KEY,
} from "./storageKeys";
import type { BrowserRegistryRefusal } from "../state/browserStore";

/** Daemon event emitted after every committed `registry.sqlite` revision change. */
export const BROWSER_REGISTRY_CHANGED_EVENT = "browserRegistryChanged";
export const DAEMON_UPGRADE_REQUIRED_CODE = "DAEMON_UPGRADE_REQUIRED";

export const DEFAULT_REGISTRY_PROFILE_ID = "default";
export const DEFAULT_REGISTRY_PROFILE_NAME = "Default";
export const PRIVATE_REGISTRY_PROFILE_ID = "private";
export const DEFAULT_REGISTRY_SPACE_ID = "space-default";
export const DEFAULT_REGISTRY_SPACE_NAME = "Personal";
export const DEFAULT_REGISTRY_SPACE_COLOR = "#6C8CFF";

export type BrowserRegistryTabSection = "favorite" | "pinned" | "today";
export type InstanceOwner = "desktop" | "headless";
export type InstanceState = "asleep" | "live";
export type AppSeenState = "none" | "old" | "aware";

export type HlcStamp = {
  wallMs: number;
  counter: number;
  deviceId: string;
};

export type BrowserRegistryPageState = {
  scrollX: number;
  scrollY: number;
  zoom: number;
  forUrl: string;
  [extra: string]: unknown;
};

export type TabInstance = {
  tabId: string;
  browserId: string;
  owner: InstanceOwner;
  state: InstanceState;
  isAgentTab?: boolean;
  profileId?: string;
  url?: string;
  title?: string;
  updatedAt: number;
};

export type ProjectedProfile = {
  profileId: string;
  name: string;
  color?: string;
  icon?: string;
  rank: string;
  createdAt: number;
};

export type ProjectedSpace = {
  spaceId: string;
  name: string;
  color: string;
  icon?: string;
  profileId: string;
  rank: string;
  createdAt: number;
};

export type ProjectedFolder = {
  folderId: string;
  spaceId: string;
  name: string;
  parentId?: string;
  rank: string;
  createdAt: number;
};

export type ProjectedTab = {
  tabId: string;
  spaceId: string;
  profileId: string;
  section: BrowserRegistryTabSection;
  folderId?: string;
  rank: string;
  url: string;
  title: string;
  faviconUrl?: string;
  engineHint?: string;
  originMachineId: string;
  originWorkspaceKey?: string;
  createdAt: number;
  pageState?: BrowserRegistryPageState;
  placementStamp: HlcStamp;
  contentStamp: HlcStamp;
};

export type ProjectedBrowserView = {
  profiles: ProjectedProfile[];
  spaces: ProjectedSpace[];
  folders: ProjectedFolder[];
  tabs: ProjectedTab[];
};

export type RawSharedProfileRecord = {
  profileId: string;
  name: string;
  color?: string;
  icon?: string;
  rank: string;
  createdAt: number;
  updatedStamp: HlcStamp;
  deletedStamp?: HlcStamp | null;
  [extra: string]: unknown;
};

export type RawSharedSpaceRecord = {
  spaceId: string;
  name: string;
  color: string;
  icon?: string;
  profileId: string;
  rank: string;
  createdAt: number;
  updatedStamp: HlcStamp;
  deletedStamp?: HlcStamp | null;
  [extra: string]: unknown;
};

export type RawSharedFolderRecord = {
  folderId: string;
  spaceId: string;
  name: string;
  parentId?: string | null;
  rank: string;
  createdAt: number;
  updatedStamp: HlcStamp;
  deletedStamp?: HlcStamp | null;
  [extra: string]: unknown;
};

export type RawSharedTabRecord = {
  tabId: string;
  spaceId: string;
  profileId: string;
  section: BrowserRegistryTabSection;
  folderId?: string | null;
  rank: string;
  url: string;
  title: string;
  faviconUrl?: string | null;
  engineHint?: string | null;
  originMachineId: string;
  originWorkspaceKey?: string | null;
  createdAt: number;
  placementStamp: HlcStamp;
  contentStamp: HlcStamp;
  closedStamp?: HlcStamp | null;
  pageState?: BrowserRegistryPageState | null;
  [extra: string]: unknown;
};

export type RawSharedBrowserState = {
  profiles: Record<string, RawSharedProfileRecord>;
  spaces: Record<string, RawSharedSpaceRecord>;
  folders: Record<string, RawSharedFolderRecord>;
  tabs: Record<string, RawSharedTabRecord>;
};

export type ImportProfileInput = {
  profileId: string;
  name: string;
  color?: string;
  icon?: string;
  rank?: string;
};

export type ImportSpaceInput = {
  spaceId: string;
  name: string;
  color: string;
  icon?: string;
  profileId?: string;
  rank?: string;
};

export type ImportFolderInput = {
  folderId: string;
  spaceId: string;
  name: string;
  parentId?: string;
  rank?: string;
};

export type ImportTabInput = {
  tabId?: string;
  spaceId?: string;
  profileId?: string;
  section?: BrowserRegistryTabSection;
  folderId?: string;
  rank?: string;
  url: string;
  title: string;
  faviconUrl?: string;
  engineHint?: string;
  originMachineId?: string;
  originWorkspaceKey?: string;
  pageState?: BrowserRegistryPageState;
  isPrivate?: boolean;
};

export type BrowserRegistryOp =
  | {
      op: "openTab";
      tabId?: string;
      spaceId?: string;
      profileId?: string;
      section?: BrowserRegistryTabSection;
      folderId?: string;
      rank?: string;
      url: string;
      title?: string;
      faviconUrl?: string;
      engineHint?: string;
      originMachineId?: string;
      originWorkspaceKey?: string;
      pageState?: BrowserRegistryPageState;
      isPrivate?: boolean;
    }
  | {
      op: "moveTab";
      tabId: string;
      spaceId?: string;
      profileId?: string;
      section?: BrowserRegistryTabSection;
      folderId?: string | null;
      rank?: string;
    }
  | {
      op: "navigateTab";
      tabId: string;
      url: string;
      title?: string;
      faviconUrl?: string | null;
      pageState?: BrowserRegistryPageState | null;
      engineHint?: string | null;
    }
  | {
      op: "updateTabPageState";
      tabId: string;
      pageState?: BrowserRegistryPageState | null;
    }
  | { op: "closeTab"; tabId: string }
  | {
      op: "createSpace";
      spaceId?: string;
      name: string;
      color?: string;
      icon?: string;
      profileId?: string;
      rank?: string;
    }
  | {
      op: "renameSpace";
      spaceId: string;
      name?: string;
      color?: string;
      icon?: string | null;
      profileId?: string;
      rank?: string;
    }
  | { op: "deleteSpace"; spaceId: string }
  | {
      op: "createFolder";
      folderId?: string;
      spaceId: string;
      name: string;
      parentId?: string;
      rank?: string;
    }
  | {
      op: "renameFolder";
      folderId: string;
      name?: string;
      spaceId?: string;
      parentId?: string | null;
      rank?: string;
    }
  | { op: "deleteFolder"; folderId: string }
  | {
      op: "createProfile";
      profileId?: string;
      name: string;
      color?: string;
      icon?: string;
      rank?: string;
    }
  | {
      op: "renameProfile";
      profileId: string;
      name?: string;
      color?: string | null;
      icon?: string | null;
      rank?: string;
    }
  | { op: "deleteProfile"; profileId: string }
  | {
      op: "upsertInstance";
      tabId: string;
      browserId: string;
      owner: InstanceOwner;
      state: InstanceState;
      isAgentTab?: boolean;
      profileId?: string;
      url?: string;
      title?: string;
    }
  | { op: "removeInstance"; tabId: string }
  | {
      op: "keepAgentTab";
      tabId: string;
      newTabId?: string;
      spaceId?: string;
      profileId?: string;
      section?: BrowserRegistryTabSection;
      folderId?: string;
      rank?: string;
      originMachineId?: string;
      originWorkspaceKey?: string;
    }
  | { op: "setProfileDir"; profileId: string; dirId: string }
  | { op: "setAppSeen"; state: AppSeenState }
  | {
      op: "importSnapshot";
      importKey: string;
      profiles: ImportProfileInput[];
      spaces: ImportSpaceInput[];
      folders: ImportFolderInput[];
      tabs: ImportTabInput[];
      profileDirs: Record<string, string>;
      appSeen?: AppSeenState;
    };

export type BrowserRegistrySnapshot = {
  revision: number;
  unchanged?: boolean;
  projected?: ProjectedBrowserView | null;
  rawState?: RawSharedBrowserState | null;
  instances?: TabInstance[];
  agentTabs?: TabInstance[];
  profileDirs?: Record<string, string>;
  appSeen?: AppSeenState;
};

export type BrowserRegistryApplyResult = {
  revision: number;
  rebased: boolean;
  appliedCount: number;
  createdIds?: string[];
  snapshot: BrowserRegistrySnapshot;
};

export type BrowserRegistryChangedEvent = {
  revision: number;
  resync?: boolean;
};

// ---- Base-62 fractional indexing (exact mirror of crates/ferryx-browser/.../rank.rs) ----

const RANK_ALPHABET = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const RANK_BASE = RANK_ALPHABET.length;
const RANK_MID_DIGIT = Math.floor(RANK_BASE / 2); // 31 -> 'V'
const RANK_MID_CHAR = RANK_ALPHABET[RANK_MID_DIGIT];
const MAX_RANK_LEN = 1024;

function rankDigitOf(code: number): number {
  if (code >= 48 && code <= 57) return code - 48;
  if (code >= 65 && code <= 90) return 10 + (code - 65);
  if (code >= 97 && code <= 122) return 36 + (code - 97);
  return -1;
}

export function isValidRank(rank: string): boolean {
  if (!rank || rank.length > MAX_RANK_LEN) return false;
  if (rank.charCodeAt(rank.length - 1) === 48) return false;
  for (let i = 0; i < rank.length; i += 1) {
    if (rankDigitOf(rank.charCodeAt(i)) < 0) return false;
  }
  return true;
}

export function rankInitial(): string {
  return RANK_MID_CHAR;
}

export function rankBefore(rank: string): string {
  if (!isValidRank(rank)) return rankInitial();
  let k = 0;
  while (k < rank.length && rank[k] === "0") k += 1;
  const digit = rankDigitOf(rank.charCodeAt(k));
  const prefix = rank.slice(0, k);
  if (digit > 1) return `${prefix}${RANK_ALPHABET[digit - 1]}`;
  return `${prefix}0${RANK_ALPHABET[RANK_BASE - 1]}`;
}

export function rankAfter(rank: string): string {
  if (!isValidRank(rank)) return rankInitial();
  let k = 0;
  while (k < rank.length && rank[k] === RANK_ALPHABET[RANK_BASE - 1]) k += 1;
  if (k === rank.length) return `${rank}${RANK_ALPHABET[1]}`;
  const digit = rankDigitOf(rank.charCodeAt(k));
  return `${rank.slice(0, k)}${RANK_ALPHABET[digit + 1]}`;
}

export function rankBetween(left: string, right: string): string {
  if (!isValidRank(left) || !isValidRank(right)) return rankInitial();
  if (left >= right) return rankAfter(left);

  const commonMax = Math.min(left.length, right.length);
  let i = 0;
  while (i < commonMax && left.charCodeAt(i) === right.charCodeAt(i)) i += 1;

  if (i === left.length) {
    let k = i;
    while (k < right.length && right[k] === "0") k += 1;
    const db = rankDigitOf(right.charCodeAt(k));
    const prefix = right.slice(0, k);
    if (db > 1) return `${prefix}${RANK_ALPHABET[Math.floor(db / 2)]}`;
    return `${prefix}0${RANK_MID_CHAR}`;
  }

  const da = rankDigitOf(left.charCodeAt(i));
  const db = rankDigitOf(right.charCodeAt(i));
  if (db - da > 1) {
    return `${left.slice(0, i)}${RANK_ALPHABET[Math.floor((da + db) / 2)]}`;
  }

  let j = i + 1;
  while (j < left.length && left[j] === RANK_ALPHABET[RANK_BASE - 1]) j += 1;
  if (j === left.length) return `${left}${RANK_MID_CHAR}`;
  const dj = rankDigitOf(left.charCodeAt(j));
  return `${left.slice(0, j)}${RANK_ALPHABET[Math.floor((dj + RANK_BASE) / 2)]}`;
}

export function rankBetweenOpt(left?: string | null, right?: string | null): string {
  const validLeft = left && isValidRank(left) ? left : null;
  const validRight = right && isValidRank(right) ? right : null;
  if (!validLeft && !validRight) return rankInitial();
  if (!validLeft && validRight) return rankBefore(validRight);
  if (validLeft && !validRight) return rankAfter(validLeft);
  if (validLeft! < validRight!) return rankBetween(validLeft!, validRight!);
  return rankAfter(validLeft!);
}

export function cmpRankAndId(rankA: string, idA: string, rankB: string, idB: string): number {
  if (rankA !== rankB) return rankA < rankB ? -1 : 1;
  if (idA !== idB) return idA < idB ? -1 : 1;
  return 0;
}

// ---- URL safety (exact mirror of crates/ferryx-browser/.../model.rs) ----

export function isSyncableSharedTabUrl(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed || trimmed.length > 8192) return false;
  try {
    const parsed = new URL(trimmed);
    return (
      (parsed.protocol === "http:" || parsed.protocol === "https:")
      && parsed.hostname.length > 0
      && parsed.username === ""
      && parsed.password === ""
    );
  } catch {
    return false;
  }
}

export function isSafeFaviconUrl(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed || trimmed.length > 8192) return false;
  if (isSyncableSharedTabUrl(trimmed)) return true;
  const lower = trimmed.toLowerCase();
  return (
    lower.startsWith("data:image/png;")
    || lower.startsWith("data:image/jpeg;")
    || lower.startsWith("data:image/webp;")
    || lower.startsWith("data:image/gif;")
    || lower.startsWith("data:image/x-icon;")
    || lower.startsWith("data:image/vnd.microsoft.icon;")
  );
}

// ---- Structured error helpers (self-contained so browserStore never imports browserTauri) ----

const REGISTRY_ERROR_TEXT: Record<string, string> = {
  TAB_CLOSED: "That tab was already closed.",
  BROWSER_REGISTRY_PRIVATE_TAB: "Private tabs and profiles stay on this device.",
  BROWSER_REGISTRY_UNSAFE_URL: "Only http:// and https:// pages can be synced.",
  BROWSER_REGISTRY_PROTECTED_RECORD: "Built-in profiles and the default Space can't be deleted.",
  BROWSER_REGISTRY_NOT_FOUND: "That browser item no longer exists.",
  BROWSER_REGISTRY_INVALID_OP: "That browser change wasn't valid.",
  BROWSER_REGISTRY_UNAVAILABLE: "The browser registry is temporarily unavailable.",
  DAEMON_UPGRADE_REQUIRED: "Restart Ferryx to finish upgrading the background service.",
};

export function extractRegistryErrorCode(error: unknown): string {
  if (error && typeof error === "object" && "code" in error) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "string" && code.trim().length > 0) return code.trim();
  }
  if (typeof error === "string" && error.trim().length > 0) {
    try {
      const parsed = JSON.parse(error) as { code?: unknown };
      if (typeof parsed?.code === "string" && parsed.code.trim().length > 0) return parsed.code.trim();
    } catch {
      // plain string error
    }
    return error.trim();
  }
  if (error instanceof Error && error.message.trim().length > 0) {
    try {
      const parsed = JSON.parse(error.message) as { code?: unknown };
      if (typeof parsed?.code === "string" && parsed.code.trim().length > 0) return parsed.code.trim();
    } catch {
      // plain Error message
    }
    return error.message.trim();
  }
  return "UNKNOWN_ERROR";
}

export function isDaemonUpgradeRequiredError(error: unknown): boolean {
  return extractRegistryErrorCode(error) === DAEMON_UPGRADE_REQUIRED_CODE;
}

export function formatRegistryErrorReason(error: unknown): BrowserRegistryRefusal {
  const code = extractRegistryErrorCode(error);
  const rawMessage = error && typeof error === "object" && "message" in error && typeof (error as { message?: unknown }).message === "string"
    ? (error as { message: string }).message
    : "";
  const message = REGISTRY_ERROR_TEXT[code] ?? (rawMessage || "Something went wrong.");
  return {
    code,
    message,
    at: Date.now(),
  };
}

// ---- Deterministic per-device RFC-4122 UUID generation ----

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function isUuid(value: string): boolean {
  return UUID_PATTERN.test(value);
}

function fmix32(value: number): number {
  let h = value >>> 0;
  h ^= h >>> 16;
  h = Math.imul(h, 0x85ebca6b) >>> 0;
  h ^= h >>> 13;
  h = Math.imul(h, 0xc2b2ae35) >>> 0;
  h ^= h >>> 16;
  return h >>> 0;
}

function hashLane32(input: string, seed: number): number {
  let h = seed >>> 0;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    h ^= code & 0xff;
    h = Math.imul(h, 0x01000193) >>> 0;
    if (code > 0xff) {
      h ^= (code >>> 8) & 0xff;
      h = Math.imul(h, 0x01000193) >>> 0;
    }
  }
  return fmix32(h ^ input.length);
}

function hexByte(byte: number): string {
  return (byte & 0xff).toString(16).padStart(2, "0");
}

/**
 * Generates a deterministic RFC-4122 v5-shaped UUID from `(deviceSeed, kind, legacyId)` so
 * one-time import is strictly idempotent per device while giving distinct devices distinct UUIDs.
 */
export function deterministicUuid(
  deviceSeed: string,
  kind: "profile" | "space" | "folder" | "tab",
  legacyId: string,
): string {
  const material = `ferryx.browser.registry.v1\0${deviceSeed}\0${kind}\0${legacyId}`;
  const lanes = [
    hashLane32(material, 0x811c9dc5),
    hashLane32(`${material}#1`, 0x9e3779b9),
    hashLane32(`${material}#2`, 0x85ebca6b),
    hashLane32(`${material}#3`, 0xc2b2ae35),
  ];
  const bytes = new Uint8Array(16);
  for (let i = 0; i < 4; i += 1) {
    const w = lanes[i];
    bytes[i * 4] = (w >>> 24) & 0xff;
    bytes[i * 4 + 1] = (w >>> 16) & 0xff;
    bytes[i * 4 + 2] = (w >>> 8) & 0xff;
    bytes[i * 4 + 3] = w & 0xff;
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x50;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, hexByte).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`;
}

export function createRegistryUuid(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return deterministicUuid(`${Date.now()}-${Math.random()}`, "tab", `${performance.now?.() ?? Date.now()}`);
}

// ---- Local duplicate profile disambiguation (before first push) ----

function normalizedNameKey(name: string): string {
  return name.trim().toLowerCase();
}

/**
 * Numbers local profiles on THIS machine that share the same trimmed case-insensitive name and
 * BOTH have a local directory here (`localDirProfileIds`). Runs BEFORE the first push because
 * other machines cannot see which profile directories exist on this machine.
 */
export function numberLocalDuplicateProfiles(
  profiles: readonly ImportProfileInput[],
  localDirProfileIds: ReadonlySet<string>,
): { profiles: ImportProfileInput[]; renamed: Record<string, string> } {
  const next = profiles.map((profile) => ({ ...profile }));
  const usedNames = new Set<string>();
  for (const profile of next) {
    const key = normalizedNameKey(profile.name);
    if (key) usedNames.add(key);
  }

  const groups = new Map<string, ImportProfileInput[]>();
  for (const profile of next) {
    if (isPrivateBrowserProfileId(profile.profileId)) continue;
    if (!localDirProfileIds.has(profile.profileId)) continue;
    const key = normalizedNameKey(profile.name);
    if (!key) continue;
    const list = groups.get(key) ?? [];
    list.push(profile);
    groups.set(key, list);
  }

  const renamed: Record<string, string> = {};
  for (const group of groups.values()) {
    if (group.length <= 1) continue;
    group.sort((a, b) => {
      const aDefault = a.profileId === DEFAULT_REGISTRY_PROFILE_ID ? 0 : 1;
      const bDefault = b.profileId === DEFAULT_REGISTRY_PROFILE_ID ? 0 : 1;
      if (aDefault !== bDefault) return aDefault - bDefault;
      return a.profileId < b.profileId ? -1 : a.profileId > b.profileId ? 1 : 0;
    });
    for (let index = 1; index < group.length; index += 1) {
      const target = group[index];
      const base = target.name.trim();
      let suffix = 2;
      let candidate = `${base} ${suffix}`;
      while (usedNames.has(normalizedNameKey(candidate))) {
        suffix += 1;
        candidate = `${base} ${suffix}`;
      }
      usedNames.add(normalizedNameKey(candidate));
      target.name = candidate;
      renamed[target.profileId] = candidate;
    }
  }

  return { profiles: next, renamed };
}

// ---- One-time idempotent local import ----

type LegacyBlobRecord = Record<string, unknown>;

function asObject(value: unknown): LegacyBlobRecord | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as LegacyBlobRecord)
    : null;
}

function asNonEmptyString(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value : undefined;
}

function asFiniteNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function asSection(value: unknown): BrowserRegistryTabSection {
  return value === "favorite" || value === "pinned" || value === "today" ? value : "today";
}

function sanitizePreSyncBackupRaw(raw: string): string {
  try {
    const parsed = JSON.parse(raw);
    const root = asObject(parsed);
    if (!root) return raw;
    const hasPrivateTabs = Array.isArray(root.tabs)
      && root.tabs.some((candidate) => {
        const rec = asObject(candidate);
        return rec?.private === true || isPrivateBrowserProfileId(asNonEmptyString(rec?.profileId));
      });
    const hasPrivateArchive = Array.isArray(root.archive)
      && root.archive.some((candidate) => {
        const tab = asObject(asObject(candidate)?.tab);
        return tab?.private === true || isPrivateBrowserProfileId(asNonEmptyString(tab?.profileId));
      });
    if (!hasPrivateTabs && !hasPrivateArchive) return raw;
    const cleaned: LegacyBlobRecord = { ...root };
    if (Array.isArray(root.tabs)) {
      cleaned.tabs = root.tabs.filter((candidate) => {
        const rec = asObject(candidate);
        return rec?.private !== true && !isPrivateBrowserProfileId(asNonEmptyString(rec?.profileId));
      });
    }
    if (Array.isArray(root.archive)) {
      cleaned.archive = root.archive.filter((candidate) => {
        const tab = asObject(asObject(candidate)?.tab);
        return tab?.private !== true && !isPrivateBrowserProfileId(asNonEmptyString(tab?.profileId));
      });
    }
    return JSON.stringify(cleaned);
  } catch {
    return raw;
  }
}

export type PrepareLocalRegistryImportOptions = {
  storage?: Storage | null;
  deviceSeed: string;
  machineId?: string;
  rawStoreJson?: string | null;
  legacyProfiles?: readonly BrowserProfile[];
  localProfileDirIds?: readonly string[];
  writePreSyncBackup?: boolean;
};

export type PreparedRegistryImport = {
  importOp: Extract<BrowserRegistryOp, { op: "importSnapshot" }>;
  profileIdMap: Record<string, string>;
  spaceIdMap: Record<string, string>;
  folderIdMap: Record<string, string>;
  tabIdMap: Record<string, string>;
  renamedLocalProfiles: Record<string, string>;
  hasPreSyncData: boolean;
  preSyncBackupWritten: boolean;
};

/**
 * Prepares the deterministic, idempotent one-time `ImportSnapshot` from pre-sync `localStorage`
 * (`ferryx.browser.store:v1` + `ferryx.settings.browser`).
 */
export function prepareLocalRegistryImport(
  options: PrepareLocalRegistryImportOptions,
): PreparedRegistryImport {
  const storage = options.storage ?? null;
  const rawFromStorage = options.rawStoreJson !== undefined
    ? options.rawStoreJson
    : (() => {
        try {
          return storage?.getItem(BROWSER_STORE_STORAGE_KEY) ?? null;
        } catch {
          return null;
        }
      })();
  const preSyncRawFromStorage = (() => {
    try {
      return storage?.getItem(BROWSER_STORE_PRE_SYNC_STORAGE_KEY) ?? null;
    } catch {
      return null;
    }
  })();

  let parsedRoot: LegacyBlobRecord | null = null;
  let alreadyRegistryBacked = false;
  if (rawFromStorage) {
    try {
      const candidate = asObject(JSON.parse(rawFromStorage));
      if (candidate?.registryBacked === true) {
        alreadyRegistryBacked = true;
      } else if (candidate) {
        parsedRoot = candidate;
      }
    } catch {
      parsedRoot = null;
    }
  }

  let preSyncBackupWritten = false;
  if (
    options.writePreSyncBackup !== false
    && storage
    && rawFromStorage
    && !alreadyRegistryBacked
    && preSyncRawFromStorage === null
  ) {
    try {
      storage.setItem(BROWSER_STORE_PRE_SYNC_STORAGE_KEY, sanitizePreSyncBackupRaw(rawFromStorage));
      preSyncBackupWritten = true;
    } catch {
      // ignore quota/disabled storage
    }
  }

  if (!parsedRoot && alreadyRegistryBacked && preSyncRawFromStorage) {
    try {
      parsedRoot = asObject(JSON.parse(preSyncRawFromStorage));
    } catch {
      parsedRoot = null;
    }
  }

  const legacyProfiles = options.legacyProfiles
    ?? readLegacyBrowserProfilesFromStorage(storage);
  const explicitLocalDirs = options.localProfileDirIds !== undefined
    ? new Set(options.localProfileDirIds)
    : null;

  const profileIdMap: Record<string, string> = {};
  const profileDirs: Record<string, string> = {};
  const localDirProfileIds = new Set<string>();
  const rawProfiles: ImportProfileInput[] = [];
  let profileRank = "";

  const pushProfile = (oldId: string, name: string) => {
    if (isPrivateBrowserProfileId(oldId)) return;
    if (profileIdMap[oldId]) return;
    const newId = oldId === DEFAULT_REGISTRY_PROFILE_ID
      ? DEFAULT_REGISTRY_PROFILE_ID
      : isUuid(oldId)
        ? oldId.toLowerCase()
        : deterministicUuid(options.deviceSeed, "profile", oldId);
    profileIdMap[oldId] = newId;
    const hasLocalDir = explicitLocalDirs === null ? true : explicitLocalDirs.has(oldId);
    if (hasLocalDir) {
      profileDirs[newId] = oldId;
      localDirProfileIds.add(newId);
    }
    if (newId === DEFAULT_REGISTRY_PROFILE_ID) {
      rawProfiles.push({
        profileId: newId,
        name: name.trim() || DEFAULT_REGISTRY_PROFILE_NAME,
        rank: "",
      });
    } else {
      profileRank = profileRank ? rankAfter(profileRank) : rankInitial();
      rawProfiles.push({
        profileId: newId,
        name: name.trim() || oldId,
        rank: profileRank,
      });
    }
  };

  for (const profile of legacyProfiles) {
    if (!profile?.id || isPrivateBrowserProfileId(profile.id)) continue;
    pushProfile(profile.id, profile.name);
  }
  if (!profileIdMap[DEFAULT_REGISTRY_PROFILE_ID]) {
    pushProfile(DEFAULT_REGISTRY_PROFILE_ID, DEFAULT_REGISTRY_PROFILE_NAME);
  }

  const { profiles: importProfiles, renamed: renamedLocalProfiles } =
    numberLocalDuplicateProfiles(rawProfiles, localDirProfileIds);

  const spaceIdMap: Record<string, string> = {};
  const rawSpaces = Array.isArray(parsedRoot?.spaces) ? parsedRoot.spaces : [];
  const sortedSpaces = rawSpaces
    .map((candidate, idx) => ({ record: asObject(candidate), idx }))
    .filter((entry): entry is { record: LegacyBlobRecord; idx: number } => Boolean(entry.record && asNonEmptyString(entry.record.id)))
    .sort((a, b) => (asFiniteNumber(a.record.order) ?? a.idx) - (asFiniteNumber(b.record.order) ?? b.idx));

  const importSpaces: ImportSpaceInput[] = [];
  let spaceRank = "";
  for (const { record } of sortedSpaces) {
    const oldId = asNonEmptyString(record.id)!;
    const rawProfileId = asNonEmptyString(record.profileId);
    if (isPrivateBrowserProfileId(rawProfileId)) continue;
    const newId = oldId === DEFAULT_REGISTRY_SPACE_ID
      ? DEFAULT_REGISTRY_SPACE_ID
      : isUuid(oldId)
        ? oldId.toLowerCase()
        : deterministicUuid(options.deviceSeed, "space", oldId);
    spaceIdMap[oldId] = newId;
    spaceRank = spaceRank ? rankAfter(spaceRank) : rankInitial();
    const mappedProfileId = rawProfileId
      ? (profileIdMap[rawProfileId] ?? DEFAULT_REGISTRY_PROFILE_ID)
      : DEFAULT_REGISTRY_PROFILE_ID;
    const icon = asNonEmptyString(record.icon);
    importSpaces.push({
      spaceId: newId,
      name: asNonEmptyString(record.name)?.trim() || (newId === DEFAULT_REGISTRY_SPACE_ID ? DEFAULT_REGISTRY_SPACE_NAME : oldId),
      color: asNonEmptyString(record.color) ?? DEFAULT_REGISTRY_SPACE_COLOR,
      ...(icon ? { icon } : {}),
      profileId: mappedProfileId,
      rank: spaceRank,
    });
  }
  if (!spaceIdMap[DEFAULT_REGISTRY_SPACE_ID]) {
    spaceIdMap[DEFAULT_REGISTRY_SPACE_ID] = DEFAULT_REGISTRY_SPACE_ID;
  }

  const folderIdMap: Record<string, string> = {};
  const rawFolders = Array.isArray(parsedRoot?.folders) ? parsedRoot.folders : [];
  const parsedFolders = rawFolders
    .map((candidate, idx) => {
      const rec = asObject(candidate);
      const id = asNonEmptyString(rec?.id);
      const spaceId = asNonEmptyString(rec?.spaceId);
      if (!rec || !id || !spaceId || !spaceIdMap[spaceId]) return null;
      return {
        oldId: id,
        oldSpaceId: spaceId,
        oldParentId: asNonEmptyString(rec.parentId),
        name: asNonEmptyString(rec.name)?.trim() || id,
        order: asFiniteNumber(rec.order) ?? idx,
      };
    })
    .filter((entry): entry is NonNullable<typeof entry> => entry !== null);

  for (const folder of parsedFolders) {
    folderIdMap[folder.oldId] = isUuid(folder.oldId)
      ? folder.oldId.toLowerCase()
      : deterministicUuid(options.deviceSeed, "folder", folder.oldId);
  }

  const orderedFolders: typeof parsedFolders = [];
  const emittedFolders = new Set<string>();
  const remainingFolders = [...parsedFolders].sort((a, b) => a.order - b.order || a.oldId.localeCompare(b.oldId));
  while (remainingFolders.length > 0) {
    let progressed = false;
    for (let i = 0; i < remainingFolders.length; ) {
      const candidate = remainingFolders[i];
      if (!candidate.oldParentId || !folderIdMap[candidate.oldParentId] || emittedFolders.has(candidate.oldParentId)) {
        orderedFolders.push(candidate);
        emittedFolders.add(candidate.oldId);
        remainingFolders.splice(i, 1);
        progressed = true;
      } else {
        i += 1;
      }
    }
    if (!progressed) {
      const next = remainingFolders.shift()!;
      orderedFolders.push({ ...next, oldParentId: undefined });
      emittedFolders.add(next.oldId);
    }
  }

  const folderRankByParent = new Map<string, string>();
  const importFolders: ImportFolderInput[] = orderedFolders.map((folder) => {
    const newSpaceId = spaceIdMap[folder.oldSpaceId] ?? DEFAULT_REGISTRY_SPACE_ID;
    const newParentId = folder.oldParentId ? folderIdMap[folder.oldParentId] : undefined;
    const groupKey = `${newSpaceId}::${newParentId ?? ""}`;
    const prevRank = folderRankByParent.get(groupKey);
    const nextRank = prevRank ? rankAfter(prevRank) : rankInitial();
    folderRankByParent.set(groupKey, nextRank);
    return {
      folderId: folderIdMap[folder.oldId],
      spaceId: newSpaceId,
      name: folder.name,
      ...(newParentId ? { parentId: newParentId } : {}),
      rank: nextRank,
    };
  });

  const tabIdMap: Record<string, string> = {};
  const rawTabs = Array.isArray(parsedRoot?.tabs) ? parsedRoot.tabs : [];
  const sortedTabs = rawTabs
    .map((candidate, idx) => ({ record: asObject(candidate), idx }))
    .filter((entry): entry is { record: LegacyBlobRecord; idx: number } => Boolean(entry.record && asNonEmptyString(entry.record.browserId)))
    .sort((a, b) => (asFiniteNumber(a.record.order) ?? a.idx) - (asFiniteNumber(b.record.order) ?? b.idx));

  const tabRankByGroup = new Map<string, string>();
  const importTabs: ImportTabInput[] = [];
  const originMachineId = options.machineId?.trim() || options.deviceSeed;

  for (const { record } of sortedTabs) {
    const oldBrowserId = asNonEmptyString(record.browserId)!;
    const rawProfileId = asNonEmptyString(record.profileId);
    if (record.private === true || isPrivateBrowserProfileId(rawProfileId)) continue;
    const url = asNonEmptyString(record.url) ?? "";
    if (!isSyncableSharedTabUrl(url)) continue;

    const newTabId = isUuid(oldBrowserId)
      ? oldBrowserId.toLowerCase()
      : deterministicUuid(options.deviceSeed, "tab", oldBrowserId);
    tabIdMap[oldBrowserId] = newTabId;

    const oldSpaceId = asNonEmptyString(record.spaceId);
    const newSpaceId = (oldSpaceId && spaceIdMap[oldSpaceId]) || DEFAULT_REGISTRY_SPACE_ID;
    const section = asSection(record.section);
    const oldFolderId = asNonEmptyString(record.folderId);
    const newFolderId = section === "pinned" && oldFolderId ? folderIdMap[oldFolderId] : undefined;
    const groupKey = `${newSpaceId}::${section}::${newFolderId ?? ""}`;
    const prevRank = tabRankByGroup.get(groupKey);
    const nextRank = prevRank ? rankAfter(prevRank) : rankInitial();
    tabRankByGroup.set(groupKey, nextRank);

    const mappedProfileId = rawProfileId
      ? (profileIdMap[rawProfileId] ?? DEFAULT_REGISTRY_PROFILE_ID)
      : undefined;
    const rawFavicon = asNonEmptyString(record.faviconUrl);
    const faviconUrl = rawFavicon && isSafeFaviconUrl(rawFavicon) ? rawFavicon : undefined;
    const engineHint = record.engine === "system" || record.engine === "chromium" ? record.engine : undefined;

    importTabs.push({
      tabId: newTabId,
      spaceId: newSpaceId,
      ...(mappedProfileId ? { profileId: mappedProfileId } : {}),
      section,
      ...(newFolderId ? { folderId: newFolderId } : {}),
      rank: nextRank,
      url,
      title: typeof record.title === "string" ? record.title : "",
      ...(faviconUrl ? { faviconUrl } : {}),
      ...(engineHint ? { engineHint } : {}),
      originMachineId,
      isPrivate: false,
    });
  }

  const hasCustomProfiles = importProfiles.some((profile) => profile.profileId !== DEFAULT_REGISTRY_PROFILE_ID);
  const hasCustomSpaces = importSpaces.some((space) => space.spaceId !== DEFAULT_REGISTRY_SPACE_ID || space.name !== DEFAULT_REGISTRY_SPACE_NAME);
  const hasPreSyncData = hasCustomProfiles || hasCustomSpaces || importFolders.length > 0 || importTabs.length > 0;

  return {
    importOp: {
      op: "importSnapshot",
      importKey: `legacy-browser-store-v1:${options.deviceSeed}`,
      profiles: importProfiles,
      spaces: importSpaces,
      folders: importFolders,
      tabs: importTabs,
      profileDirs,
      appSeen: "aware",
    },
    profileIdMap,
    spaceIdMap,
    folderIdMap,
    tabIdMap,
    renamedLocalProfiles,
    hasPreSyncData,
    preSyncBackupWritten,
  };
}

// ---- First-sync name-merge reconciliation (runs at FIRST SYNC, NOT at import) ----

export type FirstSyncReconcileOutcome = {
  state: RawSharedBrowserState;
  profileDirs: Record<string, string>;
  disambiguatedProfiles: Record<string, string>;
  profileAliases: Record<string, string>;
  spaceAliases: Record<string, string>;
  tabAliases: Record<string, string>;
  changed: boolean;
};

function nextStamp(current: HlcStamp | null | undefined, deviceId: string, nowMs: number): HlcStamp {
  const wallMs = Math.max(nowMs, current?.wallMs ?? 0);
  const counter = wallMs === (current?.wallMs ?? 0) ? (current?.counter ?? 0) + 1 : 0;
  return { wallMs, counter, deviceId };
}

function pickCanonicalId(ids: readonly string[], fixedId: string): string {
  if (ids.includes(fixedId)) return fixedId;
  return [...ids].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))[0];
}

export function reconcileFirstSync(
  inputState: RawSharedBrowserState,
  inputProfileDirs: Readonly<Record<string, string>>,
  options: { deviceId?: string; nowMs?: number } = {},
): FirstSyncReconcileOutcome {
  const deviceId = options.deviceId ?? "local";
  const nowMs = options.nowMs ?? Date.now();
  const state: RawSharedBrowserState = {
    profiles: Object.fromEntries(Object.entries(inputState.profiles).map(([id, rec]) => [id, { ...rec }])),
    spaces: Object.fromEntries(Object.entries(inputState.spaces).map(([id, rec]) => [id, { ...rec }])),
    folders: Object.fromEntries(Object.entries(inputState.folders).map(([id, rec]) => [id, { ...rec }])),
    tabs: Object.fromEntries(Object.entries(inputState.tabs).map(([id, rec]) => [id, { ...rec }])),
  };
  const profileDirs: Record<string, string> = { ...inputProfileDirs };
  const disambiguatedProfiles: Record<string, string> = {};
  const profileAliases: Record<string, string> = {};
  const spaceAliases: Record<string, string> = {};
  const tabAliases: Record<string, string> = {};
  let profileDirsChanged = false;

  const hasLocalDir = (profileId: string): boolean => {
    const dir = profileDirs[profileId];
    return typeof dir === "string" && dir.trim().length > 0;
  };

  // 1a. Never merge two profiles that BOTH have local directories on this machine: number one.
  const usedProfileNames = new Set<string>();
  for (const profile of Object.values(state.profiles)) {
    if (profile.deletedStamp || isPrivateBrowserProfileId(profile.profileId)) continue;
    const key = normalizedNameKey(profile.name);
    if (key) usedProfileNames.add(key);
  }
  const localProfileGroups = new Map<string, string[]>();
  for (const profile of Object.values(state.profiles)) {
    if (profile.deletedStamp || isPrivateBrowserProfileId(profile.profileId)) continue;
    if (!hasLocalDir(profile.profileId)) continue;
    const key = normalizedNameKey(profile.name);
    if (!key) continue;
    const list = localProfileGroups.get(key) ?? [];
    list.push(profile.profileId);
    localProfileGroups.set(key, list);
  }
  for (const ids of localProfileGroups.values()) {
    if (ids.length <= 1) continue;
    ids.sort((a, b) => {
      const aDef = a === DEFAULT_REGISTRY_PROFILE_ID ? 0 : 1;
      const bDef = b === DEFAULT_REGISTRY_PROFILE_ID ? 0 : 1;
      if (aDef !== bDef) return aDef - bDef;
      return a < b ? -1 : a > b ? 1 : 0;
    });
    for (let i = 1; i < ids.length; i += 1) {
      const dupId = ids[i];
      const existing = state.profiles[dupId];
      const base = existing.name.trim();
      let suffix = 2;
      let nextName = `${base} ${suffix}`;
      while (usedProfileNames.has(normalizedNameKey(nextName))) {
        suffix += 1;
        nextName = `${base} ${suffix}`;
      }
      usedProfileNames.add(normalizedNameKey(nextName));
      state.profiles[dupId] = {
        ...existing,
        name: nextName,
        updatedStamp: nextStamp(existing.updatedStamp, deviceId, nowMs),
      };
      disambiguatedProfiles[dupId] = nextName;
    }
  }

  // 1b. Merge same trimmed case-insensitive profile names (lowest UUID wins; `default` fixed).
  const profileGroups = new Map<string, string[]>();
  for (const profile of Object.values(state.profiles)) {
    if (profile.deletedStamp || isPrivateBrowserProfileId(profile.profileId)) continue;
    const key = normalizedNameKey(profile.name);
    if (!key) continue;
    const list = profileGroups.get(key) ?? [];
    list.push(profile.profileId);
    profileGroups.set(key, list);
  }
  for (const ids of profileGroups.values()) {
    if (ids.length <= 1) continue;
    const winnerId = pickCanonicalId(ids, DEFAULT_REGISTRY_PROFILE_ID);
    if (!hasLocalDir(winnerId)) {
      const preservedDir = ids
        .filter((id) => id !== winnerId)
        .map((id) => profileDirs[id])
        .find((dir) => typeof dir === "string" && dir.trim().length > 0);
      if (preservedDir) {
        profileDirs[winnerId] = preservedDir;
        profileDirsChanged = true;
      }
    }
    for (const loserId of ids) {
      if (loserId === winnerId) continue;
      const loser = state.profiles[loserId];
      state.profiles[loserId] = {
        ...loser,
        deletedStamp: nextStamp(loser.updatedStamp, deviceId, nowMs),
      };
      profileAliases[loserId] = winnerId;
    }
  }

  // 1c. Re-point spaces & tabs from aliased profiles to winners.
  if (Object.keys(profileAliases).length > 0) {
    for (const space of Object.values(state.spaces)) {
      if (space.deletedStamp) continue;
      const mapped = profileAliases[space.profileId];
      if (mapped) {
        state.spaces[space.spaceId] = {
          ...space,
          profileId: mapped,
          updatedStamp: nextStamp(space.updatedStamp, deviceId, nowMs),
        };
      }
    }
    for (const tab of Object.values(state.tabs)) {
      if (tab.closedStamp || isPrivateBrowserProfileId(tab.profileId)) continue;
      const mapped = profileAliases[tab.profileId];
      if (mapped) {
        state.tabs[tab.tabId] = {
          ...tab,
          profileId: mapped,
          placementStamp: nextStamp(tab.placementStamp, deviceId, nowMs),
        };
      }
    }
  }

  // 2a. Merge same trimmed case-insensitive space names (lowest UUID wins; `space-default` fixed).
  const spaceGroups = new Map<string, string[]>();
  for (const space of Object.values(state.spaces)) {
    if (space.deletedStamp || isPrivateBrowserProfileId(space.profileId)) continue;
    const key = normalizedNameKey(space.name);
    if (!key) continue;
    const list = spaceGroups.get(key) ?? [];
    list.push(space.spaceId);
    spaceGroups.set(key, list);
  }
  for (const ids of spaceGroups.values()) {
    if (ids.length <= 1) continue;
    const winnerId = pickCanonicalId(ids, DEFAULT_REGISTRY_SPACE_ID);
    for (const loserId of ids) {
      if (loserId === winnerId) continue;
      const loser = state.spaces[loserId];
      state.spaces[loserId] = {
        ...loser,
        deletedStamp: nextStamp(loser.updatedStamp, deviceId, nowMs),
      };
      spaceAliases[loserId] = winnerId;
    }
  }

  // 2b. Re-point folders & tabs from aliased spaces to winners.
  if (Object.keys(spaceAliases).length > 0) {
    for (const folder of Object.values(state.folders)) {
      if (folder.deletedStamp) continue;
      const mapped = spaceAliases[folder.spaceId];
      if (mapped) {
        state.folders[folder.folderId] = {
          ...folder,
          spaceId: mapped,
          updatedStamp: nextStamp(folder.updatedStamp, deviceId, nowMs),
        };
      }
    }
    for (const tab of Object.values(state.tabs)) {
      if (tab.closedStamp || isPrivateBrowserProfileId(tab.profileId)) continue;
      const mapped = spaceAliases[tab.spaceId];
      if (mapped) {
        state.tabs[tab.tabId] = {
          ...tab,
          spaceId: mapped,
          placementStamp: nextStamp(tab.placementStamp, deviceId, nowMs),
        };
      }
    }
  }

  // 3. Collapse tabs with equal `(url, spaceId, section)` ONLY when they share non-empty `originMachineId`.
  const tabGroups = new Map<string, string[]>();
  for (const tab of Object.values(state.tabs)) {
    if (tab.closedStamp || isPrivateBrowserProfileId(tab.profileId)) continue;
    const origin = (tab.originMachineId ?? "").trim();
    if (!origin) continue;
    const key = `${tab.url.trim()}\0${tab.spaceId}\0${tab.section}\0${origin}`;
    const list = tabGroups.get(key) ?? [];
    list.push(tab.tabId);
    tabGroups.set(key, list);
  }
  for (const ids of tabGroups.values()) {
    if (ids.length <= 1) continue;
    ids.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    const winnerId = ids[0];
    for (let i = 1; i < ids.length; i += 1) {
      const loserId = ids[i];
      const loser = state.tabs[loserId];
      const floor = loser.placementStamp.wallMs >= loser.contentStamp.wallMs
        ? loser.placementStamp
        : loser.contentStamp;
      state.tabs[loserId] = {
        ...loser,
        closedStamp: nextStamp(floor, deviceId, nowMs),
      };
      tabAliases[loserId] = winnerId;
    }
  }

  const changed =
    profileDirsChanged
    || Object.keys(disambiguatedProfiles).length > 0
    || Object.keys(profileAliases).length > 0
    || Object.keys(spaceAliases).length > 0
    || Object.keys(tabAliases).length > 0;

  return {
    state,
    profileDirs,
    disambiguatedProfiles,
    profileAliases,
    spaceAliases,
    tabAliases,
    changed,
  };
}
