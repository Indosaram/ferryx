import { useCallback, useMemo, useSyncExternalStore } from "react";

import { findListedProject } from "./effectiveProjects";
import { routeHttpLink } from "./linkRouting";
import { buildLocalForwardUrl, parseRemoteLoopbackUrl } from "./remoteLoopbackUrl";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY } from "./storageKeys";
import {
  openRemoteLocalhostForward,
  stopRemoteLocalhostForward,
  type RemoteForwardHostKind,
  type RemoteLocalhostForwardInfo,
} from "./tauri";
import type { TerminalSession } from "./types";

export const REMOTE_AUTO_FORWARD_CHANGED_EVENT = "ferryx:remote-auto-forward-localhost";

export const OPEN_VIA_LOCAL_PORT_FORWARD_LABEL = "Open via local port forward (CEF tab)";

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function readAutoForwardMap(storage: Storage | null): Record<string, boolean> | boolean {
  if (!storage) return {};
  try {
    const raw = storage.getItem(REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY);
    if (raw === null) return {};
    const trimmed = raw.trim();
    if (trimmed === "true") return true;
    if (trimmed === "false" || trimmed === "") return false;
    const parsed: unknown = JSON.parse(trimmed);
    if (typeof parsed === "boolean") return parsed;
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      const out: Record<string, boolean> = {};
      for (const [k, v] of Object.entries(parsed as Record<string, unknown>)) {
        if (typeof v === "boolean") out[k] = v;
      }
      return out;
    }
    return {};
  } catch {
    return {};
  }
}

/**
 * Reads the optional per-host `ferryx.remote.autoForwardLocalhost` preference.
 * When enabled for a host, clicking a remote `localhost` URL in that host's terminal
 * directly opens an ephemeral forward and loads `http://127.0.0.1:<local_port><path>`
 * in a split Ferryx CEF browser tab.
 */
export function getAutoForwardLocalhost(
  hostKey: string | null | undefined,
  storage: Storage | null = defaultStorage(),
): boolean {
  if (!hostKey || !hostKey.trim()) return false;
  const value = readAutoForwardMap(storage);
  if (typeof value === "boolean") return value;
  return value[hostKey.trim()] === true;
}

/** Persists the per-host `ferryx.remote.autoForwardLocalhost` preference. */
export function setAutoForwardLocalhost(
  hostKey: string,
  enabled: boolean,
  storage: Storage | null = defaultStorage(),
): void {
  const key = hostKey.trim();
  if (!key || !storage) return;
  try {
    const existing = readAutoForwardMap(storage);
    const map: Record<string, boolean> = typeof existing === "object" ? { ...existing } : {};
    map[key] = Boolean(enabled);
    storage.setItem(REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // Ignore storage quota or private-mode errors.
  }
  notifyAutoForwardListeners();
  if (typeof window !== "undefined") {
    window.dispatchEvent(
      new CustomEvent(REMOTE_AUTO_FORWARD_CHANGED_EVENT, {
        detail: { hostKey: key, enabled: Boolean(enabled) },
      }),
    );
  }
}

const autoForwardListeners = new Set<() => void>();
let autoForwardVersion = 0;

function notifyAutoForwardListeners(): void {
  autoForwardVersion += 1;
  for (const listener of autoForwardListeners) {
    listener();
  }
}

export function subscribeAutoForwardLocalhost(listener: () => void): () => void {
  autoForwardListeners.add(listener);
  const onStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY) {
      notifyAutoForwardListeners();
    }
  };
  if (typeof window !== "undefined") {
    window.addEventListener("storage", onStorage);
  }
  return () => {
    autoForwardListeners.delete(listener);
    if (typeof window !== "undefined") {
      window.removeEventListener("storage", onStorage);
    }
  };
}

export function useAutoForwardLocalhost(
  hostKey: string | null | undefined,
): [boolean, (enabled: boolean) => void] {
  useSyncExternalStore(
    subscribeAutoForwardLocalhost,
    () => autoForwardVersion,
    () => 0,
  );
  const enabled = getAutoForwardLocalhost(hostKey);
  const setEnabled = useCallback(
    (next: boolean) => {
      if (!hostKey) return;
      setAutoForwardLocalhost(hostKey, next);
    },
    [hostKey],
  );
  return [enabled, setEnabled];
}

export interface RemoteSessionTarget {
  readonly hostKind: RemoteForwardHostKind;
  readonly hostId: string | null;
  /** Stable per-host key for `ferryx.remote.autoForwardLocalhost`. */
  readonly hostSettingKey: string;
  readonly workspaceId: string;
  /** Authoritative session ID passed to Rust (matches backend session reaping). */
  readonly sessionId: string;
  /** All session identifiers associated with this pane (frontend + backend). */
  readonly sessionKeys: readonly string[];
}

/** Resolves a remote (SSH or paired-host) terminal session into a port-forward target. */
export function resolveRemoteSessionTarget(
  session: Pick<TerminalSession, "id" | "backendSessionId" | "workspaceId"> | null | undefined,
): RemoteSessionTarget | null {
  const workspaceId = session?.workspaceId;
  if (!session || !workspaceId) return null;

  let hostKind: RemoteForwardHostKind | null = null;
  if (isRemoteWorkspaceId(workspaceId)) {
    hostKind = "ssh";
  } else if (isPairedWorkspaceId(workspaceId)) {
    hostKind = "paired";
  } else {
    return null;
  }

  const project = findListedProject(workspaceId);
  let hostId: string | null = null;
  if (project?.target?.kind === "ssh" && hostKind === "ssh") {
    hostId = project.target.hostId;
  } else if (project?.target?.kind === "pairedDaemon" && hostKind === "paired") {
    hostId = project.target.hostId;
  }

  const sessionId = session.backendSessionId?.trim() || session.id;
  const sessionKeys = Array.from(
    new Set([session.id, session.backendSessionId].filter((v): v is string => Boolean(v && v.trim()))),
  );

  return {
    hostKind,
    hostId,
    hostSettingKey: hostId || workspaceId,
    workspaceId,
    sessionId,
    sessionKeys,
  };
}

export type SplitBrowserForwardOpener = (options: {
  url: string;
  tabId?: string | null;
  leafId?: string | null;
}) => void | Promise<void>;

let splitBrowserForwardOpener: SplitBrowserForwardOpener | null = null;

/**
 * Registers the desktop workspace opener that splits a terminal pane horizontally
 * with a local Ferryx CEF browser tab navigated to `url`.
 */
export function registerSplitBrowserForwardOpener(opener: SplitBrowserForwardOpener): () => void {
  splitBrowserForwardOpener = opener;
  return () => {
    if (splitBrowserForwardOpener === opener) {
      splitBrowserForwardOpener = null;
    }
  };
}

interface StoredForward {
  info: RemoteLocalhostForwardInfo;
  sessionKeys: Set<string>;
}

const EMPTY_FORWARDS: readonly RemoteLocalhostForwardInfo[] = [];

class RemoteLocalhostForwardStore {
  private readonly entries = new Map<string, StoredForward>();
  private readonly dismissed = new Set<string>();
  private readonly listeners = new Set<() => void>();
  private version = 0;

  private emit(): void {
    this.version += 1;
    for (const listener of this.listeners) {
      listener();
    }
  }

  getVersion(): number {
    return this.version;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  record(info: RemoteLocalhostForwardInfo, extraSessionKeys: readonly string[] = []): void {
    const existing = this.entries.get(info.forwardId);
    const mergedKeys = new Set<string>(existing?.sessionKeys ?? []);
    for (const id of info.ownerSessionIds) {
      if (id.trim()) mergedKeys.add(id);
    }
    for (const key of extraSessionKeys) {
      if (key.trim()) mergedKeys.add(key);
    }
    this.entries.set(info.forwardId, { info, sessionKeys: mergedKeys });
    // Re-opening a previously dismissed forward surfaces its chip again.
    for (const key of Array.from(this.dismissed)) {
      if (key.endsWith(`::${info.forwardId}`)) {
        this.dismissed.delete(key);
      }
    }
    this.emit();
  }

  remove(forwardId: string): void {
    const existed = this.entries.delete(forwardId);
    let clearedDismissal = false;
    for (const key of Array.from(this.dismissed)) {
      if (key.endsWith(`::${forwardId}`)) {
        this.dismissed.delete(key);
        clearedDismissal = true;
      }
    }
    if (existed || clearedDismissal) {
      this.emit();
    }
  }

  dismiss(paneKey: string, forwardId: string): void {
    const token = `${paneKey}::${forwardId}`;
    if (this.dismissed.has(token)) return;
    this.dismissed.add(token);
    this.emit();
  }

  isDismissed(paneKey: string, forwardId: string): boolean {
    return this.dismissed.has(`${paneKey}::${forwardId}`);
  }

  reapSession(sessionId: string): void {
    let changed = false;
    for (const [forwardId, entry] of this.entries.entries()) {
      if (entry.sessionKeys.delete(sessionId) && entry.sessionKeys.size === 0) {
        this.entries.delete(forwardId);
        changed = true;
      }
    }
    if (changed) {
      this.emit();
    }
  }

  getVisibleForPane(
    paneKey: string,
    sessionKeys: readonly string[],
  ): readonly RemoteLocalhostForwardInfo[] {
    if (this.entries.size === 0 || sessionKeys.length === 0) return EMPTY_FORWARDS;
    const keySet = new Set(sessionKeys.filter((k) => Boolean(k && k.trim())));
    if (keySet.size === 0) return EMPTY_FORWARDS;

    const matched: RemoteLocalhostForwardInfo[] = [];
    for (const entry of this.entries.values()) {
      if (this.dismissed.has(`${paneKey}::${entry.info.forwardId}`)) continue;
      let owned = false;
      for (const k of keySet) {
        if (entry.sessionKeys.has(k)) {
          owned = true;
          break;
        }
      }
      if (owned) matched.push(entry.info);
    }
    if (matched.length === 0) return EMPTY_FORWARDS;
    matched.sort((a, b) => a.remotePort - b.remotePort || a.localPort - b.localPort);
    return matched;
  }

  getAll(): readonly RemoteLocalhostForwardInfo[] {
    return Array.from(this.entries.values()).map((entry) => entry.info);
  }

  resetForTest(): void {
    this.entries.clear();
    this.dismissed.clear();
    this.emit();
  }
}

export const remoteLocalhostForwardStore = new RemoteLocalhostForwardStore();

export function usePaneLocalhostForwards(
  paneKey: string,
  sessionKeys: readonly string[],
): readonly RemoteLocalhostForwardInfo[] {
  const version = useSyncExternalStore(
    remoteLocalhostForwardStore.subscribe,
    () => remoteLocalhostForwardStore.getVersion(),
    () => 0,
  );
  const keySignature = sessionKeys.join("\0");
  return useMemo(
    () => remoteLocalhostForwardStore.getVisibleForPane(paneKey, sessionKeys),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [paneKey, keySignature, version],
  );
}

export interface ForwardAndOpenOptions {
  readonly url: string;
  readonly target: RemoteSessionTarget;
  readonly tabId?: string | null;
  readonly leafId?: string | null;
  readonly openForwardFn?: typeof openRemoteLocalhostForward;
}

/**
 * Validates `url` as a strict loopback URL, opens (or deduplicates) an ephemeral local
 * port forward on the remote SSH or paired host, records it for the pane header chip,
 * and opens the rewritten `127.0.0.1:<localPort><path>` URL in a split Ferryx CEF tab.
 */
export async function forwardAndOpenRemoteLocalhostUrl(
  options: ForwardAndOpenOptions,
): Promise<RemoteLocalhostForwardInfo> {
  const parsed = parseRemoteLoopbackUrl(options.url);
  if (!parsed) {
    throw new Error("Only http(s) localhost, 127.0.0.1, or [::1] URLs with an explicit port can be forwarded.");
  }

  const openFn = options.openForwardFn ?? openRemoteLocalhostForward;
  const rawInfo = await openFn({
    hostKind: options.target.hostKind,
    hostId: options.target.hostId,
    workspaceId: options.target.workspaceId,
    url: parsed.originalUrl,
    sessionId: options.target.sessionId,
  });

  const localUrl = rawInfo.localUrl?.trim() || buildLocalForwardUrl(parsed, rawInfo.localPort);
  const info: RemoteLocalhostForwardInfo = {
    ...rawInfo,
    localUrl,
    originalUrl: rawInfo.originalUrl ?? parsed.originalUrl,
  };

  remoteLocalhostForwardStore.record(info, options.target.sessionKeys);

  await openForwardedUrlInSplitBrowser({
    url: info.localUrl,
    tabId: options.tabId,
    leafId: options.leafId,
  });

  return info;
}

/** Opens a rewritten local forward URL in a split Ferryx CEF browser tab (or built-in browser). */
export async function openForwardedUrlInSplitBrowser(options: {
  readonly url: string;
  readonly tabId?: string | null;
  readonly leafId?: string | null;
}): Promise<void> {
  if (splitBrowserForwardOpener) {
    await splitBrowserForwardOpener({
      url: options.url,
      tabId: options.tabId,
      leafId: options.leafId,
    });
  } else {
    await routeHttpLink(options.url, { source: "terminal", destination: "builtin" });
  }
}

/** Stops an active ephemeral forward via IPC and removes it from pane header state. */
export async function stopAndClearRemoteLocalhostForward(
  forward: Pick<RemoteLocalhostForwardInfo, "forwardId" | "hostKind">,
  stopForwardFn: typeof stopRemoteLocalhostForward = stopRemoteLocalhostForward,
): Promise<boolean> {
  const stopped = await stopForwardFn(forward.forwardId, forward.hostKind);
  remoteLocalhostForwardStore.remove(forward.forwardId);
  return stopped;
}
