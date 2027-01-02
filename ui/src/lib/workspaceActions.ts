import { WORKSPACE_ACTIONS_TRUSTED_REPOS_STORAGE_KEY } from "./storageKeys";
import type {
  SpawnTerminalRequest,
  WorkspaceAction,
  WorkspaceActionCategory,
  WorkspaceActionsManifest,
} from "./tauri";

type StorageShim = Pick<Storage, "getItem" | "setItem" | "removeItem">;

function defaultStorage(): StorageShim | null {
  return typeof window !== "undefined" && window.localStorage ? window.localStorage : null;
}

type TrustedManifestMap = Record<string, string>;

function readTrustedMap(storage: StorageShim | null): TrustedManifestMap {
  if (!storage) return {};
  try {
    const raw = storage.getItem(WORKSPACE_ACTIONS_TRUSTED_REPOS_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const clean: TrustedManifestMap = {};
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof key === "string" && key.length > 0 && typeof value === "string" && value.length > 0) {
        clean[key] = value;
      }
    }
    return clean;
  } catch {
    return {};
  }
}

function writeTrustedMap(map: TrustedManifestMap, storage: StorageShim | null): void {
  if (!storage) return;
  try {
    storage.setItem(WORKSPACE_ACTIONS_TRUSTED_REPOS_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // Ignore quota or disabled storage errors; untrusted fallback simply prompts again.
  }
}

/**
 * Returns true only when the user explicitly approved the exact `.ferryx/actions.json` digest
 * for `rootPath`. Any edit to the manifest changes the digest and invalidates prior trust.
 */
export function isWorkspaceActionRepoTrusted(
  rootPath: string,
  digest: string | null | undefined,
  storage: StorageShim | null = defaultStorage(),
): boolean {
  if (!rootPath || !digest) return false;
  const trusted = readTrustedMap(storage);
  return trusted[rootPath] === digest;
}

/** Persists user approval for one exact `.ferryx/actions.json` digest at `rootPath`. */
export function trustWorkspaceActionRepo(
  rootPath: string,
  digest: string,
  storage: StorageShim | null = defaultStorage(),
): void {
  if (!rootPath || !digest) return;
  const trusted = readTrustedMap(storage);
  trusted[rootPath] = digest;
  writeTrustedMap(trusted, storage);
}

/** Clears saved manifest trust for `rootPath`. */
export function revokeWorkspaceActionRepoTrust(
  rootPath: string,
  storage: StorageShim | null = defaultStorage(),
): void {
  if (!rootPath) return;
  const trusted = readTrustedMap(storage);
  if (!(rootPath in trusted)) return;
  delete trusted[rootPath];
  writeTrustedMap(trusted, storage);
}

/**
 * Security policy:
 * - Untrusted / first-run repos ALWAYS confirm, even if `.ferryx/actions.json` sets `confirm: false`.
 * - Actions with `confirm: true` (the schema default) ALWAYS confirm, even on trusted repos.
 * - Only an explicitly trusted manifest digest + `confirm: false` may skip confirmation.
 */
export function requiresWorkspaceActionConfirmation(
  action: WorkspaceAction,
  manifest: Pick<WorkspaceActionsManifest, "rootPath" | "digest">,
  storage: StorageShim | null = defaultStorage(),
): boolean {
  if (action.confirm !== false) return true;
  return !isWorkspaceActionRepoTrusted(manifest.rootPath, manifest.digest, storage);
}

/**
 * Formats an explicit `command` + `args` argv vector for transparent display in confirmation UI.
 * Never passed to a shell for execution; used strictly for human-readable inspection.
 */
export function formatWorkspaceActionCommand(command: string, args: readonly string[]): string {
  const quoteForDisplay = (token: string): string => {
    if (token.length === 0) return '""';
    if (/^[A-Za-z0-9_./:=+-]+$/.test(token)) return token;
    return JSON.stringify(token);
  };
  return [quoteForDisplay(command), ...args.map(quoteForDisplay)].join(" ");
}

/**
 * Resolves a validated `cwdRelative` against `rootPath` across POSIX and Windows path formats.
 * Defensively refuses traversal (`..`), drive prefixes, or absolute paths even if called directly.
 */
export function resolveWorkspaceActionCwd(rootPath: string, cwdRelative?: string | null): string {
  const base = rootPath.replace(/[\\/]+$/, "") || rootPath;
  const rel = cwdRelative?.trim();
  if (!rel || rel === ".") return rootPath;
  if (rel.startsWith("/") || rel.startsWith("\\") || /^[A-Za-z]:/.test(rel)) {
    throw new Error("Action cwdRelative must stay inside the workspace root");
  }
  const segments = rel.split(/[\\/]+/).filter((part) => part.length > 0 && part !== ".");
  if (segments.some((part) => part === "..")) {
    throw new Error("Action cwdRelative cannot escape the workspace root");
  }
  if (segments.length === 0) return rootPath;
  const sep = /^[A-Za-z]:\\/.test(rootPath) || (rootPath.includes("\\") && !rootPath.includes("/")) ? "\\" : "/";
  return `${base}${sep}${segments.join(sep)}`;
}

/**
 * Builds an explicit argv spawn startup with zero shell interpolation.
 */
export function workspaceActionStartup(
  action: Pick<WorkspaceAction, "command" | "args">,
): NonNullable<SpawnTerminalRequest["startup"]> {
  return {
    kind: "agentLaunch",
    command: action.command,
    args: [...action.args],
  };
}

export function actionCategoryLabel(category: WorkspaceActionCategory): string {
  switch (category) {
    case "setup":
      return "Setup";
    case "dev":
      return "Dev";
    case "test":
      return "Test";
    case "lint":
      return "Lint";
    case "custom":
      return "Custom";
  }
}
