import { useSyncExternalStore } from "react";

import { TERMINAL_PROFILES_STORAGE_KEY } from "./storageKeys";

export type TerminalProfileColors = {
  background: string | null;
  foreground: string | null;
  cursor: string | null;
  selectionBackground: string | null;
};

/**
 * A named set of terminal settings. A `null` field follows the settings every profile shares
 * (`ferryx.terminal.settings`, then Ghostty; the app theme for colors).
 */
export type TerminalProfile = {
  id: string;
  name: string;
  fontFamily: string | null;
  fontSize: number | null;
  shell: string | null;
  colors: TerminalProfileColors;
  /** Folder new tabs start in, relative to the worktree so it works on another computer too. */
  cwd: string | null;
  env: Readonly<Record<string, string>>;
};

export type TerminalProfiles = {
  version: 1;
  /** `null` is the Default profile: the shared settings alone. */
  activeProfileId: string | null;
  profiles: readonly TerminalProfile[];
};

export type TerminalProfilePatch = Partial<Omit<TerminalProfile, "id">>;

const TERMINAL_PROFILES_EVENT = "ferryx:terminal-profiles";
const NO_PROFILES: TerminalProfiles = { version: 1, activeProfileId: null, profiles: [] };
const PROFILE_NAME_MAX_LENGTH = 48;
const COLOR_KEYS = ["background", "foreground", "cursor", "selectionBackground"] as const;

// One parse per stored value, so subscribers get the same object until the value changes.
let parsed: { raw: string | null; value: TerminalProfiles } = { raw: null, value: NO_PROFILES };

export function loadTerminalProfiles(): TerminalProfiles {
  let raw: string | null = null;
  try {
    raw = typeof window === "undefined" ? null : window.localStorage.getItem(TERMINAL_PROFILES_STORAGE_KEY);
  } catch {
    return NO_PROFILES;
  }
  if (raw !== parsed.raw) parsed = { raw, value: parseTerminalProfiles(raw) };
  return parsed.value;
}

/** Throws when the browser storage refuses the write, so a profile is never shown as saved when it is not. */
function saveTerminalProfiles(next: TerminalProfiles): void {
  window.localStorage.setItem(TERMINAL_PROFILES_STORAGE_KEY, JSON.stringify(next));
  window.dispatchEvent(new Event(TERMINAL_PROFILES_EVENT));
}

export function getActiveTerminalProfile(): TerminalProfile | null {
  const { activeProfileId, profiles } = loadTerminalProfiles();
  return profiles.find((profile) => profile.id === activeProfileId) ?? null;
}

/** Adds a profile and switches to it. */
export function createTerminalProfile(patch: TerminalProfilePatch): TerminalProfile {
  const current = loadTerminalProfiles();
  const id = crypto.randomUUID();
  const profile = {
    ...normalizeProfile({ ...patch, id }),
    name: availableName(patch.name ?? "", current.profiles),
  };
  saveTerminalProfiles({ ...current, activeProfileId: id, profiles: [...current.profiles, profile] });
  return profile;
}

export function updateTerminalProfile(id: string, patch: TerminalProfilePatch): void {
  const current = loadTerminalProfiles();
  const others = current.profiles.filter((profile) => profile.id !== id);
  saveTerminalProfiles({
    ...current,
    profiles: current.profiles.map((profile) => {
      if (profile.id !== id) return profile;
      const next = normalizeProfile({ ...profile, ...patch, id });
      return patch.name === undefined
        ? next
        : { ...next, name: patch.name.trim() ? availableName(patch.name, others) : profile.name };
    }),
  });
}

export function deleteTerminalProfile(id: string): void {
  const current = loadTerminalProfiles();
  saveTerminalProfiles({
    ...current,
    activeProfileId: current.activeProfileId === id ? null : current.activeProfileId,
    profiles: current.profiles.filter((profile) => profile.id !== id),
  });
}

/** Switches the profile in use; `null` or an unknown id selects Default. */
export function setActiveTerminalProfile(id: string | null): void {
  const current = loadTerminalProfiles();
  const activeProfileId = current.profiles.some((profile) => profile.id === id) ? id : null;
  if (activeProfileId !== current.activeProfileId) saveTerminalProfiles({ ...current, activeProfileId });
}

export function subscribeTerminalProfiles(listener: () => void): () => void {
  const onStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === TERMINAL_PROFILES_STORAGE_KEY) listener();
  };
  window.addEventListener(TERMINAL_PROFILES_EVENT, listener);
  window.addEventListener("storage", onStorage);
  return () => {
    window.removeEventListener(TERMINAL_PROFILES_EVENT, listener);
    window.removeEventListener("storage", onStorage);
  };
}

export function useTerminalProfiles(): TerminalProfiles & { activeProfile: TerminalProfile | null } {
  const store = useSyncExternalStore(subscribeTerminalProfiles, loadTerminalProfiles, loadTerminalProfiles);
  return {
    ...store,
    activeProfile: store.profiles.find((profile) => profile.id === store.activeProfileId) ?? null,
  };
}

/**
 * A start folder in its stored form (`/` separators, no `.` parts), or `null` when it could leave
 * the worktree: an absolute path, a drive or home prefix, or `..`.
 */
export function normalizeProfileFolder(input: string): string | null {
  const path = input.trim().replace(/\\/g, "/");
  if (path.startsWith("/") || path.startsWith("~") || /^[a-z]:/i.test(path) || path.includes("\0")) return null;
  const parts = path.split("/").filter((part) => part !== "" && part !== ".");
  return parts.length === 0 || parts.includes("..") ? null : parts.join("/");
}

/** The absolute folder a profile's tab starts in, spelled like `worktreePath`. */
export function profileStartFolder(worktreePath: string, folder: string): string {
  const separator = worktreePath.includes("\\") ? "\\" : "/";
  const root = worktreePath.replace(/[\\/]+$/, "");
  return [root, ...folder.split("/")].join(separator);
}

/** `NAME=value` lines, as the profile editor shows them. */
export function formatProfileEnv(env: Readonly<Record<string, string>>): string {
  return Object.entries(env).map(([name, value]) => `${name}=${value}`).join("\n");
}

/** Reads `NAME=value` lines; `badLine` is the first one (1-based) that is not one. */
export function parseProfileEnv(
  text: string,
): { ok: true; env: Record<string, string> } | { ok: false; badLine: number } {
  const env: Record<string, string> = {};
  for (const [index, line] of text.split(/\r?\n/).entries()) {
    if (line.trim() === "") continue;
    const split = line.indexOf("=");
    const name = line.slice(0, Math.max(split, 0)).trim();
    const value = line.slice(split + 1);
    if (!isEnvEntry(name, value)) return { ok: false, badLine: index + 1 };
    env[name] = value;
  }
  return { ok: true, env };
}

function isEnvEntry(name: string, value: unknown): value is string {
  return /^[^\s=\0]+$/.test(name) && typeof value === "string" && !/[\r\n\0]/.test(value);
}

function parseTerminalProfiles(raw: string | null): TerminalProfiles {
  if (!raw) return NO_PROFILES;
  let stored: unknown;
  try {
    stored = JSON.parse(raw);
  } catch {
    return NO_PROFILES;
  }
  if (!isRecord(stored) || !Array.isArray(stored.profiles)) return NO_PROFILES;
  const profiles: TerminalProfile[] = [];
  for (const entry of stored.profiles) {
    if (!isRecord(entry) || typeof entry.id !== "string" || !entry.id) continue;
    if (profiles.some((profile) => profile.id === entry.id)) continue;
    profiles.push(normalizeProfile({ ...entry, id: entry.id }));
  }
  const active = stored.activeProfileId;
  return {
    version: 1,
    activeProfileId: profiles.find((profile) => profile.id === active)?.id ?? null,
    profiles,
  };
}

function normalizeProfile(entry: Record<string, unknown> & { id: string }): TerminalProfile {
  const colors = isRecord(entry.colors) ? entry.colors : {};
  const env = isRecord(entry.env) ? entry.env : {};
  return {
    id: entry.id,
    name: text(entry.name)?.slice(0, PROFILE_NAME_MAX_LENGTH) ?? "Profile",
    fontFamily: text(entry.fontFamily),
    fontSize: typeof entry.fontSize === "number" && Number.isFinite(entry.fontSize) ? entry.fontSize : null,
    shell: text(entry.shell),
    colors: Object.fromEntries(COLOR_KEYS.map((key) => [key, text(colors[key])])) as TerminalProfileColors,
    cwd: typeof entry.cwd === "string" ? normalizeProfileFolder(entry.cwd) : null,
    env: Object.fromEntries(Object.entries(env).filter((pair): pair is [string, string] => isEnvEntry(...pair))),
  };
}

/** The name, numbered when another profile already has it: the menu lists profiles by name. */
function availableName(name: string, others: readonly TerminalProfile[]): string {
  const base = name.trim().slice(0, PROFILE_NAME_MAX_LENGTH) || "Profile";
  const taken = new Set(others.map((profile) => profile.name));
  let candidate = base;
  for (let count = 2; taken.has(candidate); count += 1) candidate = `${base} ${count}`;
  return candidate;
}

function text(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
