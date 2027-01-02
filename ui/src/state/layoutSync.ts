import {
  type AgentProviderSession,
  type AgentProviderSessionKey,
  type FileTab,
  createBrowserPaneContent,
  createDagPaneContent,
  createFilePaneContent,
  createRemoteDesktopPaneContent,
  createTerminalPaneContent,
  isTerminalTab,
  type LayoutState,
  type PaneContent,
  type PaneContinuity,
  type PersistedWorkspaceSession,
  type RegisteredProject,
  type TabPaneLayout,
  type TerminalSession,
  type TerminalTab,
  type Worktree,
  type WorkspaceTab,
} from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import { canonicalSessionId } from "../lib/pairedSessionOwners";
import { isPairedProxySessionId, isPairedWorkspaceId, isPendingSshSessionId, isRemoteWorkspaceId } from "../lib/remoteProject";
import { isStandbyBackendSessionId } from "../lib/sessionLifecycle";
import type { MachineSession } from "../lib/pairedDaemonContracts";
import { tabName, wellFormed } from "../lib/wellFormedText";
import { isOwnerUnreached } from "../lib/workspaceView";
import { defaultContentForTab, withTabOrder } from "./layout";
import { clampRatio, collectLeafIds, type PaneDirection } from "./paneTree";

/** Leaf kinds the shared document may name; mirrors the Rust `SHARED_PANE_KINDS` contract. */
export const SHARED_PANE_KINDS = ["terminal", "browser", "file", "dag", "remoteDesktop"] as const;

/**
 * Compat: the retired Changes pane. A document an older window published may still name it as a
 * leaf `paneKind` or a tab `kind`; the decoder accepts it and drops that leaf or tab. Never written.
 */
const RETIRED_CHANGES_KIND = "changes";

export type SharedPaneKind = (typeof SHARED_PANE_KINDS)[number];

export function isSharedPaneKind(value: unknown): value is SharedPaneKind {
  return typeof value === "string" && (SHARED_PANE_KINDS as readonly string[]).includes(value);
}

/**
 * Additive, optional metadata a non-terminal leaf carries. A terminal leaf publishes none of
 * it, so a legacy `layoutSyncV1` reader sees exactly the two fields it always saw.
 * Names mirror the Rust `SharedPane::Leaf` camelCase fields.
 */
export type SharedPaneLeafMetadata = {
  paneKind?: SharedPaneKind;
  browserId?: string;
  url?: string;
  /** Workspace-relative POSIX path; never an absolute desktop path. */
  fileRelPath?: string;
  dagRunId?: string;
  hostId?: string;
};

/**
 * The agent conversation a terminal leaf shows: additive and optional, so a window that rebuilds
 * the pane from the document can resume or adopt that conversation even when the leaf's backend
 * no longer exists. Only the provider key and id travel; a launcher or transcript path never does.
 * Names mirror the Rust `SharedPane::Leaf` camelCase fields.
 */
export type SharedPaneAgentIdentity = {
  agentType?: string;
  providerSession?: { key: AgentProviderSessionKey; id: string };
};

/**
 * Wire document shared between a host workspace and its paired clients.
 * Camel case matches the Rust `SharedLayout`; view state (active tab, focus, scroll,
 * split mode) is deliberately absent - each window keeps its own.
 */
export type SharedPane =
  | ({ type: "leaf"; leafId: string; backendSessionId: string } & SharedPaneLeafMetadata & SharedPaneAgentIdentity)
  | {
      type: "split";
      direction: PaneDirection;
      ratio: number;
      first: SharedPane;
      second: SharedPane;
    };

export type SharedTab = {
  id: string;
  kind: string;
  label: string;
  pinned: boolean;
  /**
   * The name a person gave a terminal or file tab, beside its automatic `label`; empty once that name
   * was taken back. Absent where none was given, and from an owner that does not keep names yet: it
   * never means that a name was cleared.
   */
  customLabel?: string;
  /**
   * A person took the pin off. Without it a window or owner that still knows the pin cannot tell whether
   * who wrote a tab with other panes had seen it. Absent from older writers.
   */
  unpinned?: true;
  /** `null` for non-terminal tabs: only terminal tabs carry a pane tree. */
  paneTree: SharedPane | null;
  /** What a standalone (non-terminal) tab shows. Never part of `paneTree`, which older clients read as a terminal. */
  content?: SharedTabContent;
};

/** Mirrors the Rust `SharedTabContent`. A `paneKind` this build does not know is carried unchanged. */
export type SharedTabContent = {
  paneKind: string;
  url?: string;
  /** Workspace-relative POSIX path; never an absolute desktop path. */
  fileRelPath?: string;
  dagRunId?: string;
  hostId?: string;
};

export type SharedLayout = {
  workspaceId: string;
  /**
   * `main`, `wt:<slug>` or `ext:<16 hex>`; absent is the workspace-level document a legacy
   * client publishes and reads. Never a filesystem path.
   */
  worktreeKey?: string;
  revision: number;
  /**
   * New each time the owner starts a document it does not have, so that one begun again is told from
   * the one it dropped or lost, whatever their revisions. An older daemon does not send it.
   */
  startId?: string;
  tabs: SharedTab[];
};

/** Minimal structural session shape the converter needs; full `TerminalSession` satisfies it. */
export type LayoutSyncSession = {
  readonly id: string;
  readonly backendSessionId: string | null;
  /** The real backend a pane last showed, kept while it has none (exit, reconnect). */
  readonly lastBackendSessionId?: string | null;
  readonly agentType?: string | null;
  readonly providerSession?: AgentProviderSession | null;
  /** The owner's session id behind a paired proxy. */
  readonly ownerSessionId?: string | null;
};

/**
 * The backend session a pane stands for in the shared document. A pane that is between
 * backends (exited, reconnecting, rebinding) still names the session it last showed: an empty
 * leaf would make every other window drop that pane, so the existing session could never be
 * restored into it. A standby id names no host PTY and is never published.
 */
function publishedBackendSessionId(session: LayoutSyncSession | undefined): string {
  for (const id of [session?.backendSessionId, session?.lastBackendSessionId]) {
    if (id && !isStandbyBackendSessionId(id)) return id;
  }
  return "";
}

/** The local pane that shows, or last showed, a backend session. */
export function findFrontendSessionId(
  sessions: Readonly<Record<string, LayoutSyncSession | undefined>>,
  backendSessionId: string,
): string | null {
  let retained: string | null = null;
  for (const session of Object.values(sessions)) {
    if (!session) continue;
    // A pane minted for this host session keeps answering for it after it adopted a local proxy.
    if (session.backendSessionId === backendSessionId || session.ownerSessionId === backendSessionId
      || session.id === layoutSyncSessionId(backendSessionId)) return session.id;
    if (!retained && !session.backendSessionId && session.lastBackendSessionId === backendSessionId) retained = session.id;
  }
  return retained;
}

export type LayoutSyncSessions = Readonly<Record<string, LayoutSyncSession | undefined>>;

const MAX_SHARED_WORKTREE_KEY_BYTES = 4 + 128;
const MAX_SHARED_FILE_REL_PATH_BYTES = 512;
/** Mirrors the Rust layout validation bounds for a leaf's conversation identity. */
const MAX_SHARED_AGENT_TYPE_BYTES = 64;
const MAX_SHARED_PROVIDER_SESSION_ID_BYTES = 512;
/** Mirrors the Rust bounds on a standalone tab's content strings. */
const MAX_SHARED_URL_BYTES = 8 * 1024;
const MAX_SHARED_CONTENT_ID_BYTES = 512;
const SHARED_PROVIDER_SESSION_KEYS: readonly AgentProviderSessionKey[] = ["session_id", "conversation_id"];
const WORKTREE_SLUG_PATTERN = /^[A-Za-z0-9._-]{1,128}$/;

function utf8Length(value: string): number {
  return typeof TextEncoder === "function" ? new TextEncoder().encode(value).length : value.length;
}

/** Whether `key` is a bucket name the host's `validate_shared_worktree_key` accepts. */
export function isValidSharedWorktreeKey(key: string): boolean {
  if (key === "main") return true;
  if (!key || utf8Length(key) > MAX_SHARED_WORKTREE_KEY_BYTES) return false;
  if (key.startsWith("wt:")) {
    const slug = key.slice(3);
    return WORKTREE_SLUG_PATTERN.test(slug) && !slug.includes("..");
  }
  if (key.startsWith("ext:")) return /^[0-9a-f]{16,64}$/.test(key.slice(4));
  return false;
}

/** Whether `path` is the workspace-relative POSIX path the host accepts for a `file` leaf. */
export function isValidSharedFileRelPath(path: string): boolean {
  if (!path || utf8Length(path) > MAX_SHARED_FILE_REL_PATH_BYTES) return false;
  if (path.startsWith("/") || path.includes("\\")) return false;
  for (const character of path) {
    const code = character.codePointAt(0) ?? 0;
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) return false;
  }
  if (path.split("/").some((segment) => segment === "..")) return false;
  return !/^[A-Za-z]:/.test(path);
}

/**
 * Path canonicalisation used only to derive a wire key. Mirrors `workspaceStore.canonicalWorktreeKey`
 * but stays local: this module is imported by the transport layer, which the store itself imports.
 */
function canonicalWirePath(path: string): string {
  if (!path) return "";
  if (/^\\\\\?\\/.test(path) || /^[a-zA-Z]:[\\/]/.test(path)) return comparableWindowsPath(path);
  return path.replace(/\/+$/, "");
}

/** One spelling of a Windows path: no `\\?\` prefix, forward slashes, lower case. */
function comparableWindowsPath(path: string): string {
  return path
    .replace(/\\/g, "/")
    .replace(/^\/\/\?\/UNC\//i, "//")
    .replace(/^\/\/\?\//, "")
    .replace(/\/+$/, "")
    .toLowerCase();
}

/** Canonical form used to key local `worktreeLayouts` entries; never published. */
export function canonicalWorktreeLayoutKey(path: string): string {
  return canonicalWirePath(path);
}

/** The existing `worktreeLayouts` key for `path`, or `path` itself when none is stored yet. */
export function worktreeLayoutKey(
  layouts: Record<string, LayoutState> | undefined,
  path: string,
): string {
  const canonical = canonicalWorktreeLayoutKey(path);
  for (const stored of Object.keys(layouts ?? {})) {
    if (canonicalWorktreeLayoutKey(stored) === canonical) return stored;
  }
  return path;
}

/** 32-bit FNV-1a; two seeded passes give a 64-bit digest without BigInt. */
function fnv1a32(text: string, seed: number): number {
  let hash = seed >>> 0;
  for (let index = 0; index < text.length; index += 1) {
    hash = (hash ^ text.charCodeAt(index)) >>> 0;
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash >>> 0;
}

/** Deterministic 16 lowercase hex characters for a worktree path: `[0-9a-f]{16}`. */
export function worktreePathDigest(path: string): string {
  const canonical = canonicalWirePath(path);
  const high = fnv1a32(canonical, 0x811c9dc5).toString(16).padStart(8, "0");
  const low = fnv1a32(canonical, 0x9e3779b9).toString(16).padStart(8, "0");
  return high + low;
}

/** The id a project has at the machine that owns it, which also names the folder of its worktrees. */
export function ownerWorkspaceId(project: Pick<RegisteredProject, "workspaceId" | "remoteWorkspaceId"> | undefined): string | undefined {
  return project?.remoteWorkspaceId ?? project?.workspaceId;
}

/** The folder that holds the worktrees of the project `workspaceId`. */
const worktreeFolder = (workspaceId: string | undefined) =>
  workspaceId?.startsWith("ssh:") ? `ssh-${workspaceId.slice(4, 16)}` : workspaceId;

/** The slug of `path` when it is where the project `workspaceId` keeps a worktree of that slug. */
function ownSlug(path: string, workspaceId: string | undefined): string | undefined {
  const parts = path.split(/[\\/]/);
  const start = Math.max(parts.lastIndexOf(".ferryx-worktrees"), parts.lastIndexOf(".orca-worktrees"));
  const below = start < 0 ? [] : parts.slice(start + 1).filter(Boolean);
  return below.length === 2 && below[0] === worktreeFolder(workspaceId) ? below[1] : undefined;
}

/** The `worktreeKey` a document is bucketed under, or `undefined` for the workspace-level
 * document. Mirrors `worktree_layout_key` of `worktree_naming.rs`: the main checkout is `main`, a
 * worktree in the folder of its own project `wt:<slug>`, and every other one a digest of its path. That
 * includes a folder that another project id left behind, which can have the same slug, and a slug that a
 * key cannot hold. A digest keeps the path on the machine. `workspaceId` is the project's id at its
 * owner (`ownerWorkspaceId`); the owner gives an identity only to a worktree in its own folder.
 */
export function wireWorktreeKey(
  worktree: Pick<Worktree, "identity" | "path"> | undefined,
  repoRoot: string | null | undefined,
  workspaceId: string | undefined,
): string | undefined {
  const isSafe = (slug: string | undefined) => typeof slug === "string" && WORKTREE_SLUG_PATTERN.test(slug) && !slug.includes("..");
  const named = worktree?.identity?.slug;
  if (isSafe(named)) return `wt:${named}`;
  const path = worktree?.path;
  if (typeof path !== "string" || !path) return undefined;
  if (path === "." || (typeof repoRoot === "string" && repoRoot !== ""
    && (isSameWorktreePath(path, repoRoot) || canonicalWirePath(path) === canonicalWirePath(repoRoot)))) return "main";
  const slug = ownSlug(path, workspaceId);
  if (isSafe(slug)) return `wt:${slug}`;
  return `ext:${worktreePathDigest(path)}`;
}

/**
 * The workspace-relative POSIX path a `file` leaf may publish, or `undefined` when the path is
 * absolute and outside the workspace (a desktop path must never reach the document).
 */
export function sharedFileRelPath(path: string, workspaceRoot?: string | null): string | undefined {
  if (!path) return undefined;
  const target = path.replace(/\\/g, "/");
  const isAbsolute = target.startsWith("/") || /^[A-Za-z]:\//.test(target);
  if (!isAbsolute) {
    const relative = target.replace(/^\.\//, "");
    return isValidSharedFileRelPath(relative) ? relative : undefined;
  }
  if (typeof workspaceRoot !== "string" || !workspaceRoot) return undefined;
  const root = workspaceRoot.replace(/\\/g, "/").replace(/\/+$/, "");
  if (!root) return undefined;
  const caseInsensitive = /^[A-Za-z]:/.test(root);
  const comparableRoot = caseInsensitive ? root.toLowerCase() : root;
  const comparableTarget = caseInsensitive ? target.toLowerCase() : target;
  if (!comparableTarget.startsWith(`${comparableRoot}/`)) return undefined;
  const relative = target.slice(root.length + 1);
  return isValidSharedFileRelPath(relative) ? relative : undefined;
}

/** u64 revisions arrive as JSON numbers from Tauri and as decimal strings from the machine API. */
export function toRevision(value: unknown): number | null {
  if (typeof value === "number" && Number.isSafeInteger(value) && value >= 0) return value;
  if (typeof value === "string" && /^(0|[1-9][0-9]*)$/.test(value)) {
    const parsed = Number(value);
    return Number.isSafeInteger(parsed) ? parsed : null;
  }
  return null;
}

/**
 * Strips view state from a workspace layout: leaf kind/view, active/focused leaf, tab
 * groups and the active tab all stay local. A leaf becomes the backend session it shows.
 */
export function toSharedLayout(
  workspaceLayout: LayoutState,
  sessions: LayoutSyncSessions,
  backendForLeaf?: (frontendSessionId: string) => string | null,
  /** Root a `file` leaf's absolute path is made relative to; omitted leaves `fileRelPath` out. */
  workspaceRoot?: string | null,
): SharedTab[] {
  const resolveBackend = (frontendSessionId: string): string => {
    const explicit = backendForLeaf?.(frontendSessionId);
    if (typeof explicit === "string") return explicit;
    return publishedBackendSessionId(sessions[frontendSessionId]);
  };
  const resolveLeaf = (frontendSessionId: string) => ({
    backendSessionId: resolveBackend(frontendSessionId),
    ...sharedAgentIdentity(sessions[frontendSessionId]),
  });
  // The owner would refuse the whole document over half a character in any of its texts.
  return wellFormed(workspaceLayout.tabs.map((tab): SharedTab => {
    const base = {
      id: tab.id,
      kind: tab.kind ?? "terminal",
      label: tab.label,
      pinned: tab.pinned === true,
      // As long as the saved session keeps it.
      ...((isTerminalTab(tab) || tab.kind === "file") && tab.customLabel ? { customLabel: tabName(tab.customLabel) } : {}),
    };
    if (!isTerminalTab(tab)) {
      const content = sharedTabContent(tab, workspaceRoot);
      return { ...base, paneTree: null, ...(content ? { content } : {}) };
    }
    const tabLayout = workspaceLayout.layoutsByTabId?.[tab.id];
    if (!tabLayout) return { ...base, paneTree: null };
    return {
      ...base,
      paneTree: toSharedPane(tabLayout.root, tabLayout.sessionIdsByLeafId, tabLayout.contentsByLeafId, resolveLeaf, workspaceRoot),
    };
  }));
}

/**
 * A page address as the document stores it: without credentials, token parameters or a fragment
 * when it carries any of those, and otherwise exactly as written.
 */
export function sharedUrl(url: string): string {
  const hash = url.indexOf("#");
  const page = hash < 0 ? url : url.slice(0, hash);
  const fragment = hash < 0 ? "" : url.slice(hash);
  let kept = page;
  try {
    const parsed = new URL(page);
    // `code` alone is an ordinary page parameter; with `state` the address is an OAuth callback.
    const callback = parsed.searchParams.has("code") && parsed.searchParams.has("state");
    const secret = [...parsed.searchParams.keys()].filter((name) =>
      SECRET_PAGE_PARAMS.has(name.toLowerCase()) || (callback && name === "code"));
    if (secret.length > 0 || parsed.username || parsed.password) {
      parsed.username = "";
      parsed.password = "";
      for (const name of secret) parsed.searchParams.delete(name);
      kept = parsed.toString();
    }
  } catch {
    // Not an absolute URL: it carries no parameters this can name.
  }
  // A plain route stays; a fragment that carries a token goes whole.
  const secretFragment = SECRET_FRAGMENT.test(fragment) || (/[#&?]code=/i.test(fragment) && /[#&?]state=/i.test(fragment));
  return secretFragment ? kept : kept + fragment;
}

const SECRET_PAGE_PARAMS = new Set([
  "token", "ticket", "pin", "access_token", "auth_token", "jwt", "id_token", "refresh_token",
  "client_secret", "api_key", "apikey", "password", "secret", "sig", "signature",
  "x-amz-signature", "x-amz-security-token",
]);

const SECRET_FRAGMENT = /[#&?;/](token|ticket|pin|access_token|auth_token|jwt|id_token|refresh_token|client_secret|api_key|apikey|password|secret|sig|signature)=|\/\/[^/]*:[^/]*@/i;

/** The owner refuses a whole put beyond these; mirrors the Rust layout validation. */
function fitsOwnerLimits(tabs: SharedTab[]): boolean {
  const depth = (pane: SharedPane): number =>
    pane.type === "leaf" ? 1 : 1 + Math.max(depth(pane.first), depth(pane.second));
  return tabs.length <= 128
    && tabs.every((tab) => !tab.paneTree || (paneLeaves(tab.paneTree).length <= 32 && depth(tab.paneTree) <= 16));
}

/** The host refuses a whole put over one content string outside these bounds. */
function fitsContent(value: string, maxBytes: number): boolean {
  return utf8Length(value) <= maxBytes && !/[\u0000-\u001f\u007f-\u009f]/.test(value);
}

/** What a standalone tab publishes, or `null` when nothing about it can travel to another machine. */
function sharedTabContent(
  tab: Exclude<WorkspaceTab, TerminalTab>,
  workspaceRoot?: string | null,
): SharedTabContent | null {
  if (tab.kind === "browser") {
    const url = nonEmpty(tab.url);
    // `file:` names a path on this machine and `data:` carries file contents.
    if (!url || /^(file|data|javascript):/i.test(url) || !fitsContent(url, MAX_SHARED_URL_BYTES)) return null;
    return { paneKind: "browser", url: sharedUrl(url) };
  }
  if (tab.kind === "file") {
    // A remote preview's `path` is this machine's cached copy; the origin names the workspace file.
    const fileRelPath = sharedFileRelPath(tab.remote?.path ?? tab.path, workspaceRoot);
    return fileRelPath ? { paneKind: "file", fileRelPath } : null;
  }
  if (tab.kind === "remoteDesktop") {
    const hostId = nonEmpty(tab.hostId);
    return hostId && fitsContent(hostId, MAX_SHARED_CONTENT_ID_BYTES) ? { paneKind: "remoteDesktop", hostId } : null;
  }
  return null;
}

/** `tab` under the name the document gives it. A document without one says nothing about the name here. */
function withSharedName<Tab extends TerminalTab | FileTab>(tab: Tab, { customLabel }: SharedTab): Tab {
  if (customLabel === undefined || customLabel === (tab.customLabel ?? "")) return tab;
  const { customLabel: _replaced, ...unnamed } = tab;
  return (customLabel ? { ...unnamed, customLabel } : unnamed) as Tab;
}

/** A tab this window has never shown, built from its content; `null` when it cannot be shown here. */
function rebuildStandaloneTab(sharedTab: SharedTab, options: ApplySharedLayoutOptions): WorkspaceTab | null {
  const content = sharedTab.content;
  if (!content || content.paneKind !== sharedTab.kind) return null;
  const base = { id: sharedTab.id, label: sharedTab.label || sharedTab.id, pinned: sharedTab.pinned ? true : undefined };
  if (content.paneKind === "browser" && content.url) {
    // Derived from the tab id, so applying the document again names the same browser session.
    const browserId = `browser-shared-${sharedTab.id.replace(/[^A-Za-z0-9_-]/g, "-")}`;
    return { ...base, kind: "browser", browserId, url: content.url };
  }
  if (content.paneKind === "file" && content.fileRelPath && options.workspaceRoot) {
    const path = joinWorkspacePath(options.workspaceRoot, content.fileRelPath);
    const workspaceId = options.workspaceId ?? null;
    const remote = workspaceId && (isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId))
      ? { workspaceId, path, sessionId: null }
      : undefined;
    return withSharedName({
      ...base, kind: "file", path, backendSessionId: "", line: null, col: null,
      workspaceId, previewId: sharedTab.id, ...(remote ? { remote } : {}),
    }, sharedTab);
  }
  if (content.paneKind === "remoteDesktop" && content.hostId) {
    return { ...base, kind: "remoteDesktop", hostId: content.hostId, sessionId: "" };
  }
  return null;
}

/** Whether this window can show a document tab without a pane tree that it has no tab for. */
export function canShowSharedTab(tab: SharedTab, options: ApplySharedLayoutOptions): boolean {
  return rebuildStandaloneTab(tab, options) !== null;
}

/** `tab` showing what the document names, keeping its id and live objects; `null` when nothing applies. */
function followContent(tab: WorkspaceTab, sharedTab: SharedTab, options: ApplySharedLayoutOptions): WorkspaceTab | null {
  const content = sharedTab.content;
  if (!content || content.paneKind !== tab.kind) return null;
  if (tab.kind === "browser") return content.url ? { ...tab, url: content.url } : null;
  if (tab.kind === "remoteDesktop") return content.hostId ? { ...tab, hostId: content.hostId } : null;
  if (tab.kind === "file") {
    const rebuilt = rebuildStandaloneTab(sharedTab, options);
    if (rebuilt?.kind !== "file") return null;
    return { ...tab, path: rebuilt.path, remote: rebuilt.remote, line: null, col: null };
  }
  return null;
}

/** A document tab this window does not show, with the position it had. */
export type UnshownSharedTab = { index: number; tab: SharedTab };

const tabIdsOf = (tabs: readonly { id: string }[]): string[] => tabs.map((tab) => tab.id);

/**
 * The fewest ids of `to` whose moves turn the order of `from` into that of `to`; ids in only one are
 * ignored. Where several answers are as short, the tabs with the lowest `rankOf` (0 to 3) moved.
 */
function movedIds(from: readonly string[], to: readonly string[], rankOf: (id: string) => number = () => 1): Set<string> {
  const common = to.filter((id) => from.includes(id));
  const places = common.map((id) => from.indexOf(id));
  // The longest run of ids that kept their order, by where it ends: those stayed, the rest moved.
  type Run = { ids: string[]; weight: number };
  const runs: Run[] = [];
  const weightOf = (id: string) => 4 * common.length + rankOf(id);
  let kept: Run = { ids: [], weight: 0 };
  common.forEach((id, index) => {
    let run: Run = { ids: [], weight: 0 };
    for (let before = 0; before < index; before += 1) {
      if (places[before] < places[index] && runs[before].weight > run.weight) run = runs[before];
    }
    runs.push({ ids: [...run.ids, id], weight: run.weight + weightOf(id) });
    if (runs[index].weight > kept.weight) kept = runs[index];
  });
  const stayed = new Set(kept.ids);
  return new Set(common.filter((id) => !stayed.has(id)));
}

/** Where `sequence[index]` goes in `target`: beside its nearest neighbour there, the one before it first. */
function slotFor(
  target: readonly string[], sequence: readonly string[], index: number, skip: ReadonlySet<string> = new Set(),
): number {
  const find = (id: string) => (skip.has(id) ? -1 : target.indexOf(id));
  for (let before = index - 1; before >= 0; before -= 1) {
    const at = find(sequence[before]);
    if (at >= 0) return at + 1;
  }
  for (let after = index + 1; after < sequence.length; after += 1) {
    const at = find(sequence[after]);
    if (at >= 0) return at;
  }
  return target.length;
}

/** The ids of `moved`, as `movedIds` found them, that may have stayed, and those that may have moved in their place. */
function maybeMovedIds(
  from: readonly string[], to: readonly string[], moved: ReadonlySet<string>, rankOf: (id: string) => number = () => 1,
): Set<string> {
  if (moved.size === 0) return new Set();
  const isMoved = (id: string, by: number) => movedIds(from, to, (other) => rankOf(other) + (other === id ? by : 0)).has(id);
  return new Set(to.filter((id) => from.includes(id) && isMoved(id, -0.001) && !isMoved(id, 0.001)));
}

/**
 * `movedHere` (see `LayoutSyncMemory`) after the order `from` became `to`. Of two that changed places, each
 * that the document has no place for yet counts as moved: it goes where it is here.
 */
function withMoves(movedHere: readonly string[], from: readonly string[], to: readonly string[], hasPlace: (id: string) => boolean = () => true): readonly string[] {
  const moved = movedIds(from, to, (id) => (hasPlace(id) ? 1 : 0));
  const unsure = maybeMovedIds(from, to, moved);
  const sure = to.filter((id) => (unsure.has(id) ? !hasPlace(id) : moved.has(id)) && !movedHere.includes(id));
  return sure.length > 0 ? [...movedHere, ...sure] : movedHere;
}

/**
 * Where `sequence[index]` agrees with the places of most ids of `target`, `strays` counting half; of
 * several, the one closest to where it was among them, `old`; without one, the one at the closest neighbour
 * in `sequence` that is no sure stray, the one before it first.
 */
function bestSlot(
  target: readonly string[], sequence: readonly string[], index: number, strays: ReadonlySet<string>, unsure: ReadonlySet<string>, old?: number,
): number {
  const distance = (id: string) => sequence.indexOf(id) - index;
  const [closest] = old !== undefined ? [] : target.filter((id) => sequence.includes(id) && (!strays.has(id) || unsure.has(id)))
    .sort((left, right) => Math.abs(distance(left)) - Math.abs(distance(right)) || distance(left) - distance(right));
  const near = closest === undefined ? old ?? target.length : target.indexOf(closest) + (distance(closest) < 0 ? 1 : 0);
  let cost = 0;
  let best = { at: 0, cost };
  target.forEach((id, position) => {
    const place = sequence.indexOf(id);
    if (place >= 0) cost += (strays.has(id) ? 1 : 2) * (place < index ? -1 : 1);
    const at = position + 1;
    if (cost < best.cost || (cost === best.cost && Math.abs(at - near) < Math.abs(best.at - near))) best = { at, cost };
  });
  return best.at;
}

/** `order` with the ids of `sequence` in that sequence, moving as few as possible. */
function inSequence(order: readonly string[], sequence: readonly string[], likely: string | null = null): string[] {
  const moved = movedIds(order, sequence, (id) => (id === likely ? 0 : 1));
  const next = order.filter((id) => !moved.has(id));
  if (!sequence.some((id) => next.includes(id))) return next;
  sequence.forEach((id, index) => {
    if (!next.includes(id)) next.splice(slotFor(next, sequence, index), 0, id);
  });
  return next;
}

/**
 * The tabs of a window in the order of the document it shows last (`reference`), changed only where
 * one of its groups holds them otherwise. How the groups lie side by side is this window's own view
 * and never reads as a move. `active` tells which tab was dragged where the groups alone do not: a
 * tab dropped in another group becomes the active one.
 */
export function inDocumentOrder(
  tabs: SharedTab[], groups: readonly (readonly string[])[], reference: readonly string[], active: string | null = null,
): SharedTab[] {
  const byId = new Map(tabs.map((tab) => [tab.id, tab]));
  let order = [...new Set(reference)].filter((id) => byId.has(id));
  for (const group of groups) order = inSequence(order, group.filter((id) => byId.has(id)), active);
  // Left are the tabs of groups the document names nothing of.
  const shown = tabIdsOf(tabs);
  shown.forEach((id, index) => {
    if (!order.includes(id)) order.splice(slotFor(order, shown, index), 0, id);
  });
  return order.flatMap((id) => byId.get(id) ?? []);
}

/** The tree-less tabs of `doc` that `layout` has no tab for; the window publishes them back unchanged. */
export function unshownSharedTabs(doc: SharedLayout, layout: LayoutState): UnshownSharedTab[] {
  const shown = new Set(layout.tabs.map((tab) => tab.id));
  return doc.tabs.flatMap((tab, index) => (!tab.paneTree && !shown.has(tab.id) ? [{ index, tab }] : []));
}

export function withUnshownTabs(tabs: SharedTab[], unshown: readonly UnshownSharedTab[]): SharedTab[] {
  if (unshown.length === 0) return tabs;
  const merged = [...tabs];
  for (const { index, tab } of unshown) {
    if (!merged.some((candidate) => candidate.id === tab.id)) merged.splice(Math.min(index, merged.length), 0, tab);
  }
  return merged;
}

function toSharedPane(
  node: TabPaneLayout["root"],
  sessionIdsByLeafId: Record<string, string>,
  contentsByLeafId: Record<string, PaneContent> | undefined,
  resolveLeaf: (frontendSessionId: string) => { backendSessionId: string } & SharedPaneAgentIdentity,
  workspaceRoot?: string | null,
): SharedPane {
  if (node.type === "leaf") {
    const metadata = sharedLeafMetadata(contentsByLeafId?.[node.leafId], workspaceRoot);
    if (metadata) return { type: "leaf", leafId: node.leafId, backendSessionId: "", ...metadata };
    const frontendSessionId = sessionIdsByLeafId[node.leafId] ?? "";
    return frontendSessionId
      ? { type: "leaf", leafId: node.leafId, ...resolveLeaf(frontendSessionId) }
      : { type: "leaf", leafId: node.leafId, backendSessionId: "" };
  }
  return {
    type: "split",
    direction: node.direction,
    ratio: clampRatio(node.ratio),
    first: toSharedPane(node.first, sessionIdsByLeafId, contentsByLeafId, resolveLeaf, workspaceRoot),
    second: toSharedPane(node.second, sessionIdsByLeafId, contentsByLeafId, resolveLeaf, workspaceRoot),
  };
}

function isValidSharedAgentType(value: string): boolean {
  return value !== "" && utf8Length(value) <= MAX_SHARED_AGENT_TYPE_BYTES && !hasControlCharacter(value);
}

function isValidSharedProviderSessionId(value: string): boolean {
  return value !== "" && utf8Length(value) <= MAX_SHARED_PROVIDER_SESSION_ID_BYTES && !hasControlCharacter(value);
}

function hasControlCharacter(value: string): boolean {
  for (const character of value) {
    const code = character.codePointAt(0) ?? 0;
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) return true;
  }
  return false;
}

/** The conversation identity a terminal leaf publishes: the key and id only, never a path. */
function sharedAgentIdentity(session: LayoutSyncSession | undefined): SharedPaneAgentIdentity {
  const agentType = session?.agentType?.trim();
  const provider = session?.providerSession;
  return {
    ...(agentType && isValidSharedAgentType(agentType) ? { agentType } : {}),
    ...(provider && SHARED_PROVIDER_SESSION_KEYS.includes(provider.key) && isValidSharedProviderSessionId(provider.id)
      ? { providerSession: { key: provider.key, id: provider.id } }
      : {}),
  };
}

/** The identity fields a pane minted for `leaf` starts with, so it can resume its conversation. */
export function leafAgentIdentity(leaf: SharedLeaf | undefined): Pick<TerminalSession, "agentType" | "providerSession"> {
  return {
    ...(leaf?.agentType ? { agentType: leaf.agentType } : {}),
    ...(leaf?.providerSession ? { providerSession: { key: leaf.providerSession.key, id: leaf.providerSession.id } } : {}),
  };
}

function nonEmpty(value: unknown): string | undefined {
  return typeof value === "string" && value !== "" ? value : undefined;
}

/** Metadata for a non-terminal leaf; `null` means "publish a plain terminal leaf". */
function sharedLeafMetadata(
  content: PaneContent | undefined,
  workspaceRoot?: string | null,
): SharedPaneLeafMetadata | null {
  if (!content || content.kind === "terminal") return null;
  if (content.kind === "browser") {
    const browserId = nonEmpty(content.browser?.browserId ?? content.browserId);
    const url = nonEmpty(content.browser?.url ?? content.url);
    return { paneKind: "browser", ...(browserId ? { browserId } : {}), ...(url ? { url: sharedUrl(url) } : {}) };
  }
  if (content.kind === "file") {
    const fileRelPath = sharedFileRelPath(content.path, workspaceRoot);
    return { paneKind: "file", ...(fileRelPath ? { fileRelPath } : {}) };
  }
  if (content.kind === "remoteDesktop") {
    const hostId = nonEmpty(content.hostId);
    return { paneKind: "remoteDesktop", ...(hostId ? { hostId } : {}) };
  }
  if (content.kind === "dag") {
    const dagRunId = nonEmpty(content.dag?.runId ?? content.runId);
    return { paneKind: "dag", ...(dagRunId ? { dagRunId } : {}) };
  }
  return null;
}

export type ApplySharedLayoutResult = {
  layout: LayoutState;
  /** Leaves whose backend session has no local proxy yet; the caller attaches them. */
  unattachedBackendSessionIds: string[];
};

export type SharedLeaf = Extract<SharedPane, { type: "leaf" }>;

/** Resolves a terminal leaf's backend session to a local frontend session; `leaf` names it. */
export type ResolveLayoutSession = (backendSessionId: string, leaf: SharedLeaf) => string | null;

export function forEachSharedLeaf(node: SharedPane, visit: (leaf: SharedLeaf) => void): void {
  if (node.type === "leaf") {
    visit(node);
    return;
  }
  forEachSharedLeaf(node.first, visit);
  forEachSharedLeaf(node.second, visit);
}

/**
 * The local session each leaf of `doc` shows here now. Tabs may reuse one another's leaf ids (every
 * new tab starts with the same one), so a leaf is only ever looked up within its own tab.
 */
export function sessionsShownAt(layout: LayoutState, doc: SharedLayout): Map<SharedLeaf, string> {
  const shown = new Map<SharedLeaf, string>();
  for (const tab of doc.tabs) {
    const sessionIds = layout.layoutsByTabId?.[tab.id]?.sessionIdsByLeafId;
    if (!tab.paneTree || !sessionIds) continue;
    forEachSharedLeaf(tab.paneTree, (leaf) => {
      const sessionId = sessionIds[leaf.leafId];
      if (sessionId) shown.set(leaf, sessionId);
    });
  }
  return shown;
}

/**
 * The resolver a document is applied with. A leaf resolves to the local pane showing its backend;
 * failing that, to the local pane already holding the conversation it names (a remote daemon
 * restart re-spawns conversations under new backend ids, so the leaf's id may be dead); failing
 * that, `mint` creates a pane for it.
 *
 * One conversation never binds two leaves: a pane another leaf of the document resolves to by
 * backend, a pane an earlier leaf already took, and a pane the local layout shows under a
 * different leaf are all skipped, and the leaf gets a minted pane instead.
 */
export function createLeafSessionResolver(
  sessions: LayoutSyncSessions,
  layout: LayoutState,
  doc: SharedLayout,
  mint: (backendSessionId: string, leaf: SharedLeaf) => string,
): ResolveLayoutSession {
  const claimed = new Set<string>();
  for (const tab of doc.tabs) {
    if (!tab.paneTree) continue;
    forEachSharedLeaf(tab.paneTree, (leaf) => {
      const known = leaf.backendSessionId ? findFrontendSessionId(sessions, leaf.backendSessionId) : null;
      if (known) claimed.add(known);
    });
  }
  const shownAt = sessionsShownAt(layout, doc);
  const paneCount = new Map<string, number>();
  for (const tabLayout of Object.values(layout.layoutsByTabId ?? {})) {
    for (const sessionId of Object.values(tabLayout?.sessionIdsByLeafId ?? {})) {
      if (sessionId) paneCount.set(sessionId, (paneCount.get(sessionId) ?? 0) + 1);
    }
  }
  const holderOf = (leaf: SharedLeaf): string | null => {
    const wanted = leaf.providerSession;
    if (!wanted) return null;
    for (const session of Object.values(sessions)) {
      if (!session || claimed.has(session.id)) continue;
      // A leaf that waited for its session is rebuilt under the pane id it now has.
      if (isPendingSshSessionId(session.backendSessionId)) continue;
      if (session.providerSession?.key !== wanted.key || session.providerSession.id !== wanted.id) continue;
      if ((paneCount.get(session.id) ?? 0) > (shownAt.get(leaf) === session.id ? 1 : 0)) continue;
      return session.id;
    }
    return null;
  };
  return (backendSessionId, leaf) => {
    const known = findFrontendSessionId(sessions, backendSessionId);
    if (known) return known;
    const resolved = holderOf(leaf) ?? mint(backendSessionId, leaf);
    claimed.add(resolved);
    return resolved;
  };
}

/** Joins a workspace-relative POSIX path onto its root, so a restored `file` pane can open it. */
function joinWorkspacePath(root: string | null | undefined, relative: string): string {
  if (!relative || !root) return relative;
  const separator = /^[A-Za-z]:[\\/]|\\/.test(root) && !root.includes("/") ? "\\" : "/";
  return `${root.replace(/[\\/]+$/, "")}${separator}${separator === "\\" ? relative.replace(/\//g, "\\") : relative}`;
}

/** Where a rebuilt document lands: the workspace root turns a `file` leaf's relative path back into one. */
export type ApplySharedLayoutOptions = {
  workspaceRoot?: string | null;
  /** The local workspace id; a remote one makes a rebuilt `file` tab fetch from its host. */
  workspaceId?: string | null;
  /** Existing standalone tabs that take the document's content; see `createStandaloneFollow`. */
  follow?: ReadonlySet<string>;
};

/**
 * Rebuilds local tabs and pane trees from a shared document. Leaves keep the frontend
 * session (and content object) that already shows the same backend session, so applying an
 * unrelated remote change never rewires live panes. `activeTabId` stays local when its tab
 * still exists.
 */
export function applySharedLayout(
  currentLayout: LayoutState,
  doc: SharedLayout,
  resolveSession: ResolveLayoutSession,
  options: ApplySharedLayoutOptions = {},
): ApplySharedLayoutResult {
  const reuse = indexLocalLeaves(currentLayout);
  const unattached = new Set<string>();
  const existingTabs = new Map(currentLayout.tabs.map((tab) => [tab.id, tab]));
  const tabs: WorkspaceTab[] = [];
  const layoutsByTabId: Record<string, TabPaneLayout> = {};

  for (const sharedTab of doc.tabs) {
    const existing = existingTabs.get(sharedTab.id);
    if (!sharedTab.paneTree) {
      // A tab already present keeps its live local objects; a new one is built from its content.
      if (!existing) {
        const rebuilt = rebuildStandaloneTab(sharedTab, options);
        if (rebuilt) tabs.push(rebuilt);
        continue;
      }
      if (isTerminalTab(existing)) continue;
      let existingLayout = currentLayout.layoutsByTabId?.[sharedTab.id];
      const labelled: WorkspaceTab = { ...existing, label: sharedTab.label || existing.label, pinned: sharedTab.pinned || undefined };
      const kept = labelled.kind === "file" ? withSharedName(labelled, sharedTab) : labelled;
      const followed = options.follow?.has(sharedTab.id) ? followContent(kept, sharedTab, options) : null;
      if (followed && existingLayout?.contentsByLeafId) {
        existingLayout = {
          ...existingLayout,
          contentsByLeafId: Object.fromEntries(Object.entries(existingLayout.contentsByLeafId).map(
            ([leafId, content]) => [leafId, content.kind === followed.kind ? defaultContentForTab(followed) : content],
          )),
        };
      }
      tabs.push(followed ?? kept);
      if (existingLayout) layoutsByTabId[sharedTab.id] = existingLayout;
      continue;
    }
    const tabLayout = rebuildPaneLayout(sharedTab.paneTree, reuse, resolveSession, unattached,
      currentLayout.layoutsByTabId?.[sharedTab.id], options.workspaceRoot);
    layoutsByTabId[sharedTab.id] = tabLayout;
    tabs.push(rebuildTab(existing, sharedTab, tabLayout, currentLayout.layoutsByTabId?.[sharedTab.id]));
  }

  const activeTabId = currentLayout.activeTabId && tabs.some((tab) => tab.id === currentLayout.activeTabId)
    ? currentLayout.activeTabId
    : tabs[0]?.id ?? null;

  // Which group holds a tab is view state too, so it stays local: normalizing prunes any group entry
  // whose tab left the document, and a workspace that never had groups stays on its default. The
  // order of the tabs is the document's.
  const layout = withTabOrder({
    tabs,
    activeTabId,
    layoutsByTabId,
    returnTabIdByTabId: currentLayout.returnTabIdByTabId,
    tabGroups: currentLayout.tabGroups,
    tabGroupLayout: currentLayout.tabGroupLayout,
    focusedGroupId: currentLayout.focusedGroupId,
  }, doc.tabs.map((tab) => tab.id));

  return { layout, unattachedBackendSessionIds: [...unattached] };
}

/** The part of a workspace state the converters read and write; `WorkspaceState` satisfies it. */
export type LayoutSyncState = {
  workspaceId?: string;
  sessions: Record<string, TerminalSession>;
  layout: LayoutState;
};

/**
 * Frontend session minted for a leaf this window has never shown. It carries only the host
 * backend identity, so the ordinary attach/retry admission adopts it - the pane is never
 * created by the sync path and no host PTY is ever spawned from it.
 */
export function layoutSyncSessionId(backendSessionId: string): string {
  return `layout-sync:${backendSessionId}`;
}

/** A pane for a leaf this window has never shown; the caller fills in the host's details. */
export function detachedLayoutSession(workspaceId: string, backendSessionId: string, leaf?: SharedLeaf): TerminalSession {
  return {
    id: layoutSyncSessionId(backendSessionId),
    cwd: "",
    workspaceId,
    worktree: null,
    backendSessionId,
    lifecycle: "starting",
    processState: "standby",
    ...leafAgentIdentity(leaf),
  };
}

/**
 * Applies a document to a whole workspace state. A leaf whose backend session this window has
 * no record of mints a detached one, so the layout can always be rebuilt; nothing is spawned.
 */
export function applySharedLayoutToState<T extends LayoutSyncState>(
  state: T,
  doc: SharedLayout,
): { state: T; mintedSessions: TerminalSession[]; unattachedBackendSessionIds: string[] } {
  const workspaceId = state.workspaceId ?? doc.workspaceId;
  const minted = new Map<string, TerminalSession>();
  const resolveSession = createLeafSessionResolver(state.sessions, state.layout, doc, (backendSessionId, leaf) => {
    const session = detachedLayoutSession(workspaceId, backendSessionId, leaf);
    minted.set(session.id, session);
    return session.id;
  });
  const { layout, unattachedBackendSessionIds } = applySharedLayout(state.layout, doc, resolveSession);
  const sessions = minted.size === 0
    ? state.sessions
    : { ...state.sessions, ...Object.fromEntries(minted) };
  return {
    state: { ...state, layout, sessions } as T,
    mintedSessions: [...minted.values()],
    unattachedBackendSessionIds,
  };
}

type ReusableLeaf = { sessionId: string; content?: PaneContent };

/** Existing local leaves keyed by frontend session id: a remote leaf that resolves to the
 * same frontend session keeps the live content object instead of minting a new pane. */
function indexLocalLeaves(layout: LayoutState): Map<string, ReusableLeaf> {
  const index = new Map<string, ReusableLeaf>();
  for (const tabLayout of Object.values(layout.layoutsByTabId ?? {})) {
    if (!tabLayout) continue;
    for (const [leafId, frontendSessionId] of Object.entries(tabLayout.sessionIdsByLeafId ?? {})) {
      if (!frontendSessionId || index.has(frontendSessionId)) continue;
      index.set(frontendSessionId, { sessionId: frontendSessionId, content: tabLayout.contentsByLeafId?.[leafId] });
    }
  }
  return index;
}

/** The session the rebuilt tree shows: the active leaf's terminal session, else the first one. */
function primaryTerminalSessionId(tabLayout: TabPaneLayout): string {
  const ordered = tabLayout.activeLeafId
    ? [tabLayout.activeLeafId, ...Object.keys(tabLayout.sessionIdsByLeafId).filter((leafId) => leafId !== tabLayout.activeLeafId)]
    : Object.keys(tabLayout.sessionIdsByLeafId);
  for (const leafId of ordered) {
    const sessionId = tabLayout.sessionIdsByLeafId[leafId];
    if (sessionId && tabLayout.contentsByLeafId?.[leafId]?.kind === "terminal") return sessionId;
  }
  for (const leafId of ordered) {
    const sessionId = tabLayout.sessionIdsByLeafId[leafId];
    if (sessionId) return sessionId;
  }
  return "";
}

/**
 * The session a kept tab names: its own while a pane shows it, else the one that replaced it in its
 * pane, else the first pane's. Closing a tab also closes this session, so it is never one that no
 * pane of the tab shows; a tab without a terminal session names none.
 */
function keptTabSessionId(tabSessionId: string, tabLayout: TabPaneLayout, previous: TabPaneLayout | undefined): string {
  const shown = Object.values(tabLayout.sessionIdsByLeafId).filter(Boolean);
  if (shown.includes(tabSessionId)) return tabSessionId;
  const replacedLeaf = Object.entries(previous?.sessionIdsByLeafId ?? {}).find(([, sessionId]) => sessionId === tabSessionId)?.[0];
  return (replacedLeaf && tabLayout.sessionIdsByLeafId[replacedLeaf]) || shown[0] || "";
}

function rebuildTab(
  existing: WorkspaceTab | undefined,
  sharedTab: SharedTab,
  tabLayout: TabPaneLayout,
  previous: TabPaneLayout | undefined,
): WorkspaceTab {
  const label = sharedTab.label || existing?.label || sharedTab.id;
  const pinned = sharedTab.pinned ? true : undefined;
  if (existing && isTerminalTab(existing)) {
    return withSharedName({ ...existing, label, pinned, sessionId: keptTabSessionId(existing.sessionId, tabLayout, previous) }, sharedTab);
  }
  // A remote document that mints this tab still has to name a real session: a tab whose
  // `sessionId` stays empty has no pane the window can attach to.
  return withSharedName({ kind: "terminal", id: sharedTab.id, label, sessionId: primaryTerminalSessionId(tabLayout), pinned }, sharedTab);
}

function rebuildPaneLayout(
  paneTree: SharedPane,
  reuse: Map<string, ReusableLeaf>,
  resolveSession: ResolveLayoutSession,
  unattached: Set<string>,
  previous: TabPaneLayout | undefined,
  workspaceRoot: string | null | undefined,
): TabPaneLayout {
  const sessionIdsByLeafId: Record<string, string> = {};
  const contentsByLeafId: Record<string, PaneContent> = {};

  const visit = (node: SharedPane): TabPaneLayout["root"] => {
    if (node.type === "leaf") {
      // The document holds a redacted address: the window that opened the page keeps its own.
      const open = previous?.contentsByLeafId?.[node.leafId];
      const openUrl = open?.kind === "browser" ? open.browser?.url ?? open.url : undefined;
      if (open && node.paneKind === "browser" && node.url && openUrl && sharedUrl(openUrl) === node.url) {
        sessionIdsByLeafId[node.leafId] = "";
        contentsByLeafId[node.leafId] = open;
        return { type: "leaf", leafId: node.leafId };
      }
      const restored = restoreLeafContent(node, workspaceRoot);
      if (restored) {
        // A non-terminal leaf owns no backend session: an empty frontend id is the "no PTY"
        // marker, so no `shared-session:` ghost terminal is minted for it.
        sessionIdsByLeafId[node.leafId] = "";
        contentsByLeafId[node.leafId] = restored;
        return { type: "leaf", leafId: node.leafId };
      }
      const backendSessionId = node.backendSessionId ?? "";
      // A pane still spawning (a remote split waits seconds for its PTY) is published with an
      // empty backend. Applying that document - an echo of our own publish, or another window's
      // copy of it - must not unbind the local pane from the session it is waiting on, or the
      // new pane drops its terminal before the spawn lands.
      const localSessionId = backendSessionId ? "" : previous?.sessionIdsByLeafId[node.leafId];
      const localContent = previous?.contentsByLeafId?.[node.leafId];
      if (localSessionId && (!localContent || localContent.kind === "terminal")) {
        sessionIdsByLeafId[node.leafId] = localSessionId;
        contentsByLeafId[node.leafId] = localContent ?? createTerminalPaneContent(localSessionId);
        return { type: "leaf", leafId: node.leafId };
      }
      // These panes are local to a window and are published as an empty leaf, so the document
      // coming back must not replace them.
      if (!backendSessionId && (localContent?.kind === "mail" || localContent?.kind === "remoteBrowser")) {
        sessionIdsByLeafId[node.leafId] = "";
        contentsByLeafId[node.leafId] = localContent;
        return { type: "leaf", leafId: node.leafId };
      }
      let frontendSessionId = backendSessionId ? resolveSession(backendSessionId, node) : null;
      if (!frontendSessionId && backendSessionId) unattached.add(backendSessionId);
      const reusable = frontendSessionId ? reuse.get(frontendSessionId) : undefined;
      // An unresolved backend keeps a pane keyed by the host identity, so a leaf that still
      // has one mints its `shared-session:` id and attaches once the session list catches up.
      // A leaf with no backend session at all has nothing to attach to: minting an id for it
      // would name a frontend session that never exists, and because the id is truthy the
      // restore path (`rawContent.sessionId || ... || primarySessionId`) would keep it forever
      // instead of falling back to a real session - the blank pane then persists and republishes
      // as an empty leaf that every window inherits. Keep the empty "no PTY" marker instead.
      const sessionId = frontendSessionId ?? (backendSessionId ? `shared-session:${backendSessionId}` : "");
      sessionIdsByLeafId[node.leafId] = sessionId;
      contentsByLeafId[node.leafId] = reusable?.content ?? createTerminalPaneContent(sessionId);
      return { type: "leaf", leafId: node.leafId };
    }
    return {
      type: "split",
      direction: node.direction,
      ratio: clampRatio(node.ratio),
      first: visit(node.first),
      second: visit(node.second),
    };
  };

  const root = visit(paneTree);
  const leaves = collectLeafIds(root);
  const activeLeafId = previous?.activeLeafId && leaves.includes(previous.activeLeafId)
    ? previous.activeLeafId
    : leaves[0] ?? null;
  return {
    root,
    activeLeafId,
    expandedLeafId: null,
    sessionIdsByLeafId,
    contentsByLeafId,
  };
}

/**
 * The pane a non-terminal leaf describes, or `null` when the leaf is an ordinary terminal.
 * `file` leaves are rebuilt from the workspace-relative path the document carries; a path this
 * window cannot resolve is restored as a bare file pane rather than dropped.
 */
function restoreLeafContent(
  node: Extract<SharedPane, { type: "leaf" }>,
  workspaceRoot: string | null | undefined,
): PaneContent | null {
  const kind = node.paneKind;
  if (!kind || kind === "terminal") return null;
  if (kind === "browser") {
    return createBrowserPaneContent({
      browserId: node.browserId ?? "",
      url: node.url ?? "about:blank",
    });
  }
  if (kind === "file") {
    return createFilePaneContent({
      path: joinWorkspacePath(workspaceRoot, node.fileRelPath ?? ""),
      backendSessionId: "",
      line: null,
      col: null,
      workspaceId: null,
      previewId: "",
    });
  }
  if (kind === "remoteDesktop") return createRemoteDesktopPaneContent(node.hostId ?? "");
  if (kind === "dag") return createDagPaneContent({ runId: node.dagRunId ?? null });
  return null;
}

/** Strict-ish decoder for a `SharedLayout` payload; rejects anything the UI cannot rebuild. */
export function decodeSharedLayout(value: unknown): SharedLayout {
  const record = asRecord(value, "layout");
  const workspaceId = typeof record.workspaceId === "string" && record.workspaceId
    ? record.workspaceId
    : invalid("layout.workspaceId");
  const revision = toRevision(record.revision);
  if (revision === null) invalid("layout.revision");
  const worktreeKey = decodeWorktreeKey(record.worktreeKey);
  if (!Array.isArray(record.tabs)) invalid("layout.tabs");
  const tabs = record.tabs.flatMap((raw, index): SharedTab[] => {
    const tab = asRecord(raw, `layout.tabs[${index}]`);
    if (typeof tab.id !== "string" || !tab.id) invalid("layout.tab.id");
    if (typeof tab.label !== "string") invalid("layout.tab.label");
    if (typeof tab.pinned !== "boolean") invalid("layout.tab.pinned");
    const { customLabel } = tab;
    if (customLabel !== undefined && customLabel !== null && typeof customLabel !== "string") invalid("layout.tab.customLabel");
    // Compat: a retired Changes tab is dropped, as is a tab whose every leaf was one.
    if (tab.kind === RETIRED_CHANGES_KIND) return [];
    const hasPaneTree = tab.paneTree !== null && tab.paneTree !== undefined;
    const paneTree = hasPaneTree ? decodeSharedPane(tab.paneTree) : null;
    if (hasPaneTree && !paneTree) return [];
    return [{
      id: tab.id,
      kind: typeof tab.kind === "string" ? tab.kind : "terminal",
      label: tab.label,
      pinned: tab.pinned,
      ...(typeof customLabel === "string" ? { customLabel } : {}),
      ...(tab.unpinned === true && !tab.pinned ? { unpinned: true as const } : {}),
      paneTree,
      ...decodeTabContent(tab.content),
    }];
  });
  return {
    workspaceId,
    ...(worktreeKey ? { worktreeKey } : {}),
    revision: revision as number,
    ...(typeof record.startId === "string" && record.startId ? { startId: record.startId } : {}),
    tabs,
  };
}

function decodeTabContent(value: unknown): { content?: SharedTabContent } {
  if (value === undefined || value === null) return {};
  const content = asRecord(value, "tab.content");
  if (typeof content.paneKind !== "string" || !content.paneKind) invalid("tab.content.paneKind");
  if (isSharedPaneKind(content.paneKind)) {
    decodeOptionalText(content.url, "tab.content.url");
    decodeOptionalText(content.dagRunId, "tab.content.dagRunId");
    decodeOptionalText(content.hostId, "tab.content.hostId");
    const fileRelPath = decodeOptionalText(content.fileRelPath, "tab.content.fileRelPath");
    if (fileRelPath && !isValidSharedFileRelPath(fileRelPath)) invalid("tab.content.fileRelPath");
  }
  return { content: content as SharedTabContent };
}

/** `undefined` for a legacy document; anything present must be a key the host would accept. */
function decodeWorktreeKey(value: unknown): string | undefined {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string" || !isValidSharedWorktreeKey(value)) invalid("layout.worktreeKey");
  return value;
}

function decodeOptionalText(value: unknown, what: string): string | undefined {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string" || value === "") invalid(what);
  return value;
}

/** `null` when the subtree held only retired Changes leaves (compat: those are dropped). */
function decodeSharedPane(value: unknown): SharedPane | null {
  const node = asRecord(value, "pane");
  if (node.type === "leaf") {
    if (typeof node.leafId !== "string" || !node.leafId) invalid("pane.leafId");
    if (typeof node.backendSessionId !== "string") invalid("pane.backendSessionId");
    if (node.paneKind === RETIRED_CHANGES_KIND) return null;
    const metadata: SharedPaneLeafMetadata = {};
    if (node.paneKind !== undefined && node.paneKind !== null) {
      if (!isSharedPaneKind(node.paneKind)) invalid("pane.paneKind");
      metadata.paneKind = node.paneKind;
    }
    const browserId = decodeOptionalText(node.browserId, "pane.browserId");
    if (browserId) metadata.browserId = browserId;
    const url = decodeOptionalText(node.url, "pane.url");
    if (url) metadata.url = url;
    const fileRelPath = decodeOptionalText(node.fileRelPath, "pane.fileRelPath");
    if (fileRelPath) {
      if (!isValidSharedFileRelPath(fileRelPath)) invalid("pane.fileRelPath");
      metadata.fileRelPath = fileRelPath;
    }
    const dagRunId = decodeOptionalText(node.dagRunId, "pane.dagRunId");
    if (dagRunId) metadata.dagRunId = dagRunId;
    const hostId = decodeOptionalText(node.hostId, "pane.hostId");
    if (hostId) metadata.hostId = hostId;
    const identity: SharedPaneAgentIdentity = {};
    const agentType = decodeOptionalText(node.agentType, "pane.agentType");
    if (agentType) {
      if (!isValidSharedAgentType(agentType)) invalid("pane.agentType");
      identity.agentType = agentType;
    }
    if (node.providerSession !== undefined && node.providerSession !== null) {
      const provider = asRecord(node.providerSession, "pane.providerSession");
      if (!SHARED_PROVIDER_SESSION_KEYS.includes(provider.key as AgentProviderSessionKey)) invalid("pane.providerSession.key");
      if (typeof provider.id !== "string" || !isValidSharedProviderSessionId(provider.id)) invalid("pane.providerSession.id");
      identity.providerSession = { key: provider.key as AgentProviderSessionKey, id: provider.id };
    }
    return { type: "leaf", leafId: node.leafId, backendSessionId: node.backendSessionId, ...metadata, ...identity };
  }
  if (node.type === "split") {
    if (node.direction !== "horizontal" && node.direction !== "vertical") invalid("pane.direction");
    const ratio = typeof node.ratio === "number" && Number.isFinite(node.ratio) ? node.ratio : invalid("pane.ratio");
    const first = decodeSharedPane(node.first);
    const second = decodeSharedPane(node.second);
    // A split that lost one side to a retired leaf collapses to the side that is left.
    if (!first || !second) return first ?? second;
    return { type: "split", direction: node.direction, ratio, first, second };
  }
  return invalid("pane.type");
}

function asRecord(value: unknown, what: string): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return invalid(what);
  return value as Record<string, unknown>;
}

function invalid(what: string): never {
  throw new Error(`INVALID_SHARED_LAYOUT:${what}`);
}
/** Pause after a poll that produced no document, so a broken transport cannot spin. */
const POLL_RETRY_MS = 1_000;

/** Transport the loop drives: the Tauri commands for a host workspace, the paired adapter otherwise. */
export type LayoutSyncTransport = {
  get: (afterRevision: number | null) => Promise<SharedLayout | null>;
  /** `baseStartId` for a document that names its start: one begun again can be at the same revision. */
  put: (baseRevision: number, tabs: SharedTab[], baseStartId?: string) => Promise<{ layout: SharedLayout; conflict: boolean }>;
};

/**
 * The content other than terminals that the last shared document a window held named: standalone
 * tab ids and pane keys. A terminal is judged by its session; for these, only this record tells a
 * later start that one the document now lacks was closed elsewhere rather than never published.
 */
export type PublishedContent = { revision: number; ids: string[] };

/** By workspace, then by worktree key. Saved with each workspace as `sharedContent`. */
const publishedContent = new Map<string, Map<string, PublishedContent>>();

export function publishedFor(workspaceId: string, worktreeKey: string): PublishedContent | undefined {
  return publishedContent.get(workspaceId)?.get(worktreeKey);
}

export function notePublished(workspaceId: string, worktreeKey: string, doc: SharedLayout): void {
  // An owner without a document has closed nothing.
  if (doc.revision === 0) return;
  const ids = doc.tabs.flatMap((tab) => {
    if (tab.paneTree) return paneLeaves(tab.paneTree).filter((leaf) => leaf.paneKind).map((leaf) => paneKey(tab.id, leaf.leafId));
    return tab.kind === "terminal" ? [] : [tab.id];
  });
  const records = publishedContent.get(workspaceId) ?? new Map<string, PublishedContent>();
  publishedContent.set(workspaceId, records.set(worktreeKey, { revision: doc.revision, ids }));
}

/** Takes in the records of a saved session; one noted since this window started is newer. */
export function recallPublished(saved: PersistedWorkspaceSession): void {
  for (const [workspaceId, workspace] of Object.entries(saved.workspaces ?? {})) {
    const stored = workspace.sharedContent;
    if (!stored || typeof stored !== "object") continue;
    const records = publishedContent.get(workspaceId) ?? new Map<string, PublishedContent>();
    for (const [worktreeKey, value] of Object.entries(stored)) {
      const { revision, ids } = (value ?? {}) as Partial<PublishedContent>;
      if (records.has(worktreeKey) || !Number.isSafeInteger(revision) || !Array.isArray(ids)) continue;
      records.set(worktreeKey, { revision: revision as number, ids: ids.filter((id) => typeof id === "string") });
    }
    publishedContent.set(workspaceId, records);
  }
}

/** Without a workspace, the records of all of them. */
export function forgetPublished(workspaceId?: string): void {
  if (workspaceId === undefined) publishedContent.clear();
  else publishedContent.delete(workspaceId);
}

/** The records of one workspace, to be saved with its layout. */
export function publishedRecords(workspaceId: string): Record<string, PublishedContent> {
  return Object.fromEntries(publishedContent.get(workspaceId) ?? []);
}

export type LayoutSyncLoopOptions = {
  transport: LayoutSyncTransport;
  /** Host-local workspaces publish first; see `canSeed` for a paired client. */
  isPaired: boolean;
  /** The sessions the document's owner lists; `null` or a rejection when it cannot say. `asked` are the doubted ones. */
  ownerSessions?: (asked: ReadonlySet<string>) => Promise<OwnerSessionList | null>;
  /** Whether a session's end is on record; proof that it is gone, whatever the owner's list says. */
  hasEnded?: (backendSessionId: string) => boolean;
  /** Asks whether a session is over that the owner's list cannot judge. */
  isOver?: (backendSessionId: string) => Promise<boolean>;
  /** Whether the owner takes its first document from a paired client; `null` while not known yet. */
  canSeed?: () => boolean | null;
  /** Whether the owner says which panes wait for a tab. The loop then asks now and again and places them. */
  placesTabless?: () => boolean;
  /**
   * What this window shows, already stripped of view state. A pane the document cannot name yet
   * carries its local id or none. `null` while the window shows something else.
   */
  readLocal: () => SharedTab[] | null;
  /**
   * Shows `doc` here; a promise holds polls and puts until it is shown. May answer with what this
   * window reads back for it; otherwise `readLocal` is asked, and `null` there means that nothing
   * was shown.
   */
  applyRemote: (doc: SharedLayout) => unknown;
  /** The document accepted this window's publish. */
  onPublished?: (doc: SharedLayout) => void;
  onError?: (error: unknown) => void;
  debounceMs?: number;
  /** What an earlier loop for the same document left behind (see `LayoutSyncLoop.memory`). */
  resume?: LayoutSyncMemory;
  /**
   * The layout as it was before anyone could edit it here; without it, what `readLocal` answers
   * first. Beside `resume` it is the layout a restart restored for that memory (see `takenUp`).
   */
  start?: SharedTab[];
  /** What the saved session says the last shared document held (see `PublishedContent`). */
  published?: PublishedContent;
  /** Told every document this loop records until its stop: the next loop may have told a newer one since. */
  onDocument?: (doc: SharedLayout) => void;
  /** `memory` holds a put that is about to be sent, or what its answer made of it, also after a stop. */
  onPut?: () => void;
  /**
   * Whether an owner that has no document any more dropped it to keep its store small. It then gets
   * the document back once something changed here; without this it gets it back at once.
   */
  isEvicted?: () => Promise<boolean>;
  /**
   * Whether the owner still runs that gave the last document (see `baseOf`).
   */
  isSameOwner?: () => Promise<boolean>;
  /** Which run of the owner answers now, `null` while that is not known: a newer one can keep the names an older one drops. */
  ownerEpoch?: () => string | null;
  /** Since when an incomplete list holds back the first document; shared by the loops of the document. */
  listWait?: ListWait;
};

export type ListWait = { since: number | null };

export type SentLayout = {
  revision: number;
  tabs: string;
  mine: SharedTab[];
  /** Set where it did not get into the document: that this has one of its edits is then no sign that it did. */
  isUnreached?: true;
};

/** Something the loop comes back to. A single pass sets no timer: there it only marks what is left. */
type Wait = { timer?: ReturnType<typeof setTimeout> };

/** What a person gives a tab. The label of a terminal is its title. */
type GivenField = "label" | "customLabel" | "pinned";

/**
 * What a later value replaced, for all this window knows: a name or pin of a tab, its splits and ratios
 * (`arrangementOf` as JSON), or that the pane of a leaf lay in it, which is in another tab now.
 */
export type ReplacedValue = readonly [tabId: string, field: GivenField | "panes" | "place", value: string | boolean];

/** What tells the unsent edits of a layout from the document, kept while nothing syncs it. */
export type LayoutSyncMemory = {
  known: SharedLayout | null;
  seen: SharedTab[] | null;
  unanswered: SentLayout[];
  doubted: ReadonlySet<string>;
  /** The layout when it was last read. */
  mine: SharedTab[];
  /** Every session a document or this window named: such a pane is not placed again. */
  named: ReadonlySet<string>;
  /**
   * The panes shown here since `seen` under sessions it does not name: one opened here, or one whose
   * session the owner restarted. Closing such a pane closes the session too, wherever the owner or
   * another window placed it.
   */
  shownSince?: readonly ShownPane[];
  /** The owner of this epoch answered a put without the names in it: it is of a version that does not keep them. */
  namesDroppedBy?: { epoch: string | null };
  /**
   * Tabs of `mine` that the layout lacks since a restart did not restore them, though the document
   * can hold them. Nobody closed them, and what was changed in them is still to be sent.
   */
  absent?: readonly string[];
  /** The order of the tabs with those `absent` when these were last all shown together: what their places are told by. */
  absentAmong?: readonly string[];
  /** The order of `mine` with the tabs of `seen` that were closed here since, each where it was; left out when that is `mine`. */
  order?: readonly string[];
  /** The tabs that were surely moved here since `seen`: of two that changed places, the orders alone do not tell. */
  movedHere?: readonly string[];
  /** The order this window had when `seen` was set, with its tabs `seen` lacks; left out when that is `seen`. */
  seenOrder?: readonly string[];
  /** Names and pins of tabs that are gone here, for when another window gives such a tab a pane again. */
  parted?: readonly PartedTab[];
  /** Tells an older value from a newer one in a document that was begun again (see `baseOf`). */
  replaced?: readonly ReplacedValue[];
};

/** A tab with a name or a pin that other windows left without a pane: what those are changed from, and how they were here. */
export type PartedTab = { before: SharedTab; now: SharedTab; isEdited: boolean };

/** A pane (see `paneKey`) and a session it showed. */
export type ShownPane = readonly [key: string, backendSessionId: string];

export type LayoutSyncLoop = {
  /** Long-polls for remote documents and publishes the host's layout when it owns revision 0. */
  start: () => Promise<void>;
  /**
   * Instead of `start`, for a layout nobody looks at: reads the document once, sends what is
   * unsent, asks the owner once about doubted panes, and leaves no timer behind. "unsettled" when
   * another pass can do more; `memory` then holds what is left. A call during a pass joins it.
   */
  syncOnce: () => Promise<"settled" | "unsettled">;
  stop: () => void;
  /** A local layout change: publish it once the debounce elapses. */
  localChanged: () => void;
  /** The owner's session list changed: a pane in it may still need a tab. */
  panesChanged: () => void;
  /** Breaks a parked long-poll and reads the document fresh without an `after` revision. */
  readAgain: () => void;
  /** Publishes now; resolves once this publish settled. */
  flush: () => Promise<void>;
  revision: () => number;
  /**
   * For the next loop of this document, which then takes up the edits this one did not send. A
   * document counts only once it is shown; until then this is the state before it. A put the owner
   * accepted counts at once.
   */
  memory: () => LayoutSyncMemory;
  /**
   * Resolves once no put is in flight. A stopped loop still takes the answer into its memory, so a
   * hand-over waits for this, but not without a bound, before it reads `memory`.
   */
  settled: () => Promise<void>;
  /** True while the loop has not read the document yet and the owner has not refused it permanently. */
  isAwaitingRead: () => boolean;
};

/** Which session each leaf of a document names. */
function leafSessions(tabs: SharedTab[]): string {
  const sessions: string[] = [];
  for (const tab of tabs) {
    if (tab.paneTree) forEachSharedLeaf(tab.paneTree, (leaf) => sessions.push(`${tab.id}\t${leaf.leafId}\t${leaf.backendSessionId}`));
  }
  return sessions.sort().join("\n");
}

/**
 * `theirs`, a document that does not continue `last`, as far as `last` has its tabs and panes, which
 * keep the sessions they had. An edit made since `last` then goes on top of whatever `theirs` says.
 */
function heldBefore(theirs: SharedTab[], last: SharedTab[]): SharedTab[] {
  const ids = new Set(tabIdsOf(last));
  const leaves = leavesByKey(last);
  return withoutMissingPanes(theirs, last).filter((tab) => ids.has(tab.id)).map((tab) => ({
    ...tab, paneTree: mapPane(tab.paneTree, (leaf) => leaves.get(paneKey(tab.id, leaf.leafId)) ?? leaf),
  }));
}

/** `tabs` without the panes that `others` lacks, and without the tabs that held nothing else. */
function withoutMissingPanes(tabs: SharedTab[], others: SharedTab[]): SharedTab[] {
  const leaves = leavesByKey(others);
  return tabs.flatMap((tab) => {
    if (!tab.paneTree) return [tab];
    const paneTree = mapPane(tab.paneTree, (leaf) => (leaves.has(paneKey(tab.id, leaf.leafId)) ? leaf : null));
    return paneTree ? [{ ...tab, paneTree }] : [];
  });
}

/**
 * Whether `now` can be `before` at the same revision: the owner hides panes that are being closed and
 * renames sessions without a new one. Any other difference is another document that got to that number.
 */
function isSameRevision(now: SharedTab[], before: SharedTab[]): boolean {
  const unbound = (tabs: SharedTab[]) => tabs.map((tab) => ({
    ...tab, paneTree: mapPane(tab.paneTree, ({ leafId }) => ({ type: "leaf", leafId, backendSessionId: "" })),
  }));
  return same(unbound(withoutMissingPanes(now, before)), unbound(withoutMissingPanes(before, now)));
}

/** How long one request holds up the others; the transports give up on a request by then. */
const ANSWER_WAIT_MS = 15_000;

/** Whether `promise` settled before `ms` passed. */
export function settledWithin(promise: Promise<unknown>, ms: number): Promise<boolean> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), ms);
    const settled = () => {
      clearTimeout(timer);
      resolve(true);
    };
    void promise.then(settled, settled);
  });
}

/** JSON with sorted keys: the owner writes the same document with its own key order. */
export function canonicalJson(value: unknown): string {
  return JSON.stringify(value, (_key, part: unknown) =>
    part && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).sort(([a], [b]) => (a < b ? -1 : 1)))
      : part);
}

/**
 * Key-order-independent JSON equality matching `canonicalJson(a) === canonicalJson(b)` without
 * allocating sorted objects or serialized strings, and exiting early on the first mismatch.
 */
export function deepEqualJson(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") {
    const aNull = a === null || (typeof a === "number" && !Number.isFinite(a));
    const bNull = b === null || (typeof b === "number" && !Number.isFinite(b));
    return aNull && bNull;
  }
  const aIsArray = Array.isArray(a);
  if (aIsArray !== Array.isArray(b)) return false;
  if (aIsArray) {
    const arrA = a as unknown[];
    const arrB = b as unknown[];
    if (arrA.length !== arrB.length) return false;
    for (let i = 0; i < arrA.length; i++) {
      const va = arrA[i] === undefined ? null : arrA[i];
      const vb = arrB[i] === undefined ? null : arrB[i];
      if (!deepEqualJson(va, vb)) return false;
    }
    return true;
  }
  const objA = a as Record<string, unknown>;
  const objB = b as Record<string, unknown>;
  let countA = 0;
  for (const key in objA) {
    if (!Object.prototype.hasOwnProperty.call(objA, key)) continue;
    const va = objA[key];
    if (va === undefined) continue;
    countA++;
    if (!Object.prototype.hasOwnProperty.call(objB, key)) return false;
    const vb = objB[key];
    if (vb === undefined || !deepEqualJson(va, vb)) return false;
  }
  let countB = 0;
  for (const key in objB) {
    if (!Object.prototype.hasOwnProperty.call(objB, key)) continue;
    if (objB[key] !== undefined) countB++;
  }
  return countA === countB;
}

const MAX_UNANSWERED_PUTS = 8;
const MAX_PARTED_TABS = 16;

/** Consecutive conflicts an edit is re-sent over before it waits for the next local change. */
const MAX_REBASES = 4;
/** The longest wait before something that keeps failing is tried again. */
const MAX_RETRY_MS = 30_000;
/** The wait after `tries` earlier ones in a row. */
const backOff = (tries: number) => Math.min(POLL_RETRY_MS * 2 ** tries, MAX_RETRY_MS);
/** Failures of a put that the same put may not meet again. Any other refusal is about the edit itself. */
const PASSING_FAILURES: ReadonlySet<unknown> = new Set(["INTERNAL_ERROR", "OPERATION_OUTCOME_UNKNOWN", "IO_ERROR", "RATE_LIMITED"]);
/** How long a first document waits for a complete list before it is written from this window's named panes. */
const INCOMPLETE_LIST_WAIT_MS = 15_000;

/** When an owner that could not say which panes nobody gave a tab is asked again. */
const PLACEMENT_RETRY_MS = 30_000;
/** How long such a pane stays without one, so that the desktop that opened it can publish its own. */
const PLACEMENT_GRACE_MS = 10_000;
/** Pane changes the owner announces within this time are one question. */
const PLACEMENT_COALESCE_MS = 200;

function paneLeaves(pane: SharedPane | null): SharedLeaf[] {
  if (!pane) return [];
  return pane.type === "leaf" ? [pane] : [...paneLeaves(pane.first), ...paneLeaves(pane.second)];
}

/** `pane` with each leaf `map` answers; a split that lost a side collapses. */
function mapPane(pane: SharedPane | null, map: (leaf: SharedLeaf) => SharedLeaf | null): SharedPane | null {
  if (!pane) return null;
  if (pane.type === "leaf") return map(pane);
  const first = mapPane(pane.first, map);
  const second = mapPane(pane.second, map);
  if (!first || !second) return first ?? second;
  return { ...pane, first, second };
}

/** Puts `leaf` into `target` where `source` has it: beside the same neighbours, as far as they are there. */
function insertLeaf(target: SharedPane | null, source: SharedPane, leaf: SharedLeaf): SharedPane {
  if (!target) return leaf;
  const path: { split: Extract<SharedPane, { type: "split" }>; inFirst: boolean }[] = [];
  const find = (node: SharedPane): boolean => {
    if (node.type === "leaf") return node.leafId === leaf.leafId;
    for (const inFirst of [true, false]) {
      if (find(inFirst ? node.first : node.second)) {
        path.push({ split: node, inFirst });
        return true;
      }
    }
    return false;
  };
  find(source);
  const present = new Set(paneLeaves(target).map((item) => item.leafId));
  for (const { split, inFirst } of path) {
    const siblings = new Set(paneLeaves(inFirst ? split.second : split.first).map((item) => item.leafId));
    const anchor = [...siblings].find((leafId) => present.has(leafId));
    if (!anchor) continue;
    const beside = (node: SharedPane): SharedPane => {
      const leafIds = paneLeaves(node).map((item) => item.leafId);
      if (!leafIds.includes(anchor)) return node;
      // The largest part of the target that is all neighbours keeps its shape.
      if (node.type === "leaf" || leafIds.every((leafId) => siblings.has(leafId))) {
        return { ...split, first: inFirst ? leaf : node, second: inFirst ? node : leaf };
      }
      return { ...node, first: beside(node.first), second: beside(node.second) };
    };
    return beside(target);
  }
  return { type: "split", direction: path[0]?.split.direction ?? "horizontal", ratio: 0.5, first: target, second: leaf };
}

/** A session the document's owner lists, as far as its layout documents need it. */
export type OwnerLayoutSession = {
  sessionId: string;
  running: boolean;
  /** The pane is kept without a process and may get one back. */
  held: boolean;
  recoveredFrom?: string | null;
  inWorktree: boolean;
  /** Opened for someone, and never named by any document: a complete list of the owner says so. */
  awaitsTab?: boolean;
  /** No desktop opened it, so none is about to publish it. Not told by an older owner. */
  unclaimed?: boolean;
  /** Runs for a supervisor, not for a person: it gets no tab by itself. */
  background?: boolean;
  label?: string | null;
  agentType?: string | null;
  providerSession?: AgentProviderSession | null;
};

/** Rows name the sessions there are. A session they miss is no proof that it ended. */
export type OwnerSessionList = {
  rows: readonly OwnerLayoutSession[];
  complete: boolean;
  /** The asked sessions whose end the owner recorded: only they are closed. */
  ended: ReadonlySet<string>;
  /** The asked sessions the owner has no trace of. They stay in this window and are not asked about again. */
  lost?: ReadonlySet<string>;
  /** The asked sessions whose process crashed: their panes stay until a person closes them. */
  crashed?: ReadonlySet<string>;
};

/**
 * A pane the owner keeps: a failed or interrupted restore still shows its notice and Retry. A
 * closed or ended pane is not listed at all, and a restored one that no longer runs has ended.
 */
export function isHeldPane(continuity: PaneContinuity | null | undefined): boolean {
  return continuity?.owned === true && continuity.state !== "restored" && continuity.state !== "none";
}

/** The slug of the managed checkout holding `path`; mirrors the layouts of `worktree_naming.rs`. */
function managedWorktreeSlug(path: string): string | null {
  const managed = /(?:^|\/)(?:\.orca-worktrees\/wt-([^/]+)|\.(?:ferryx|orca)-worktrees\/[^/]+\/([^/]+))(?=\/|$)/g;
  // A managed checkout can hold others; the deepest one is meant.
  const match = [...path.matchAll(managed)].pop();
  return match ? match[1] ?? match[2] : null;
}

/** What names a managed checkout below the folder that holds them all, or `null` for another path. */
function managedPath(path: string): string | null {
  return path.split(/(?:^|\/)\.(?:ferryx|orca)-worktrees\//).slice(1).pop() ?? null;
}

/** `path` relative to `parent`: empty for the same directory, `null` when it lies outside. */
function pathBelow(path: string, parent: string): string | null {
  if (path === parent) return "";
  return path.startsWith(`${parent}/`) ? path.slice(parent.length + 1) : null;
}

type OwnerLayoutRow = Pick<MachineSession, "cwd" | "running" | "continuity"> & {
  target: Pick<MachineSession["target"], "sessionId">;
} & Partial<Pick<MachineSession, "worktree" | "title" | "agentType" | "providerSession" | "launchProviderSession">>;

/** The owner's session list as the documents of the worktree `wireKey` see it. */
export function ownerLayoutSessions(
  rows: readonly OwnerLayoutRow[],
  wireKey: string,
  repoRoot: string,
  /** Where this worktree is; known from the key alone only for the main checkout. */
  worktreePath: string | null = wireKey === "main" ? repoRoot : null,
  /** Every known worktree of the project: a session belongs to the deepest one holding it. */
  worktreePaths: readonly string[] = [],
): OwnerLayoutSession[] {
  const windows = /^([A-Za-z]:|[\\/]{2})/.test(repoRoot);
  const comparable = (path: string) => (windows ? comparableWindowsPath(path) : path.replace(/\/+$/, ""));
  const root = comparable(repoRoot);
  const absolute = (path: string) => {
    const spelled = comparable(path);
    // Sessions the owner started itself can name a directory relative to the repository.
    return /^(\/|[A-Za-z]:)/.test(spelled) || spelled === "" && path !== "" ? spelled
      : `${root}/${spelled.replace(/^\.(\/|$)/, "")}`.replace(/\/+$/, "");
  };
  const here = worktreePath === null ? null : absolute(worktreePath);
  const others = worktreePaths.map(absolute).filter((path) => here !== null && pathBelow(path, here));
  const ownPath = here === null ? null : managedPath(here);
  const keySlug = (slug: string) => (windows ? `wt:${slug}`.toLowerCase() === wireKey.toLowerCase() : `wt:${slug}` === wireKey);
  const placed = (cwd: string): boolean => {
    const path = absolute(cwd);
    const inside = here === null ? null : pathBelow(path, here);
    // Only what lies below this worktree can be another one: its own path may be a managed one.
    if (inside !== null) return !managedWorktreeSlug(inside) && !others.some((other) => pathBelow(path, other) !== null);
    const below = pathBelow(path, root) ?? "";
    // Another folder can hold the same slug, so a slug alone tells only where this worktree's own path is not known.
    if (ownPath !== null) return pathBelow(managedPath(below) ?? "", ownPath) !== null;
    const slug = managedWorktreeSlug(below);
    return slug !== null && keySlug(slug);
  };
  const managed = ({ wsId, slug }: { wsId: string; slug: string }) => (ownPath === null || ownPath.startsWith("wt-") && !ownPath.includes("/")
    ? keySlug(slug) : ownPath === comparable(`${worktreeFolder(wsId)}/${slug}`));
  return rows.map((row) => ({
    sessionId: row.target.sessionId,
    running: row.running,
    held: isHeldPane(row.continuity),
    recoveredFrom: row.continuity?.recoveredFrom,
    inWorktree: row.worktree ? managed(row.worktree) : placed(row.cwd),
    background: row.continuity?.background,
    label: row.title,
    agentType: row.agentType,
    providerSession: row.providerSession ?? row.launchProviderSession,
  }));
}

const OWNER_TAB_PREFIX = "tab:owner-";
const OWNER_PANE_PREFIX = "pane:owner-";

/** A leaf id is unique within its tab only. */
const paneKey = (tabId: string, leafId: string) => `${tabId}\u0000${leafId}`;

/**
 * Whether `leaf` is where a session was put that no window had placed: it gives way to the pane that
 * shows it. Once someone moved it to another tab it has a place like any other, under the same id.
 */
const isOwnerPlaced = (key: string, { leafId }: SharedLeaf) => leafId.startsWith(OWNER_PANE_PREFIX)
  && key === paneKey(`${OWNER_TAB_PREFIX}${leafId.slice(OWNER_PANE_PREFIX.length)}`, leafId);

/** Whether both keys name one pane, which keeps its leaf id in another tab. */
function isSamePane(left: string, right: string): boolean {
  const leafId = (key: string) => key.slice(key.indexOf("\u0000") + 1);
  return left === right || (leafId(left) === leafId(right) && !SHARED_LEAF_IDS.has(leafId(left)));
}

function leavesByKey(tabs: readonly SharedTab[]): Map<string, SharedLeaf> {
  return new Map(tabs.flatMap((tab) => paneLeaves(tab.paneTree).map((leaf) => [paneKey(tab.id, leaf.leafId), leaf] as const)));
}

const same = (left: unknown, right: unknown) => deepEqualJson(left, right);

/** A tab only this window can show (Mail, a remote browser, a file outside the workspace). */
const isWindowOnly = (tab: SharedTab) => !tab.paneTree && !tab.content && tab.kind !== "terminal";

/** Whether the owner still has a pane's session. `unknown` neither publishes the pane nor closes it. */
type Existence = "live" | "gone" | "unknown";

export type LayoutMergeInput = {
  /** The document this window's edits started from; `null` when it has seen none. */
  base: SharedTab[] | null;
  /** `base` stands for the layout this window started with (see `startBaseline`), not for a document. */
  isStart?: boolean;
  /** What this window read back when it showed `base`: its edits are what differs from this. */
  seen: SharedTab[] | null;
  mine: SharedTab[];
  /** What this window sent since `base` without an answer, put by put: `theirs` may hold any of it. */
  offered?: readonly SharedTab[][];
  /** Those of `offered` that the document can have an edit from. */
  arrivable?: readonly SharedTab[][];
  movedHere?: readonly string[];
  /** The orders of `mine` and `seen` (see `LayoutSyncMemory`). */
  order?: readonly string[];
  seenOrder?: readonly string[];
  /** What was shown here since `seen` beside it (see `LayoutSyncMemory`). */
  shownSince?: readonly ShownPane[];
  /** See `LayoutSyncMemory`. */
  parted?: readonly PartedTab[];
  /** The document the edits go onto. */
  theirs: SharedTab[];
  /** Whether the owner keeps the names people give tabs. One that does not is told only of new ones. */
  keepsNames?: boolean;
  /** What the values here replaced. `theirs` is older where it has one of these in a tab that did not come from `base`. */
  replaced?: readonly ReplacedValue[];
  /** No tab of `theirs` did: somebody began the document again. */
  isBegunAgain?: boolean;
  /** Whether a backend id means nothing outside this machine. */
  isLocalId?: (backendSessionId: string) => boolean;
  /** Asked about a pane that only this window has. */
  confirm?: (key: string, backendSessionId: string) => Existence;
  /** The id a session replaced by the owner has now. */
  currentId?: (backendSessionId: string) => string;
  /** Asked whether an id that only a pane here shows is one its session had before the owner restarted, not a new session. */
  isFormer?: (backendSessionId: string) => boolean;
  /** The panes this window started with under another session than `theirs`, or none (see `startBaseline`). */
  contested?: ReadonlyMap<string, SharedLeaf>;
  /** Asked about the session `theirs` has in a contested pane that was replaced or closed here. */
  isOver?: (backendSessionId: string) => boolean;
};

export type MergedLayout = {
  /** The document: what `theirs` holds, plus this window's edits that it can name. */
  tabs: SharedTab[];
  /** The same with the panes only this window can show or name for now. */
  view: SharedTab[];
  /** Panes held back until they have an id valid on the owner. */
  unnamed: ReadonlySet<string>;
  /** Panes held back only because the owner could not say whether they still exist. */
  unconfirmed: ReadonlySet<string>;
};

const hasNames = (tabs: SharedTab[]) => tabs.some((tab) => tab.customLabel);

/** `tab` with the pin, and with the mark of one that was taken off. */
function withPin(tab: SharedTab, pinned: boolean, isUnpinned: boolean): SharedTab {
  if (tab.pinned === pinned && Boolean(tab.unpinned) === (isUnpinned && !pinned)) return tab;
  const { unpinned: _replaced, ...unmarked } = tab;
  return { ...unmarked, pinned, ...(isUnpinned && !pinned ? { unpinned: true as const } : {}) };
}

/** `tab` with `customLabel`, or without the field. */
function withName(tab: SharedTab, customLabel: string | undefined): SharedTab {
  if (tab.customLabel === customLabel && (customLabel !== undefined || !("customLabel" in tab))) return tab;
  const { customLabel: _replaced, ...unnamed } = tab;
  return customLabel === undefined ? unnamed : { ...unnamed, customLabel };
}

/** The splits and ratios of `pane`, as far as `other` has its leaves. */
function arrangementOf(pane: SharedPane, other: SharedPane = pane): SharedPane | null {
  const shared = new Set(paneLeaves(other).map((leaf) => leaf.leafId));
  return mapPane(pane, ({ leafId }) => (shared.has(leafId) ? { type: "leaf", leafId, backendSessionId: "" } : null));
}

/** Whether both arrange the panes they share alike. */
const isArrangedAlike = (one: SharedPane, other: SharedPane) => same(arrangementOf(one, other), arrangementOf(other, one));

/**
 * Whether `own`, made of `before`, gives a tab its splits and ratios rather than `their`, made of
 * `known`. A side that only gained, lost or renamed panes did not arrange the ones both have.
 */
function isRearranged(own: SharedPane, before: SharedPane, known: SharedPane, their: SharedPane): boolean {
  if (!isArrangedAlike(known, their)) return false;
  return !isArrangedAlike(before, own) || (same(arrangementOf(known), arrangementOf(their)) && !same(arrangementOf(before), arrangementOf(own)));
}

/** How a tab is split, without its ratios. */
function splitsOf(pane: SharedPane): unknown {
  return pane.type === "leaf" ? pane.leafId : [pane.direction, splitsOf(pane.first), splitsOf(pane.second)];
}

/** `their` with each ratio that only this window changed, for trees that are split alike. */
function withOwnRatios(own: SharedPane, before: SharedPane, known: SharedPane, their: SharedPane): SharedPane {
  if (own.type === "leaf" || before.type === "leaf" || known.type === "leaf" || their.type === "leaf") return their;
  return {
    ...their,
    ratio: own.ratio !== before.ratio && their.ratio === known.ratio ? own.ratio : their.ratio,
    first: withOwnRatios(own.first, before.first, known.first, their.first),
    second: withOwnRatios(own.second, before.second, known.second, their.second),
  };
}

/** The splits and ratios this window gives the tab, or `null` where `their` say it all. Ratios changed on both sides both count only while no pane came, went or moved. */
function arranged(own: SharedPane, before: SharedPane, known: SharedPane, their: SharedPane): SharedPane | null {
  if ([before, known, their].every((pane) => same(splitsOf(pane), splitsOf(own)))) return withOwnRatios(own, before, known, their);
  return isRearranged(own, before, known, their) ? own : null;
}

/** Leaf ids that layout.ts gives to panes of several tabs. */
const SHARED_LEAF_IDS: ReadonlySet<string> = new Set(["leaf-init", "leaf-replacement"]);

/**
 * Puts this window's edits (`seen` to `mine`) onto `theirs`. Every leaf of the document comes either
 * from `theirs` or from a pane here that has an id valid on the owner, and a session gets one leaf.
 * What either side closed stays closed, what either side added stays, and a pane the document cannot
 * name yet stays in the view only, so it neither blocks the others nor gets lost.
 *
 * In a contested pane an edit made here wins only over a session that is over. Otherwise another
 * desktop may have opened that one: it keeps the pane, and a session opened here gets its own tab.
 */
export function mergeLayouts({
  base, isStart = false, seen, mine, offered = [], arrivable = offered, order: mineOrder = tabIdsOf(mine), seenOrder = tabIdsOf(seen ?? mine), movedHere = [], shownSince = [], parted = [], theirs, keepsNames = true, replaced = [], isBegunAgain = false, isLocalId = () => false, confirm = () => "live",
  currentId = (id) => id, isFormer = () => true, contested = new Map(), isOver = () => false,
}: LayoutMergeInput): MergedLayout {
  const baseTabs = new Map((base ?? []).map((tab) => [tab.id, tab]));
  const seenTabs = new Map((seen ?? mine).map((tab) => [tab.id, tab]));
  const mineTabs = new Map(mine.map((tab) => [tab.id, tab]));
  const theirTabs = new Map(theirs.map((tab) => [tab.id, tab]));
  const baseLeaves = leavesByKey(base ?? []);
  const seenLeaves = leavesByKey(seen ?? mine);
  const mineLeaves = leavesByKey(mine);
  const offeredTabs = offered.flat();
  const hadLeaves = new Map([...leavesByKey(offeredTabs), ...seenLeaves]);
  const hadTabs = new Set([...tabIdsOf(offeredTabs), ...seenTabs.keys()]);
  const theirLeaves = leavesByKey(theirs);

  // The owner renames a leaf in place when it restarts the pane's session: where the last document had
  // it, or where a put without an answer moved it.
  const renamed = new Map<string, string>();
  const theirIds = new Set([...theirLeaves.values()].map((leaf) => leaf.backendSessionId));
  const noteRenamed = (id: string, now: string | undefined) => {
    if (id && now && !theirIds.has(id) && !renamed.has(id)) renamed.set(id, now);
  };
  const offeredLeaves = offeredTabs.flatMap((tab) => [...leavesByKey([tab])]);
  for (const [key, leaf] of [...baseLeaves, ...offeredLeaves]) noteRenamed(leaf.backendSessionId, theirLeaves.get(key)?.backendSessionId);
  // Moved elsewhere by another window meanwhile: then only the pane here, which followed, tells the new id.
  for (const [key, leaf] of baseLeaves) {
    const here = mineLeaves.get(key)?.backendSessionId;
    if (here && theirIds.has(here)) noteRenamed(leaf.backendSessionId, here);
  }
  // A pane here can have followed one restart and not yet the next.
  const earlier: ShownPane[] = [
    ...[...baseLeaves, ...seenLeaves, ...offeredLeaves].map(([key, leaf]): ShownPane => [key, leaf.backendSessionId]), ...shownSince,
  ];
  for (const [key, { backendSessionId: id }] of mineLeaves) {
    if (!id || theirIds.has(id) || renamed.has(id)) continue;
    const now = earlier.flatMap(([place, before]) => (place === key ? renamed.get(before) ?? [] : []))[0];
    if (now && isFormer(id)) renamed.set(id, now);
  }
  const nameless = (leaf: SharedLeaf) => !leaf.paneKind
    && (!leaf.backendSessionId || isStandbyBackendSessionId(leaf.backendSessionId) || isLocalId(leaf.backendSessionId));
  // A document from before a restart still has the earlier id, in a tab where another window put the pane.
  // Without this the pane would look closed here, or as two.
  const elsewhere = new Set([...theirLeaves].flatMap(([key, leaf]) => (mineLeaves.has(key) || !leaf.backendSessionId ? [] : [leaf.backendSessionId])));
  // One known here to have been renamed is the older: a newer id, as shown here since, is not renamed back to it.
  for (const [key, leaf] of elsewhere.size > 0 ? mineLeaves : []) {
    const id = leaf.backendSessionId;
    if (leaf.paneKind || nameless(leaf) || theirIds.has(id) || renamed.has(id)) continue;
    for (const [place, before] of earlier) {
      if (isSamePane(place, key) && elsewhere.has(before) && !renamed.has(before) && isFormer(before)) renamed.set(before, id);
    }
  }
  const current = (id: string) => currentId(renamed.get(id) ?? id);
  /** The session a leaf shows, as the owner knows it; empty for a leaf that has none. */
  const sessionOf = (leaf: SharedLeaf) => (leaf.paneKind || nameless(leaf) ? "" : current(leaf.backendSessionId));
  const sessionsOf = (leaves: Iterable<SharedLeaf>) => new Set([...leaves].map(sessionOf).filter(Boolean));
  const baseSessions = sessionsOf(baseLeaves.values());
  const mineSessions = sessionsOf(mineLeaves.values());
  const theirSessions = sessionsOf(theirLeaves.values());

  // A pane can move to another tab, so a close is judged by its session as well as by its place: by
  // every session it showed, as the owner may have restarted it before it was closed.
  const closedSessions = new Set([
    ...[...hadLeaves].map(([key, { backendSessionId, paneKind }]) => ({ key, backendSessionId, paneKind })),
    ...shownSince.map(([key, backendSessionId]) => ({ key, backendSessionId, paneKind: undefined })),
  ]
    .filter(({ key }) => !mineLeaves.has(key))
    .map(({ backendSessionId, paneKind }) => sessionOf({ type: "leaf", leafId: "", backendSessionId, paneKind }))
    .filter((session) => session && !mineSessions.has(session)));
  /** The session a leaf shows in whatever form it is named; empty when this window cannot tell. */
  const identityOf = (leaf: SharedLeaf) => {
    const backendSessionId = canonicalSessionId(current(leaf.backendSessionId));
    return nameless({ ...leaf, backendSessionId }) ? "" : backendSessionId;
  };
  const mineIdentities = new Set([...mineLeaves.values()].map(identityOf));
  /** The contested panes where this window's edit applies, and those whose session here needs another place. */
  const won = new Set<string>();
  const displaced: [key: string, leaf: SharedLeaf][] = [];
  for (const [key, start] of contested) {
    const their = theirLeaves.get(key);
    if (!their) continue;
    const own = mineLeaves.get(key);
    const before = identityOf(start);
    const now = own ? identityOf(own) : "";
    // Untouched, without a session, or moved to another place.
    if (own ? !now || now === before : before && mineIdentities.has(before)) continue;
    // The session it started with, restored under a new id, or the one it was attached to here.
    const isSame = [before, now].some((id) => id && id === identityOf(their));
    if (isSame || (isOver(sessionOf(their)) && !(own && confirm(key, sessionOf(own)) === "gone"))) won.add(key);
    else if (own) displaced.push([key, own]);
  }
  // Moved to another tab and restarted by the owner before this window knew of either: only the pane's own id is left.
  const mineLeafIds = new Set([...mineLeaves.values()].map((leaf) => leaf.leafId));
  const hadSessions = sessionsOf(hadLeaves.values());
  const closedLeafIds = new Set([
    ...[...hadLeaves].map(([key, leaf]) => ({ key, leafId: leaf.leafId, session: sessionOf(leaf) })),
    ...shownSince.map(([key, backendSessionId]) => ({
      key,
      leafId: key.slice(key.indexOf("\u0000") + 1),
      session: sessionOf({ type: "leaf", leafId: "", backendSessionId }),
    })),
  ]
    .filter(({ key, leafId, session }) => !mineLeaves.has(key)
      && (SHARED_LEAF_IDS.has(leafId) || !mineLeafIds.has(leafId))
      && closedSessions.has(session) && !theirSessions.has(session))
    // Also where the owner puts that session, under whatever id it has now.
    .flatMap(({ leafId, session }) => [...(SHARED_LEAF_IDS.has(leafId) ? [] : [leafId]), `${OWNER_PANE_PREFIX}${session}`])
    .filter((id) => !mineLeafIds.has(id)));
  // A browser, file or other non-session pane has no session id: when this window had its leaf and it is gone here,
  // it stays closed even if another desktop moved that leaf to another tab.
  const closedPaneLeafIds = new Set([...hadLeaves.values()]
    .filter((leaf) => Boolean(leaf.paneKind) && !SHARED_LEAF_IDS.has(leaf.leafId) && !mineLeafIds.has(leaf.leafId))
    .map((leaf) => leaf.leafId));
  // One that is still here was not closed, whatever id the document has for it: its session can have had
  // another place before, and the owner gave it a new id since.
  const closedHere = (key: string, leaf: SharedLeaf) => !mineLeaves.has(key)
    && ((contested.has(key) ? won : hadLeaves).has(key) || closedSessions.has(sessionOf(leaf))
      || (Boolean(leaf.paneKind) && closedPaneLeafIds.has(leaf.leafId))
      || (closedLeafIds.has(leaf.leafId) && !hadLeaves.has(key) && Boolean(sessionOf(leaf)) && !hadSessions.has(sessionOf(leaf))));

  /** This window's leaf where it says more than the document's: a change here, or a missing id. */
  const pick = (key: string, their: SharedLeaf): SharedLeaf => {
    const own = mineLeaves.get(key);
    if (!own || nameless(own)) return their;
    if (won.has(key)) return own;
    const before = seenLeaves.get(key);
    const changed = before !== undefined && !same(own, before) && same(their, baseLeaves.get(key));
    return changed || nameless(their) ? own : their;
  };
  /** The values here replaced of a tab of `theirs` that no document this window knows led to. */
  const replacedIn = (tabId: string, field: ReplacedValue[1]) => (isBegunAgain || !baseTabs.has(tabId)
    ? replaced.flatMap(([id, name, value]) => (id === tabId && name === field ? [value] : [])) : []);
  const placedHere = sessionsOf([...mineLeaves].flatMap(([key, leaf]) => (isOwnerPlaced(key, leaf) ? [] : [leaf])));
  const basePlaced = sessionsOf([...baseLeaves].flatMap(([key, leaf]) => (isOwnerPlaced(key, leaf) ? [] : [leaf])));
  const movedOn = new Set(theirs.flatMap((tab) => {
    // Only until a window placed the pane in this document: two windows that each know of another move would
    // take it from each other for good.
    const left = replaced.flatMap(([id, name, value]) => (id === tab.id && name === "place" ? [value] : []));
    return paneLeaves(tab.paneTree)
      .filter((leaf) => left.includes(leaf.leafId) && placedHere.has(sessionOf(leaf)) && (isBegunAgain || !basePlaced.has(sessionOf(leaf)))).map((leaf) => paneKey(tab.id, leaf.leafId));
  }));
  const staying = new Map([...theirLeaves]
    .filter(([key, leaf]) => !closedHere(key, leaf) && !(movedOn.has(key) && !mineLeaves.has(key)))
    .map(([key, leaf]) => [key, pick(key, leaf)] as const));
  const stayingSessions = sessionsOf(staying.values());
  // The owner gave the pane other ids than this window has heard of: only the pane's own is left.
  const stayingLeafIds = new Set([...staying.values()].filter((leaf) => (leaf.paneKind || sessionOf(leaf)) && !SHARED_LEAF_IDS.has(leaf.leafId)).map((leaf) => leaf.leafId));
  const theirLeafIds = new Set([...theirLeaves.values()].filter((leaf) => !SHARED_LEAF_IDS.has(leaf.leafId)).map((leaf) => leaf.leafId));
  /** One that the last document had in another tab was put back by a window, though it is just where the owner puts it. */
  const isGivingWay = (key: string, leaf: SharedLeaf) => isOwnerPlaced(key, leaf) && !(baseSessions.has(sessionOf(leaf)) && !baseLeaves.has(key));
  /** Sessions that a leaf a window placed shows. */
  const placedByWindow = sessionsOf([...staying].flatMap(([key, leaf]) => (isGivingWay(key, leaf) ? [] : [leaf])));

  const added = new Set<string>();
  const held = new Set<string>();
  const unconfirmed = new Set<string>();
  for (const [key, leaf] of mineLeaves) {
    const known = baseLeaves.get(key);
    if (theirLeaves.has(key)) continue;
    // Not moved here since the last document, and gone from its place in this one: another window closed
    // or moved it, unless that is where this window's own put moved it before it came back here.
    if (known && (nameless(leaf) || stayingSessions.has(sessionOf(leaf)) || stayingLeafIds.has(leaf.leafId)
      // A browser or file pane has no session: its leaf id says whether the document still has it.
      || (leaf.paneKind ? !theirLeafIds.has(leaf.leafId)
        : sessionOf(leaf) === sessionOf(known) && !theirSessions.has(sessionOf(leaf))))) continue;
    if (nameless(leaf)) held.add(key);
    else if (leaf.paneKind) {
      if (!stayingLeafIds.has(leaf.leafId)) added.add(key);
    }
    else {
      const session = sessionOf(leaf);
      if (placedByWindow.has(session) || (baseSessions.has(session) && !theirSessions.has(session))) continue;
      const existence = theirSessions.has(session) ? "live" : confirm(key, session);
      if (existence === "live") {
        added.add(key);
        if (!isOwnerPlaced(key, leaf)) placedByWindow.add(session);
      }
      if (existence === "unknown") {
        held.add(key);
        unconfirmed.add(key);
      }
    }
  }
  const openedHere: { tab: SharedTab; existence: Existence }[] = [];
  for (const [key, leaf] of displaced) {
    const session = sessionOf(leaf);
    if (theirSessions.has(session) || placedByWindow.has(session)) continue;
    const own = mine.find((tab) => paneLeaves(tab.paneTree).some((item) => paneKey(tab.id, item.leafId) === key));
    const tab = ownerTab(session, own?.label ?? "", leaf);
    const existence = confirm(paneKey(tab.id, `${OWNER_PANE_PREFIX}${session}`), session);
    if (existence === "gone") continue;
    placedByWindow.add(session);
    openedHere.push({ tab, existence });
  }
  const placed = new Set<string>();
  const taken = new Set<string>();
  const place = (key: string): SharedLeaf | null => {
    const leaf = staying.get(key) ?? (added.has(key) ? mineLeaves.get(key) : undefined);
    if (!leaf || placed.has(key)) return null;
    const session = sessionOf(leaf);
    if (session && (taken.has(session) || (isGivingWay(key, leaf) && placedByWindow.has(session)))) return null;
    placed.add(key);
    if (session) taken.add(session);
    return session && added.has(key) ? { ...leaf, backendSessionId: session } : leaf;
  };
  /** The leaves of `trees` in one tree: shaped as the first, the others' own leaves beside their neighbours. */
  const placeTrees = (tabId: string, trees: (SharedPane | null | undefined)[]): SharedPane | null => {
    const [shape, ...rest] = trees.filter((tree): tree is SharedPane => Boolean(tree));
    let result = mapPane(shape ?? null, (leaf) => place(paneKey(tabId, leaf.leafId)));
    for (const tree of rest) {
      for (const leaf of paneLeaves(tree)) {
        const kept = place(paneKey(tabId, leaf.leafId));
        if (kept) result = insertLeaf(result, tree, kept);
      }
    }
    return result;
  };

  // Order is edited like the rest: a tab moved here goes to its new neighbours, one moved on both
  // sides stays where the document has it.
  const theirOrder = tabIdsOf(theirs);
  // Of two that changed places there, the one moved here as well was not moved.
  const ownMoves = movedIds(seenOrder, mineOrder, (id) => (movedHere.includes(id) ? 0 : 1));
  // Tabs that came since lie behind the rest: the one behind more of them is likely to have moved there.
  const cameBefore = (id: string) => theirOrder.slice(0, theirOrder.indexOf(id)).filter((other) => !baseTabs.has(other)).length;
  // One that a put without an answer moved first has surely moved since, if that put arrived.
  const movedAgain = new Set(arrivable.flatMap((sent) => {
    const moved = movedIds(tabIdsOf(sent), theirOrder);
    const unsureIds = maybeMovedIds(tabIdsOf(sent), theirOrder, moved);
    return [...moved].filter((id) => !unsureIds.has(id));
  }));
  const rankThere = (id: string) => (movedAgain.has(id) ? 0
    : 1 - (cameBefore(id) - (ownMoves.has(id) ? 1.5 : 0)) / (theirOrder.length + 2));
  let theirMoves = base ? movedIds(tabIdsOf(base), theirOrder, rankThere) : new Set<string>();
  let theirsBefore = tabIdsOf(base ?? []);
  let orderBefore = seen ? seenOrder : [];
  // Nearer to what a put without an answer said than to the last document, or with a tab only that put
  // had: it arrived, and only what was moved since is still to be sent.
  for (const sent of arrivable) {
    const since = movedIds(tabIdsOf(sent), theirOrder);
    const isNearer = since.size < theirMoves.size
      || (since.size === theirMoves.size && sent.some((tab) => theirTabs.has(tab.id) && !baseTabs.has(tab.id)));
    if (isNearer) {
      theirMoves = since;
      theirsBefore = orderBefore = tabIdsOf(sent);
    }
  }
  const unsure = maybeMovedIds(theirsBefore, theirOrder, theirMoves, rankThere);
  const isNaming = keepsNames || theirs.some((tab) => tab.customLabel !== undefined);
  /** The names that the document cannot hold; they stay in the view. */
  const keptHere = new Map<string, string>();

  /** The tabs of `theirs` with the edits made here, also where no pane is left to send. */
  const titled = new Map<string, SharedTab>();

  const fromTheirs = theirs.flatMap((their): SharedTab[] => {
    const own = mineTabs.get(their.id);
    // Placed here and by the owner at once: what was done to the tab since is measured from a new one.
    const isPlacedTwice = !seenTabs.has(their.id) && !baseTabs.has(their.id) && their.id.startsWith(OWNER_TAB_PREFIX);
    const asPlaced = (tab: SharedTab): SharedTab => ({
      ...tab, pinned: false, customLabel: undefined,
      paneTree: mapPane(tab.paneTree, (leaf) => (isOwnerPlaced(paneKey(tab.id, leaf.leafId), leaf) ? leaf : null)),
    });
    const left = own && seenTabs.has(their.id) ? undefined : parted.find(({ now }) => now.id === their.id);
    const edited = own ?? left?.now;
    const seenTab = left ? left.before : isPlacedTwice && own ? asPlaced(own) : seenTabs.get(their.id);
    const baseTab = left ? left.before : isPlacedTwice ? asPlaced(their) : baseTabs.get(their.id);
    /**
     * What an edit of `read` starts from here and in the document. Where the document has what a put
     * without an answer changed it to, that is what was sent: only an edit made since is left.
     */
    const startOf = (read: (tab: SharedTab) => unknown): [before: SharedTab | undefined, known: SharedTab | undefined] => {
      const sent = arrivable.flat().find((tab) => tab.id === their.id && same(read(tab), read(their)) && !(seenTab && same(read(tab), read(seenTab))));
      return sent ? [sent, sent] : [seenTab, baseTab];
    };
    // A field only this window changed applies; one both changed is taken as the document has it.
    const mineOf = <Key extends keyof SharedTab>(field: Key): SharedTab[Key] => {
      const [before, known] = startOf((tab) => tab[field]);
      return edited && before && known && !same(edited[field], before[field]) && same(their[field], known[field]) ? edited[field] : their[field];
    };
    const customLabel = (): string | undefined => {
      const [before, known] = startOf((tab) => tab.customLabel ?? "");
      const name = edited?.customLabel ?? "";
      const isRenamed = before !== undefined && name !== (before.customLabel ?? "");
      if (edited && isRenamed && !(left && their.customLabel === "") && (their.customLabel ?? "") === (known?.customLabel ?? "")) return name;
      // A name given here that the document lacks. An empty one there was cleared by a person.
      if (!name || their.customLabel !== undefined) return their.customLabel;
      if (isNaming) return name;
      keptHere.set(their.id, name);
      return their.customLabel;
    };
    const isOlder = (field: GivenField) => replacedIn(their.id, field).includes(their[field] ?? "");
    // Who marks it unpinned had seen the pin that this window still knows.
    const pinned = left && their.unpinned && !left.before.unpinned ? false : own && isOlder("pinned") ? own.pinned : mineOf("pinned");
    const tab = withName({
      ...withPin(their, pinned, Boolean(their.unpinned) || their.pinned),
      label: own && isOlder("label") ? own.label : mineOf("label"),
    }, own && isOlder("customLabel") ? own.customLabel ?? "" : customLabel());
    if (!their.paneTree) {
      if (hadTabs.has(their.id) && !own) return [];
      const content = mineOf("content") ?? their.content;
      return [content ? { ...tab, content } : tab];
    }
    const [before, known] = startOf((tab) => mapPane(tab.paneTree, ({ leafId }) => ({ type: "leaf", leafId, backendSessionId: "" })));
    const { paneTree: theirTree } = their;
    const isOlderTree = replacedIn(their.id, "panes").some((value) => {
      const old = JSON.parse(String(value)) as SharedPane;
      return arrangementOf(old, theirTree)?.type === "split" && isArrangedAlike(old, theirTree);
    });
    const shape = own?.paneTree && isOlderTree ? own.paneTree : own?.paneTree && before?.paneTree && known?.paneTree
      ? arranged(own.paneTree, before.paneTree, known.paneTree, theirTree) : null;
    titled.set(their.id, tab);
    const paneTree = placeTrees(their.id, [shape, their.paneTree, own?.paneTree]);
    return paneTree ? [{ ...tab, paneTree }] : [];
  });
  // Among the tabs that stay: a place beside a closed one is none.
  // Of two that changed places, the one closed here, where another window keeps it, was not moved.
  const staysThere = new Set(tabIdsOf(fromTheirs));
  const isStaying = (id: string) => staysThere.has(id) || (theirTabs.has(id) && mineTabs.has(id));
  const moved = new Set([...movedIds(orderBefore.filter(isStaying), mineOrder, (id) => (movedHere.includes(id) ? 0 : !mineTabs.has(id) ? 2 : ownMoves.has(id) ? 0 : 1))].filter((id) => !theirMoves.has(id) && mineTabs.has(id)));
  // A tab opened since has no place to compare with: one moved here goes where it is here, and one beside a moved one goes along.
  for (const id of movedHere) if (mineTabs.has(id) && theirTabs.has(id) && !baseTabs.has(id)) moved.add(id);
  const [forth, back] = [tabIdsOf(mine), tabIdsOf(mine).reverse()];
  for (const ids of [forth, back]) {
    ids.forEach((id, index) => {
      if (moved.has(ids[index - 1]) && theirTabs.has(id) && !orderBefore.includes(id) && !baseTabs.has(id)) moved.add(id);
    });
  }
  // With the tabs of `theirs` that are left out: one that is still here, or its neighbours, lie where it was.
  const slots = theirOrder.filter((id) => !moved.has(id));
  const inSlots = <Tab extends SharedTab>(list: Tab[]) => list.sort((left, right) => slots.indexOf(left.id) - slots.indexOf(right.id));
  const tabs = fromTheirs.filter((tab) => !moved.has(tab.id));
  // A tab the other side moved or brought back, or one moved here and then closed, is no sign of where
  // its old neighbours are now, unless it lies here like there.
  const strays: ReadonlySet<string> = new Set(slots.filter((id) => (theirMoves.has(id) || unsure.has(id) || (base && !baseTabs.has(id)) || !mineTabs.has(id)) && slots.some((other) => mineOrder.includes(id) && mineOrder.includes(other)
    && (theirOrder.indexOf(other) < theirOrder.indexOf(id)) !== (mineOrder.indexOf(other) < mineOrder.indexOf(id)))));
  const insertTab = (target: SharedTab[], tab: SharedTab) => {
    if (!slots.includes(tab.id)) slots.splice(bestSlot(slots, mineOrder, mineOrder.indexOf(tab.id), strays, unsure, theirTabs.has(tab.id) ? slots.filter((id) => theirOrder.indexOf(id) < theirOrder.indexOf(tab.id)).length : undefined), 0, tab.id);
    target.push(tab);
  };
  const inMineOrder = [...mine].sort((left, right) => mineOrder.indexOf(left.id) - mineOrder.indexOf(right.id));
  inMineOrder.forEach((own) => {
    if (theirTabs.has(own.id)) {
      const tab = moved.has(own.id) && fromTheirs.find((candidate) => candidate.id === own.id);
      if (tab) insertTab(tabs, tab);
    } else if (own.paneTree) {
      const paneTree = placeTrees(own.id, [own.paneTree]);
      // Others may still know a name or pin that was taken off here, also long ago.
      const named = seenTabs.get(own.id) ?? parted.find(({ now }) => now.id === own.id)?.before;
      const isCleared = !own.customLabel && (Boolean(named?.customLabel) || wasGiven(replaced, own.id, "customLabel"));
      const isUnpinned = !own.pinned && (Boolean(named?.pinned) || wasGiven(replaced, own.id, "pinned"));
      if (paneTree) insertTab(tabs, { ...withPin(withName(own, isCleared ? "" : own.customLabel), own.pinned, isUnpinned), paneTree });
    } else if (((base && !isStart) || own.kind !== "terminal") && !baseTabs.has(own.id) && !isWindowOnly(own)) {
      insertTab(tabs, own);
    }
  });

  slots.push(...openedHere.flatMap(({ tab }) => (slots.includes(tab.id) ? [] : [tab.id])));
  inSlots(tabs).push(...openedHere.flatMap(({ tab, existence }) => (existence === "live" ? [tab] : [])));

  const view = tabs.map((tab) => ({
    // A cleared name is news only to a window that still has one.
    ...withName(withPin(tab, tab.pinned, false), keptHere.get(tab.id) ?? (mineTabs.get(tab.id)?.customLabel === undefined ? tab.customLabel || undefined : tab.customLabel)),
    paneTree: mapPane(tab.paneTree, (leaf) => {
      const key = paneKey(tab.id, leaf.leafId);
      const own = mineLeaves.get(key);
      // The pane here is between ids. It is still the one the document names while that did not change.
      return own && nameless(own) && same(leaf, baseLeaves.get(key)) ? own : leaf;
    }),
  }));
  mine.forEach((own) => {
    const at = view.findIndex((tab) => tab.id === own.id);
    if (!own.paneTree) {
      if (at < 0 && isWindowOnly(own) && !baseTabs.has(own.id)) insertTab(view, own);
      return;
    }
    const kept = mapPane(own.paneTree, (leaf) => (held.has(paneKey(own.id, leaf.leafId)) ? leaf : null));
    if (!kept) return;
    if (at < 0) {
      insertTab(view, { ...(titled.get(own.id) ?? own), paneTree: kept });
      return;
    }
    let paneTree = view[at].paneTree;
    for (const leaf of paneLeaves(kept)) paneTree = insertLeaf(paneTree, own.paneTree, leaf);
    view[at] = { ...view[at], paneTree };
  });
  inSlots(view);
  for (const { tab, existence } of openedHere) {
    if (existence === "live") continue;
    view.push(tab);
    for (const leaf of paneLeaves(tab.paneTree)) unconfirmed.add(paneKey(tab.id, leaf.leafId));
  }
  return { tabs, view, unconfirmed, unnamed: new Set([...held].filter((key) => !unconfirmed.has(key))) };
}

/**
 * What this window's next edits are measured against, once it shows `merged`, which is `theirs` with
 * its unsent edits. A tab it did not edit is taken as it reads back here, so whatever the window
 * cannot show or reads differently is never mistaken for an edit; an edited one as `theirs` has it.
 * The order likewise: as it reads back here, unless it holds a move `theirs` does not have. `view` tells,
 * as it also has the tabs that are held back.
 */
function editBaseline(theirs: SharedTab[], merged: SharedTab[], shown: SharedTab[], view = merged): SharedTab[] {
  const mergedTabs = new Map(merged.map((tab) => [tab.id, tab]));
  const shownTabs = new Map(shown.map((tab) => [tab.id, tab]));
  const tabs = theirs.flatMap((their) => (same(mergedTabs.get(their.id), their) ? shownTabs.get(their.id) ?? [] : [their]));
  if (movedIds(tabIdsOf(theirs), tabIdsOf(view)).size > 0) return tabs;
  const byId = new Map(tabs.map((tab) => [tab.id, tab]));
  return inSequence(tabIdsOf(tabs), tabIdsOf(shown).filter((id) => byId.has(id))).flatMap((id) => byId.get(id) ?? []);
}

/**
 * What the edits of a window that has seen no document yet are measured against: the layout it
 * started with, as far as `theirs` still says the same. A pane that shows another session there was
 * is `contested`, as is one that started without a session. What `theirs` lacks is left out of
 * `base`: the layout may be old, so that is no sign that another window closed it. The exception is
 * `closed`, the tabs and panes a document held before and `theirs` may lack for that reason.
 */
function startBaseline(start: SharedTab[], theirs: SharedTab[], closed: ReadonlySet<string>): Pick<LayoutMergeInput, "contested"> & { base: SharedTab[]; seen: SharedTab[] } {
  const theirTabs = new Set(tabIdsOf(theirs));
  const theirLeaves = leavesByKey(theirs);
  const cut = (tabs: SharedTab[], map: (leaf: SharedLeaf, their: SharedLeaf | undefined) => SharedLeaf | null) =>
    tabs.map((tab) => ({
      ...tab, paneTree: mapPane(tab.paneTree, (leaf) => map(leaf, theirLeaves.get(paneKey(tab.id, leaf.leafId)))),
    }));
  const isSame = (leaf: SharedLeaf, their: SharedLeaf) =>
    canonicalSessionId(leaf.backendSessionId) === canonicalSessionId(their.backendSessionId);
  const isReplaced = (leaf: SharedLeaf, their: SharedLeaf) =>
    !leaf.paneKind && Boolean(their.backendSessionId) && !isSame(leaf, their);
  return {
    contested: new Map([...leavesByKey(start)].filter(([key, leaf]) => {
      const their = theirLeaves.get(key);
      return their !== undefined && isReplaced(leaf, their);
    })),
    // The same session can carry another description, which is no other pane.
    base: start.filter((tab) => theirTabs.has(tab.id) || closed.has(tab.id)
      || paneLeaves(tab.paneTree).some((leaf) => closed.has(paneKey(tab.id, leaf.leafId))))
      .map((tab) => ({
        ...tab,
        paneTree: mapPane(tab.paneTree, (leaf) => {
          const key = paneKey(tab.id, leaf.leafId);
          const their = theirLeaves.get(key);
          if (!their) return closed.has(key) ? leaf : null;
          return isReplaced(leaf, their) ? null : isSame(leaf, their) && !leaf.paneKind ? their : leaf;
        }),
      })),
    seen: cut(start, (leaf, their) => (their && isReplaced(leaf, their) ? null : leaf)),
  };
}

/**
 * `tabs` without what `last` held and `now` lacks. A parked layout can lose a pane without anyone
 * closing it, so only what was already gone while the layout was shown counts as closed here.
 */
export function withoutLost(tabs: SharedTab[], last: SharedTab[], now: SharedTab[]): SharedTab[] {
  const lastTabs = new Set(last.map((tab) => tab.id));
  const nowTabs = new Set(now.map((tab) => tab.id));
  const lastLeaves = leavesByKey(last);
  const nowLeaves = leavesByKey(now);
  return tabs.flatMap((tab) => {
    if (!tab.paneTree) return lastTabs.has(tab.id) && !nowTabs.has(tab.id) ? [] : [tab];
    const paneTree = mapPane(tab.paneTree, (leaf) => {
      const key = paneKey(tab.id, leaf.leafId);
      return lastLeaves.has(key) && !nowLeaves.has(key) ? null : leaf;
    });
    return paneTree ? [{ ...tab, paneTree }] : [];
  });
}

/**
 * `tabs`, a layout as it was last read, after an action made `now` of `last`. Only what the action
 * changed is applied: what the layout had lost before, or never read back as it is, stays as it was read.
 */
export function withEdit(tabs: SharedTab[], last: SharedTab[], now: SharedTab[]): SharedTab[] {
  const read = (layout: SharedTab[]) => withoutLost(layout, last, tabs);
  return mergeLayouts({ base: tabs, seen: read(last), mine: read(now), theirs: tabs }).view;
}

/** The order of `tabs` with those of `seen` that were closed since, where `order` had them. */
function withClosed(tabs: SharedTab[], order: readonly string[], seen: SharedTab[] | null): string[] {
  const now = tabIdsOf(tabs);
  const closed = tabIdsOf(seen ?? []).filter((id) => !now.includes(id));
  return withIds(now, order, order.filter((id) => closed.includes(id)));
}

/** `memory` after an edit of the layout that only `mine` tells of. */
export function withMine<Memory extends LayoutSyncMemory>(memory: Memory, mine: SharedTab[]): Memory {
  const { order: last = tabIdsOf(memory.mine), ...rest } = memory;
  const order = withClosed(mine, last, memory.seen);
  const movedHere = withMoves(memory.movedHere ?? [], tabIdsOf(memory.mine), tabIdsOf(mine));
  const seen = new Set(tabIdsOf(memory.seen ?? []));
  // What is in `seen` is compared with that when the edits are sent.
  const replaced = withReplaced(memory.replaced ?? [], memory.mine.filter((tab) => !seen.has(tab.id)), mine);
  return { ...rest, mine, ...(replaced.length > 0 ? { replaced } : {}), ...(movedHere.length > 0 ? { movedHere } : {}), ...(same(order, tabIdsOf(mine)) ? {} : { order }) } as Memory;
}

const isSamePut = (left: SentLayout, right: SentLayout) => left.revision === right.revision && left.tabs === right.tabs;

/** What this window had sent when `doc` is a put of its own whose answer is still out. */
function sentAs(unanswered: readonly SentLayout[], doc: SharedLayout): SentLayout | undefined {
  return unanswered.find((sent) => sent.revision === doc.revision && sent.tabs === canonicalJson(doc.tabs));
}

/** `memory` once `doc` turns out to be a put of it that arrived; `null` when it is none. */
export function withAnswer<Memory extends LayoutSyncMemory>(memory: Memory, doc: SharedLayout): Memory | null {
  const sent = sentAs(memory.unanswered, doc);
  const replaced = memory.known && continues(doc, memory.known) ? withReplaced(memory.replaced ?? [], memory.known.tabs, doc.tabs) : memory.replaced;
  return sent ? { ...memory, known: doc, seen: editBaseline(doc.tabs, doc.tabs, sent.mine), unanswered: [], replaced } : null;
}

/** Whether `doc` is `last` or a later revision of it (see `baseOf`). */
function continues(doc: SharedLayout, last: SharedLayout): boolean {
  return doc.startId
    ? doc.startId === last.startId && doc.revision >= last.revision
    : doc.revision > last.revision || (doc.revision === last.revision && isSameRevision(doc.tabs, last.tabs));
}

const GIVEN_FIELDS: readonly GivenField[] = ["label", "customLabel", "pinned"];

/** How many earlier values of one field are kept, and how many places that panes left. */
const MAX_REPLACED = 4;
const MAX_LEFT_PLACES = 64;

/** Whether the tab had a name or the pin before: no name and no pin are replaced values too. */
const wasGiven = (replaced: readonly ReplacedValue[], tabId: string, field: GivenField): boolean => replaced
  .some(([id, name, value]) => id === tabId && name === field && Boolean(value));

/** `replaced` for the tabs of `now`, with what each had in `before` and has no more. */
function withReplaced(replaced: readonly ReplacedValue[], before: SharedTab[], now: SharedTab[]): ReplacedValue[] {
  const beforeTabs = new Map(before.map((tab) => [tab.id, tab]));
  const valuesOf = (tab: SharedTab, field: ReplacedValue[1], last: string | boolean | undefined, isNow: (old: string | boolean) => boolean) => {
    const values = replaced.flatMap(([id, name, old]) => (id === tab.id && name === field ? [old] : []));
    return [...new Set([...values, ...(last === undefined ? [] : [last])])].filter((old) => !isNow(old))
      .slice(-MAX_REPLACED).map((old): ReplacedValue => [tab.id, field, old]);
  };
  const given = now.flatMap((tab) => {
    const last = beforeTabs.get(tab.id);
    const { paneTree } = tab;
    return [
      // No name at all is no older one: an empty name is what a person cleared.
      ...GIVEN_FIELDS.flatMap((field) => (field === "label" && tab.kind === "terminal" ? []
        : valuesOf(tab, field, last?.[field], (old) => old === (tab[field] ?? "")))),
      ...(paneTree ? valuesOf(tab, "panes", last?.paneTree ? canonicalJson(arrangementOf(last.paneTree)) : undefined,
        (old) => isArrangedAlike(JSON.parse(String(old)) as SharedPane, paneTree)) : []),
    ];
  });
  const leaves = leavesByKey(now);
  // A pane that moved keeps its leaf, also when its session got another id since.
  const shown = new Set([...leaves.values()].flatMap((leaf) => [leaf.leafId, leaf.backendSessionId]).filter(Boolean));
  const left = before.flatMap((tab) => paneLeaves(tab.paneTree)
    .filter((leaf) => shown.has(leaf.leafId) || shown.has(leaf.backendSessionId)).map((leaf): ReplacedValue => [tab.id, "place", leaf.leafId]));
  const places = new Map([...replaced.filter(([, field]) => field === "place"), ...left]
    .map((place): [string, ReplacedValue] => [paneKey(place[0], String(place[2])), place]));
  return [...given, ...[...places].flatMap(([key, place]) => (leaves.has(key) ? [] : [place])).slice(-MAX_LEFT_PLACES)];
}

/** `tabs` with those of `more` it lacks. */
function withOthers(tabs: SharedTab[], more: SharedTab[]): SharedTab[] {
  const ids = new Set(tabIdsOf(tabs));
  return [...tabs, ...more.filter((tab) => !ids.has(tab.id))];
}

/** Of panes that no document ever named, as the owner restarted them before it listed them: the newest are kept. */
const MAX_SHOWN_SINCE = 256;

/** `shown` (see `LayoutSyncMemory.shownSince`) with the panes of `tabs`, less `left`, and without what `seen` names by now. */
export function withShown(shown: readonly ShownPane[], seen: SharedTab[] | null, tabs: SharedTab[], left: SharedTab[] = []): ShownPane[] {
  const seenIds = new Set([...leavesByKey(seen ?? []).values()].map((leaf) => leaf.backendSessionId));
  const leftKeys = leavesByKey(left);
  const more = [...leavesByKey(tabs)].map(([key, leaf]): ShownPane => [key, leaf.backendSessionId])
    .filter(([key, id]) => id && !leftKeys.has(key) && !shown.some((other) => other[0] === key && other[1] === id));
  return [...shown, ...more].filter(([, id]) => !seenIds.has(id)).slice(-MAX_SHOWN_SINCE);
}

/**
 * `withoutLost` for a layout that was saved and restored: `last` is how it was read before the save,
 * `restored` how it came back. What was not edited, so is the same in `tabs` and `last`, takes the form
 * it came back in: whatever a restart rewrites, such as a label or an agent type, is then no edit.
 */
function asRestored(tabs: SharedTab[], last: SharedTab[], restored: SharedTab[]): SharedTab[] {
  const tabsBefore = new Map(tabs.map((tab) => [tab.id, tab]));
  const lastTabs = new Map(last.map((tab) => [tab.id, tab]));
  const restoredTabs = new Map(restored.map((tab) => [tab.id, tab]));
  const lastLeaves = leavesByKey(last);
  const restoredLeaves = leavesByKey(restored);
  const kept = withoutLost(tabs, last, restored).map((tab) => {
    const before = tabsBefore.get(tab.id);
    const read = lastTabs.get(tab.id);
    const now = restoredTabs.get(tab.id);
    if (!before || !read || !now) return tab;
    const formOf = <Key extends keyof SharedTab>(field: Key): SharedTab[Key] =>
      same(before[field], read[field]) ? now[field] : tab[field];
    return {
      ...withName(tab, formOf("customLabel")),
      kind: formOf("kind"),
      label: formOf("label"),
      pinned: formOf("pinned"),
      content: formOf("content"),
      paneTree: same(before.paneTree, read.paneTree) ? now.paneTree : mapPane(tab.paneTree, (leaf) => {
        const key = paneKey(tab.id, leaf.leafId);
        return same(leaf, lastLeaves.get(key)) ? restoredLeaves.get(key) ?? leaf : leaf;
      }),
    };
  });
  if (movedIds(tabIdsOf(tabs), tabIdsOf(last)).size > 0) return kept;
  const byId = new Map(kept.map((tab) => [tab.id, tab]));
  return inSequence(tabIdsOf(kept), tabIdsOf(restored).filter((id) => byId.has(id))).flatMap((id) => byId.get(id) ?? []);
}

/**
 * `memory` for the layout `restored`, which was not on screen since it was read. What it lost since was
 * closed by nobody. What `seen` held and the last read lacked was closed here: it stays, and with it
 * the close. `isRestored` tells that it went through a save and a restart.
 *
 * Known limit: a kill between an edit and the next save loses that edit. It can show a closed tab
 * again; it never closes one.
 */
export function takenUp<Memory extends LayoutSyncMemory>(memory: Memory, restored: SharedTab[], isRestored: boolean): Memory {
  const sent = new Set([...memory.known?.tabs ?? [], ...memory.unanswered.flatMap(({ mine }) => mine)].map((tab) => tab.id));
  const absent = (isRestored
    ? memory.mine.filter((tab) => !tab.paneTree && sent.has(tab.id)).map((tab) => tab.id)
    : memory.absent ?? []).filter((id) => !restored.some((tab) => tab.id === id));
  const absentAmong = isRestored ? tabIdsOf(memory.mine) : memory.absentAmong ?? tabIdsOf(memory.mine);
  const movedHere = withMoves(memory.movedHere ?? [], tabIdsOf(memory.mine), tabIdsOf(restored));
  const now = withAbsent(restored, inOrderOf(memory.mine, absentAmong), absent, movedHere);
  const before = leavesByKey(memory.mine);
  const left = leavesByKey(now);
  const take = (tabs: SharedTab[]) => (isRestored ? asRestored : withoutLost)(tabs, memory.mine, now);
  return {
    ...memory,
    seen: memory.seen && take(memory.seen),
    ...(memory.shownSince ? { shownSince: memory.shownSince.filter(([key]) => !before.has(key) || left.has(key)) } : {}),
    unanswered: memory.unanswered.map((sent) => ({ ...sent, mine: take(sent.mine) })),
    mine: now,
    absent,
    ...(absent.length > 0 ? { absentAmong } : {}),
    ...(movedHere.length > 0 ? { movedHere } : {}),
  };
}

/** The tabs of `tabs` that `order` names, in that order. */
function inOrderOf<Tab extends { id: string }>(tabs: readonly Tab[], order: readonly string[]): Tab[] {
  return order.flatMap((id) => tabs.find((tab) => tab.id === id) ?? []);
}

/** `tabs` with the tabs `absent` of `last`, where they were there. */
function withAbsent<Tab extends { id: string }>(
  tabs: Tab[], last: readonly Tab[], absent: readonly string[], movedHere: readonly string[] = [],
): Tab[] {
  if (absent.length === 0) return tabs;
  const all = [...tabs];
  const lastIds = tabIdsOf(last);
  // A tab moved here since does not take its old neighbours along.
  const moved = movedIds(lastIds, tabIdsOf(tabs), (id) => (movedHere.includes(id) ? 0 : 1));
  last.forEach((tab, index) => {
    if (!absent.includes(tab.id) || all.some((other) => other.id === tab.id)) return;
    let cost = 0;
    let best = { at: 0, cost };
    all.forEach(({ id }, position) => {
      const place = lastIds.indexOf(id);
      if (place >= 0) cost += (moved.has(id) ? 1 : 2) * (place < index ? -1 : 1);
      if (cost < best.cost) best = { at: position + 1, cost };
    });
    all.splice(best.at, 0, tab);
  });
  return all;
}

/** `order` with the ids `extra` of `last`, where they were there. */
function withIds(order: readonly string[], last: readonly string[], extra: readonly string[]): string[] {
  const named = (ids: readonly string[]) => ids.map((id) => ({ id }));
  return tabIdsOf(withAbsent(named(order), named(last), extra));
}

/** The tab for a session that has no place. Its ids come from the session, so two windows writing at once name the same tab. */
function ownerTab(session: string, label: string, leaf: Partial<SharedLeaf>): SharedTab {
  return {
    id: `${OWNER_TAB_PREFIX}${session}`,
    kind: "terminal",
    label: label || "Terminal",
    pinned: false,
    paneTree: { ...leaf, type: "leaf", leafId: `${OWNER_PANE_PREFIX}${session}`, backendSessionId: session },
  };
}

/** Adds the running panes of the worktree that `tabs` does not name, each in a tab of its own. */
export function withUnplacedSessions(tabs: SharedTab[], named: SharedTab[], owner: OwnerSessionList): SharedTab[] {
  const sessions = new Set([...leavesByKey(named).values()].map((leaf) => leaf.backendSessionId));
  const missing = owner.rows.filter((row) => row.inWorktree && !row.background && (row.running || row.held)
    && !named.some((tab) => tab.id === `${OWNER_TAB_PREFIX}${row.sessionId}`)
    && !sessions.has(row.sessionId) && !(row.recoveredFrom && sessions.has(row.recoveredFrom)));
  return [...tabs, ...missing.map((row) => ownerTab(row.sessionId, row.label ?? "",
    sharedAgentIdentity({ id: row.sessionId, backendSessionId: row.sessionId, ...row })))];
}

/**
 * Keeps one document in step with the local layout. Local changes are published against the last
 * revision seen, and every document, whether it came from a poll or answers a put, takes one path:
 * this window's unsent edits are put onto it, then it is recorded and shown. Polls and puts take
 * turns on that path, so neither ever judges a layout the other is still changing.
 *
 * A failed poll or publish is reported and the loop keeps going: a transient host or transport
 * failure must not silently stop syncing for the rest of the session.
 */
export function createLayoutSyncLoop({
  transport,
  isPaired,
  ownerSessions,
  hasEnded = () => false,
  isOver: askIsOver = async () => false,
  canSeed,
  placesTabless,
  readLocal,
  applyRemote,
  onPublished,
  onError,
  debounceMs = 300,
  resume,
  start: startedWith,
  published,
  onDocument,
  onPut,
  isEvicted,
  isSameOwner,
  ownerEpoch = () => null,
  listWait = { since: null },
}: LayoutSyncLoopOptions): LayoutSyncLoop {
  // The document last read from or accepted by the owner; `null` until it answered once.
  let known: SharedLayout | null = null;
  // What this window read back when it showed that document (see `editBaseline`); before the first
  // one, the layout it started with.
  let seen: SharedTab[] | null = null;
  // Panes kept out of the document until the owner lists them.
  let doubted: ReadonlySet<string> = new Set();
  // A read document still being merged and shown.
  let adopting: Promise<unknown> | null = null;
  let publishing: Promise<void> | null = null;
  // The last put, until its answer is in the memory.
  let putting: Promise<unknown> = Promise.resolve();
  let stopped = false;
  // Polling lives on timers and a pass sets none, so a loop does only one of them.
  let mode: "loop" | "pass" | null = null;
  let passing: Promise<"settled" | "unsettled"> | null = null;
  // The next publish: a debounced edit or a retry.
  let publishWait: Wait | null = null;
  // A local change that still has to be published.
  let pending = false;
  let rebases = 0;
  // Attempts in a row before the owner said whether it takes a first document.
  let undecided = 0;
  // Applies that failed in a row, and when the next one may be tried, whichever path comes to it.
  let failedApplies = 0;
  let applyAt = 0;
  // Puts in a row that failed for a passing reason.
  let failedPuts = 0;
  // Questions about panes have a wait of their own, which no local edit shortens. While it lasts,
  // only a session that was not asked about yet is asked about.
  let questionWait: Wait | null = null;
  let questionRounds = 0;
  let askedAbout: ReadonlySet<string> = new Set();
  const lost = new Set<string>();
  const named = new Set<string>(resume?.named);
  // When each pane still without a tab was first listed.
  let tablessSince = new Map<string, number>();
  let hasRead = false;
  let placementTimer: ReturnType<typeof setTimeout> | null = null;
  let placementAt = 0;
  // The owner could not be read for a while, so an announcement may have been missed.
  let missedPanes = false;
  let placementDue = false;
  // Puts not answered since the last recorded document: the owner may have saved any of them. One that
  // is still the owner's document is known by its content. In one another device wrote since, a name,
  // a pin, the splits of a tab or the order that are as such a put said came from it. Nothing tells of
  // the rest: a tab first sent with such a put stays when that document lacks it, so none is lost, but
  // a closed one can come back, and what another device set back to what it was is sent again.
  let unanswered: SentLayout[] = [];
  let shownSince: readonly ShownPane[] = [];
  let namesDroppedBy = resume?.namesDroppedBy;
  let absent = resume?.absent ?? [];
  let movedHere = resume?.movedHere ?? [];
  let absentAmong = resume?.absentAmong ?? tabIdsOf(resume?.mine ?? []);
  let parted = resume?.parted ?? [];
  let lastMine: SharedTab[] = resume?.mine ?? [];
  let order: readonly string[] = resume?.order ?? tabIdsOf(lastMine);
  let seenOrder: readonly string[] = resume?.seenOrder ?? tabIdsOf(resume?.seen ?? []);
  let replaced = resume?.replaced ?? [];
  // What the values set here replace: `seen`, and the tabs it lacks as they were then.
  let valuesFrom: SharedTab[] = withOthers(resume?.seen ?? [], resume?.mine ?? []);
  // `resume` was not compared yet with the layout as it is now (see `takenUp`).
  let isResuming = resume !== undefined;
  // Whether the owner answered since it was last out of reach. Nothing is sent before: a put that
  // never got there cannot be told later from the same edit made by another device.
  let isReached = resume === undefined;
  // Whether the owner refused a read for good (neither out of reach nor a passing failure).
  let isRefused = false;
  // Ends the wait for the answer of a long poll, which an owner out of reach may never give.
  let readAgain: (() => void) | null = null;
  // A pending back-off after an empty poll. Its timer is separate from the publish debounce so a
  // local change can never cancel the pause and strand the poll loop.
  let paused: (() => void) | null = null;

  // A host that is down would otherwise report the same failure every second.
  // The session list and an apply fail on their own: a document that still arrives ends neither run.
  const failing = new Set<"document" | "sessions" | "apply">();
  function fail(error: unknown, source: "document" | "sessions" | "apply" = "document") {
    if (failing.has(source)) return;
    failing.add(source);
    onError?.(error);
  }
  function healthy(source: "document" | "sessions" | "apply" = "document") {
    failing.delete(source);
  }
  const isAwaitingRead = () => known === null && !isRefused;

  function later(run: () => void, delayMs: number): Wait {
    return mode === "pass" ? {} : { timer: setTimeout(run, delayMs) };
  }

  function clearPublishWait() {
    clearTimeout(publishWait?.timer);
    publishWait = null;
  }

  function clearWaits() {
    clearPublishWait();
    stopAsking();
    if (placementTimer !== null) clearTimeout(placementTimer);
    placementTimer = null;
    applyAt = 0;
  }

  function remembered(tabs: SharedTab[]) {
    for (const leaf of leavesByKey(tabs).values()) if (leaf.backendSessionId) named.add(leaf.backendSessionId);
  }

  /** `replaced` with what the edits not sent yet replaced. */
  const replacedNow = () => withReplaced(replaced, valuesFrom, lastMine);

  function record(doc: SharedLayout, replacedHere = replacedNow()) {
    replaced = known && continues(doc, known) ? withReplaced(replacedHere, known.tabs, withOthers(doc.tabs, lastMine)) : replacedHere;
    known = doc;
    if (!stopped) onDocument?.(doc);
    remembered(doc.tabs);
    unanswered = [];
    if (doc.revision > 0) listWait.since = null;
  }

  /** Whether this window changed anything since `doc`. */
  function hasUnsent(doc: SharedLayout): boolean {
    // A pane its owner did not confirm yet is no reason to write.
    const confirm = (key: string): Existence => (doubted.has(key) ? "unknown" : "live");
    return !same(mergeLayouts({ base: doc.tabs, seen, mine: lastMine, theirs: doc.tabs, isLocalId, confirm }).tabs, doc.tabs);
  }

  function noteShown(tabs: SharedTab[]) {
    shownSince = withShown(shownSince, seen, tabs);
  }

  /** The layout as it is now. */
  function readAs(tabs: SharedTab[]) {
    // The last pane of a tab can end here before the document says who else has one in it.
    // By then it is also forgotten that its pin was taken off.
    parted = withParted(parted, partedOf(lastMine, tabs).filter(({ before, now, isEdited }) => isEdited || (before.pinned && !now.pinned)));
    movedHere = withMoves(movedHere, tabIdsOf(lastMine), tabIdsOf(tabs), (id) => !seen || seen.some((tab) => tab.id === id));
    lastMine = tabs;
    order = withClosed(tabs, order, seen);
  }

  /** What the edits from here on are measured against, and what this window showed then. */
  function measureFrom(tabs: SharedTab[], shown: SharedTab[] = tabs) {
    seen = tabs;
    const [ids, all, now] = [tabIdsOf(tabs), tabIdsOf(shown), tabIdsOf(lastMine)];
    seenOrder = withIds(ids, withIds(all, order, order.filter((id) => !all.includes(id))), all.filter((id) => !ids.includes(id)));
    // A closed tab lies where the document has it now, unless that says no other place.
    if (movedIds(seenOrder, order).size > movedIds(seenOrder, now).size) order = withIds(now, seenOrder, ids.filter((id) => !now.includes(id)));
    // Where the document has no place for a tab yet, a move of it is still to be sent.
    movedHere = movedHere.filter((id) => (now.includes(id) && !ids.includes(id)) || movedIds(seenOrder, now, (other) => (other === id ? 0 : 1)).has(id));
    valuesFrom = withOthers(tabs, lastMine);
    noteShown(lastMine);
  }

  /**
   * The part of the last document that `doc` can have changed: what `doc` lacks of it was closed, and
   * anything else is kept. The one rule for a document that is not simply the next revision:
   *
   * - `doc` continues the known one if it has the same start and no lower revision. An older daemon names
   *   no start: then a higher revision continues it, and an equal one does if it says the same.
   * - Otherwise the owner dropped or lost the known document, or went back to an older copy, and somebody
   *   began it again. Nobody can tell a tab closed there from one its writer never saw, so nothing counts as
   *   closed: a closed tab that returns can be closed again, a lost one is gone. A tab both have does not
   *   help: the writer may have been away since an older revision.
   *   For the same reason a value there (a name, a pin, splits and ratios, the tab of a pane) counts as older
   *   only if this window knows that the one here replaced it. Of two others the document's stays. That
   *   holds for every tab no known document led to, also when a later revision brings it back; only the
   *   tab of a pane is judged once, as two windows would go on moving it back.
   * - If `doc` names no start, a guess: if the same daemon still runs and `doc` has a tab of the known
   *   one that a window made, its writer knew that document, and what it left out was closed. An owner makes
   *   its own tabs again by itself, so those say nothing.
   */
  async function baseOf(doc: SharedLayout): Promise<SharedTab[] | null> {
    const last = known;
    if (!last) return null;
    if (continues(doc, last)) return last.tabs;
    if (doc.startId) return heldBefore(doc.tabs, last.tabs);
    const made = new Set(last.tabs.flatMap(({ id }) => (id.startsWith(OWNER_TAB_PREFIX) ? [] : [id])));
    const isKnownToWriter = doc.tabs.some(({ id }) => made.has(id)) && await isSameOwner?.() === true;
    return isKnownToWriter ? last.tabs : heldBefore(doc.tabs, last.tabs);
  }

  /** This window's own earlier write: what it showed then is what its edits since differ from. */
  function recordOwn(doc: SharedLayout, sent: { mine: SharedTab[] }) {
    record(doc);
    measureFrom(editBaseline(doc.tabs, doc.tabs, sent.mine), sent.mine);
    pending = true;
  }

  /** `tabs`, read from the layout, with those it still lacks since a restart. */
  function withUnrestored(tabs: SharedTab[]): SharedTab[] {
    absent = absent.filter((id) => !tabs.some((tab) => tab.id === id));
    return withAbsent(tabs, inOrderOf(lastMine, absentAmong), absent, withMoves(movedHere, tabIdsOf(lastMine), tabIdsOf(tabs)));
  }

  /** `null` when the local layout could not be read: publishing then would blank the document. */
  function localDocument(): SharedTab[] | null {
    try {
      const read = readLocal();
      if (read && isResuming) takeUp(read, false);
      const tabs = read && withUnrestored(read);
      if (tabs) {
        readAs(tabs);
        noteShown(tabs);
        remembered(tabs);
      }
      return tabs;
    } catch (error) {
      fail(error);
      return null;
    }
  }

  function memory(): LayoutSyncMemory {
    const replacedHere = replacedNow();
    return { known, seen, unanswered, doubted, mine: lastMine, named, ...(shownSince.length > 0 ? { shownSince } : {}), ...(namesDroppedBy ? { namesDroppedBy } : {}), ...(absent.length > 0 ? { absent, absentAmong } : {}), ...(movedHere.length > 0 ? { movedHere } : {}), ...(parted.length > 0 ? { parted } : {}), ...(replacedHere.length > 0 ? { replaced: replacedHere } : {}),
      ...(same(order, tabIdsOf(lastMine)) ? {} : { order }), ...(!seen || same(seenOrder, tabIdsOf(seen)) ? {} : { seenOrder }) };
  }

  function takeUp(now: SharedTab[], isRestored: boolean) {
    isResuming = false;
    const taken = takenUp(memory(), now, isRestored);
    ({ seen, unanswered, shownSince = [], absent = [], absentAmong = [], movedHere = [] } = taken);
    const ids = tabIdsOf(seen ?? []);
    seenOrder = withIds(ids, seenOrder, seenOrder.filter((id) => !ids.includes(id) && taken.mine.some((tab) => tab.id === id)));
    readAs(taken.mine);
  }

  if (resume) {
    ({ known, seen, unanswered, doubted, shownSince = [] } = resume);
    pending = true;
    if (startedWith) takeUp(startedWith, true);
    localDocument();
  } else {
    seen = startedWith ?? localDocument();
    valuesFrom = seen ?? [];
    seenOrder = tabIdsOf(seen ?? []);
  }
  // The document may have changed in any way since, so the first read asks for whatever it is, as
  // does the one after a document that could not be judged.
  let unread = true;
  /** Set by `readAgain()` and cleared only when a fresh read (`after === null`) is sent. */
  let freshReadDue = false;

  type Rebased = {
    merged: MergedLayout;
    mine: SharedTab[];
    owner: OwnerSessionList | null;
    confirm: (key: string, backendSessionId: string) => Existence;
  };

  const isLocalId = isPaired ? isPairedProxySessionId : undefined;

  /**
   * This window's edits since `base` on top of `theirs`. With `check`, a pane only this window has is
   * published only once the owner lists it: another window may have closed it in a document this one
   * never saw. With `later` such a pane stays in the view and the owner is asked by the next
   * publish instead. With `fromStart`, the revision of `theirs`, this window has seen no document
   * yet, so its edits are those since it started, and `base` is not used. With `seed`, the panes of the worktree that no window placed are added. With
   * `place` the owner is asked for panes that wait for a tab even when no other question is open.
   */
  async function rebase(
    theirs: SharedTab[], base: SharedTab[] | null,
    { check, seed, place = false, later = false, fromStart, revision }:
      { check: boolean; seed: boolean; place?: boolean; later?: boolean; fromStart?: number; revision?: number },
  ): Promise<Rebased | null> {
    const before = localDocument();
    if (before === null) return null;
    const isStart = fromStart !== undefined && seen !== null;
    // An owner at a lower revision than the saved one lost documents: what it lacks was not closed.
    const since = fromStart !== undefined && seen
      ? startBaseline(seen, theirs, new Set(published && fromStart >= published.revision ? published.ids : []))
      : { base, seen };
    // Only in the document that brought such a tab back is a missing name or pin no edit.
    const isNext = revision === (known?.revision ?? 0) + 1;
    const returning = parted.filter(({ isEdited }) => isEdited || isNext);
    const isBegunAgain = fromStart !== undefined || base !== known?.tabs;
    const questioned = new Set<string>();
    // As doubted when asked: the answer still judges these panes after the document was sent.
    const doubts = doubted;
    const doubtful = (key: string) => check || doubts.has(key);
    const presume = (key: string, session: string): Existence => {
      if (!doubtful(key)) return "live";
      if (hasEnded(session)) return "gone";
      // Without a list the owner itself drops what it closed.
      if (!ownerSessions) return "live";
      if (!lost.has(session)) questioned.add(session);
      return "unknown";
    };
    const offered = unanswered.map((sent) => sent.mine);
    const arrivable = unanswered.filter((sent) => !sent.isUnreached).map((sent) => sent.mine);
    // Whether a pane's unknown id is an earlier one of the session in the document, only the owner's list tells.
    let isNameAsked = false;
    const presumeFormer = (session: string) => {
      if (hasEnded(session)) return false;
      isNameAsked = true;
      if (ownerSessions) questioned.add(session);
      return true;
    };
    // Which side a contested pane belongs to is asked before the document is shown.
    const contenders = new Set<string>();
    const presumeOver = (session: string) => {
      if (hasEnded(session)) return true;
      contenders.add(session);
      if (ownerSessions) questioned.add(session);
      return false;
    };
    const presumed = mergeLayouts({
      ...since, isStart, mine: before, order, seenOrder, movedHere, offered, arrivable, shownSince, parted: returning, theirs, keepsNames: !namesDroppedBy, replaced: replacedNow(), isBegunAgain, isLocalId, confirm: presume, isFormer: presumeFormer, isOver: presumeOver,
    });
    const due = questionWait === null;
    const asked = new Set([...questioned].filter((session) => due || !askedAbout.has(session)));
    if (!ownerSessions || (later && contenders.size === 0 && !isNameAsked) || (asked.size === 0 && !seed && !place)) return { merged: presumed, mine: before, owner: null, confirm: presume };
    askedAbout = new Set([...(due ? [] : askedAbout), ...asked]);

    const answer: { owner: OwnerSessionList | null } = { owner: null };
    const listing = ownerSessions(asked).then((list) => {
      healthy("sessions");
      answer.owner = list;
    }, (error: unknown) => fail(error, "sessions"));
    const over = new Set<string>();
    const judging = Promise.all([...contenders].map(async (session) => {
      if (await askIsOver(session).catch(() => false)) over.add(session);
    }));
    await settledWithin(Promise.all([listing, judging]), ANSWER_WAIT_MS);
    const { owner } = answer;
    const mine = localDocument();
    if (mine === null) return null;
    const live = new Map<string, string>();
    for (const row of owner?.rows ?? []) {
      if (!row.running && !row.held) continue;
      live.set(row.sessionId, row.sessionId);
      if (row.recoveredFrom) live.set(row.recoveredFrom, row.sessionId);
    }
    for (const session of owner?.lost ?? []) lost.add(session);
    for (const session of live.keys()) lost.delete(session);
    // The list can only judge panes that were here when it was asked for.
    const listedFor = leavesByKey(before);
    const currentId = (id: string) => live.get(id) ?? id;
    const judged = new Set([...listedFor.values()].map((leaf) => currentId(leaf.backendSessionId)));
    const confirm = (key: string, session: string): Existence => {
      if (!doubtful(key) || live.has(session)) return "live";
      if (hasEnded(session)) return "gone";
      // A pane opened since is new; one that only got its id since is asked about again.
      if (!judged.has(session)) return listedFor.has(key) ? "unknown" : "live";
      return owner?.ended.has(session) ? "gone" : "unknown";
    };
    const isOver = (session: string) => !live.has(session) && (hasEnded(session) || over.has(session)
      || [owner?.ended, owner?.crashed, owner?.lost].some((sessions) => sessions?.has(session)));
    const isFormer = (session: string) => !live.has(session) && !hasEnded(session) && !owner?.ended.has(session);
    const merged = mergeLayouts({ ...since, isStart, mine, order, seenOrder, movedHere, offered, arrivable, shownSince, parted: returning, theirs, keepsNames: !namesDroppedBy, replaced: replacedNow(), isBegunAgain, isLocalId, confirm, currentId, isFormer, isOver });
    const placeable = owner && tabless(owner, merged.tabs, mine);
    // A first document adds every pane, but one that a tab may be about to name, here or on another desktop, waits for it.
    const unplaced = seed && owner?.complete && placesTabless?.() === true
      ? { ...owner, rows: owner.rows.filter((row) => !tablessSince.has(row.sessionId) || placeable?.rows.includes(row)) }
      : seed && owner?.complete ? owner : placeable;
    if (unplaced) {
      const tabs = withUnplacedSessions(merged.tabs, merged.tabs, unplaced);
      return { merged: { ...merged, tabs, view: withUnplacedSessions(merged.view, merged.tabs, unplaced) }, mine, owner, confirm };
    }
    return { merged, mine, owner, confirm };
  }

  /**
   * The listed panes that no desktop opened, or that waited long enough for the one that did. Nothing about them is
   * kept: the owner says which pane no document ever named, so a restart forgets none and a closed
   * tab never returns.
   */
  function tabless(owner: OwnerSessionList, tabs: SharedTab[], mine: SharedTab[]): OwnerSessionList | null {
    const now = Date.now();
    // A pane here that still waits for its id, as after a start, can be any of the listed ones.
    const isNaming = [...leavesByKey(mine).values()].some((leaf) => leaf.backendSessionId && isLocalId?.(leaf.backendSessionId));
    const shown = new Set([...leavesByKey(tabs).values()].map((leaf) => leaf.backendSessionId));
    const waiting = owner.rows.filter((row) => row.awaitsTab && row.running && row.inWorktree
      && [row.sessionId, row.recoveredFrom].every((id) => !id || (!named.has(id) && !shown.has(id))));
    tablessSince = new Map(waiting.map((row) => [row.sessionId, tablessSince.get(row.sessionId) ?? now]));
    const waited = (row: OwnerLayoutSession) => now - (tablessSince.get(row.sessionId) ?? now);
    const rows = waiting.filter((row) => (row.unclaimed && !isNaming) || waited(row) >= PLACEMENT_GRACE_MS);
    if (waiting.length > rows.length) {
      placeLater(Math.min(...waiting.filter((row) => !rows.includes(row)).map((row) => PLACEMENT_GRACE_MS - waited(row))));
    }
    return rows.length > 0 ? { ...owner, rows } : null;
  }

  /**
   * Shows what `merged` made of `doc` (always, for a document from elsewhere) and only then records
   * it, in one step with what is judged against it: a loop that ends in between must not leave a
   * document whose closed tabs its layout still has. "ahead" when `merged` holds edits that `doc`
   * does not; "unshown" leaves everything as it was, and the document has to be judged again.
   */
  async function show(
    doc: SharedLayout, merged: MergedLayout, mine: SharedTab[], { check = false } = {},
  ): Promise<"shown" | "ahead" | "unshown"> {
    let shown = mine;
    // What is shown now replaces nothing: only edits and later documents do.
    let replacedHere = replacedNow();
    if (check || absent.length > 0 || !same(merged.view, mine)) {
      if (Date.now() < applyAt) return "unshown";
      let answer: unknown;
      try {
        answer = await applyRemote({ ...doc, tabs: merged.view });
      } catch (error) {
        // A rejection here would end the poll loop and this window would never sync again.
        fail(error, "apply");
        return notShown();
      }
      healthy("apply");
      absentAmong = tabIdsOf(merged.view);
      // One that another window closed is not coming back.
      absent = absent.filter((id) => merged.view.some((tab) => tab.id === id));
      const ownMoves = movedHere;
      const answered = Array.isArray(answer) ? withUnrestored(answer as SharedTab[]) : null;
      // Read in any case: the answer can leave out edits made meanwhile.
      const now = localDocument();
      if (answered) shown = answered;
      else if (now) shown = now;
      else return notShown();
      if (!now) readAs(shown);
      // An edit made while the document was being shown, also of a tab the document lacks.
      if (answered) replacedHere = withReplaced(replacedHere, answered, lastMine);
      movedHere = ownMoves;
      failedApplies = 0;
    }
    if (doc !== known) record(doc, replacedHere);
    part(mine, merged, doc.tabs);
    doubt(merged, check);
    measureFrom(editBaseline(doc.tabs, merged.tabs, shown, merged.view), shown);
    if (isQuestioned(merged)) askLater();
    else stopAsking();
    return same(merged.tabs, doc.tabs) ? "shown" : "ahead";
  }

  /**
   * Keeps the name and pin of each tab of `mine` that `view` lacks, as others took its panes, and that
   * others may know a name of a tab still to be sent: the document has no such tab that could tell.
   */
  function part(mine: SharedTab[], { view }: MergedLayout, theirs: SharedTab[]) {
    const ids = new Set(tabIdsOf(view));
    const unsent = view.flatMap((tab): PartedTab[] => {
      if (!tab.paneTree || theirs.some((their) => their.id === tab.id)) return [];
      const before = parted.find(({ now }) => now.id === tab.id)?.before ?? seen?.find((other) => other.id === tab.id);
      if (!before?.customLabel) return [];
      const from = { ...before, paneTree: null };
      return [{ before: from, now: withName(from, tab.customLabel || undefined), isEdited: true }];
    });
    parted = withParted(parted.filter(({ now }) => !ids.has(now.id)), [...unsent, ...partedOf(mine, view)]);
  }

  /** The tabs of `mine` with a name or a pin that `tabs` lacks. */
  function partedOf(mine: SharedTab[], tabs: SharedTab[]): PartedTab[] {
    const ids = new Set(tabIdsOf(tabs));
    return mine.flatMap((now): PartedTab[] => {
      const before = seen?.find((tab) => tab.id === now.id);
      if (!before || !now.paneTree || ids.has(now.id)) return [];
      const isUnpinned = !before.pinned && (before.unpinned === true || wasGiven(replaced, now.id, "pinned"));
      if (!now.pinned && !isUnpinned && !now.customLabel && !before.pinned && !before.customLabel) return [];
      const isEdited = before.pinned !== now.pinned || (before.customLabel ?? "") !== (now.customLabel ?? "");
      // Who brings it back without having seen them has neither, and still the pin that was taken off.
      const from = isEdited ? withPin(before, before.pinned, isUnpinned) : withName(withPin(before, isUnpinned, false), undefined);
      return [{ before: { ...from, paneTree: null }, now: { ...now, paneTree: null }, isEdited }];
    });
  }

  function withParted(tabs: readonly PartedTab[], more: readonly PartedTab[]): readonly PartedTab[] {
    const ids = new Set(more.map(({ now }) => now.id));
    return more.length > 0 ? [...tabs.filter(({ now }) => !ids.has(now.id)), ...more].slice(-MAX_PARTED_TABS) : tabs;
  }

  /** An apply that failed or wrote nothing: the next one waits longer each time, until a local edit. */
  function notShown(): "unshown" {
    applyAt = Date.now() + backOff(failedApplies++);
    return "unshown";
  }

  /**
   * Remembers which panes of `merged` are not proven. One judged without an id is judged again once it
   * has one, and so is one of `shown` that `merged` leaves out: until the window follows, it is still here.
   */
  function doubt(merged: MergedLayout, check: boolean, shown: SharedTab[] = []) {
    const named = leavesByKey(merged.tabs);
    const leftOut = [...leavesByKey(shown).keys()].filter((key) => doubted.has(key) && !named.has(key));
    doubted = new Set([...merged.unconfirmed, ...leftOut, ...[...merged.unnamed].filter((key) => check || doubted.has(key))]);
  }

  /** Whether `merged` holds a pane that another question about it can still settle. */
  function isQuestioned(merged: MergedLayout): boolean {
    if (merged.unconfirmed.size === 0) return false;
    const leaves = leavesByKey(merged.view);
    return [...merged.unconfirmed].some((key) => !lost.has(leaves.get(key)?.backendSessionId ?? ""));
  }

  /** Every entry is for the current base, of which the owner saves at most one. */
  function remember(sent: SentLayout): void {
    const known = unanswered.findIndex((other) => isSamePut(other, sent));
    if (known >= 0) {
      unanswered = unanswered.map((other, index) => (index === known ? sent : other));
      return;
    }
    // A copy, as a memory handed out or resumed from holds the old list.
    unanswered = [...unanswered, sent];
    // Any may be it, so the bound keeps the first sends (made as the owner went away) and the
    // latest (made as it came back).
    if (unanswered.length > MAX_UNANSWERED_PUTS) unanswered.splice(MAX_UNANSWERED_PUTS / 2, 1);
    onPut?.();
  }

  /**
   * One put. Its answer goes into the memory at once, also after a stop: from then on, a tab of
   * `tabs` that a later document lacks was closed elsewhere, and what differs from `mine` is an edit
   * made since. The owner's own version of the document counts once it is shown, like any other.
   */
  async function send(base: SharedLayout | null, tabs: SharedTab[], mine: SharedTab[]) {
    const { layout, conflict } = await transport.put(base?.revision ?? 0, tabs, ...(base?.startId ? [base.startId] : []));
    const sent = conflict ? sentAs(unanswered, layout) : undefined;
    if (sent) recordOwn(layout, sent);
    if (!conflict) {
      if (hasNames(tabs)) namesDroppedBy = hasNames(layout.tabs) ? undefined : { epoch: ownerEpoch() };
      record({ ...layout, tabs });
      measureFrom(mine);
      unread = true;
    }
    onPut?.();
    return { layout, conflict, isOwn: sent !== undefined };
  }

  /** `put` did not get into the document. */
  function missed(put: SentLayout) {
    unanswered = unanswered.map((sent) => (isSamePut(sent, put) ? { ...sent, isUnreached: true } : sent));
  }

  async function publishNow(): Promise<void> {
    // Publishing before then would put the old layout back over that document.
    if (adopting) await adopting;
    if (stopped) return;
    const first = isPaired && (known?.revision ?? 0) === 0;
    if (first) {
      // Without the owner's list and consent the host writes the first one.
      if (!ownerSessions || !canSeed) return;
      // Revision 0 is known only once the owner answered a read.
      if (!known) {
        retryPublish();
        return;
      }
      const allowed = canSeed();
      if (allowed === false) return;
      if (allowed === null) {
        retryConsent();
        return;
      }
    }
    const place = placementDue;
    placementDue = false;
    const base = known;
    const baseTabs = base?.tabs ?? [];
    seen ??= [];
    const rebased = await rebase(baseTabs, baseTabs, { check: first, seed: first, place });
    if (stopped) return;
    if (place && !rebased?.owner?.complete) placeLater(PLACEMENT_RETRY_MS);
    if (!rebased) {
      retryPublish();
      return;
    }
    const { merged, mine } = rebased;
    const { tabs } = merged;
    if (first && rebased.owner?.complete) {
      listWait.since = null;
    } else if (first) {
      // An owner may never get to a complete list. Then the panes shown here that its list names are
      // published; the others stay in this window and are asked about again.
      if (rebased.owner) listWait.since ??= Date.now();
      if (!rebased.owner || listWait.since === null || tabs.length === 0
        || Date.now() - listWait.since < INCOMPLETE_LIST_WAIT_MS) {
        askLater();
        return;
      }
    }
    const baseRevision = base?.revision ?? 0;
    // An empty first document is the owner's to write, and only for a layout on screen.
    if (tabs.length === 0 && (first || (mode === "pass" && baseRevision === 0))) {
      // What ended goes from this window too, as no document comes to say so.
      if (base && !same(merged.view, mine)) {
        if ((await show(base, merged, mine)) === "unshown") retryPublish();
      } else if (isQuestioned(merged)) askLater();
      else stopAsking();
      return;
    }
    // The daemon already holds exactly this document. Revision 0 is always published once: it
    // is the document a paired client waits for before it can show anything at all.
    if (base && baseRevision > 0 && same(tabs, baseTabs)) {
      if ((await show(base, merged, mine)) === "unshown") retryPublish();
      return;
    }
    if (!fitsOwnerLimits(tabs)) {
      // The owner would refuse it every time: say so once and wait for a smaller layout.
      fail(Object.assign(new Error("SHARED_LAYOUT_TOO_LARGE"), { code: "SHARED_LAYOUT_TOO_LARGE" }));
      return;
    }
    // Another window can write this very document first. Taking it for this window's own must not
    // turn a pane the owner misses into a new one.
    doubt(merged, first, mine);
    const put: SentLayout = { revision: baseRevision + 1, tabs: canonicalJson(tabs), mine };
    // The same put before may have got there, whatever becomes of this one.
    const isArrivable = unanswered.some((other) => !other.isUnreached && isSamePut(other, put));
    remember(put);
    const sending = send(base, tabs, mine);
    putting = sending;
    let answer: Awaited<typeof sending>;
    try {
      answer = await sending;
    } catch (error) {
      fail(error);
      if (place) placeLater(PLACEMENT_RETRY_MS);
      // An unreachable document owner keeps the edit pending: it takes it once it answers again,
      // or answers with a conflict if the document moved meanwhile.
      // A put that got no answer may have been the last to get through; the reads tell.
      if (isOwnerUnreached(error) && (error as { code?: unknown }).code !== "TIMEOUT") {
        isReached = false;
        if (!isArrivable) missed(put);
        readAgain?.();
      }
      if (mode === "pass" || isOwnerUnreached(error)) retryPublish();
      else if (PASSING_FAILURES.has((error as { code?: unknown } | null)?.code)) retryPublish(backOff(failedPuts++));
      // A refused edit waits for the next one, but not the question about a pane.
      else if (isQuestioned(merged)) askLater();
      throw error;
    }
    if (stopped) return;
    failedPuts = 0;
    const { layout } = answer;
    if (answer.conflict) {
      // The document in the way is an earlier put of this window: send the newer edit on top.
      if (answer.isOwn) {
        if (place) placeLater(PLACEMENT_RETRY_MS);
        return;
      }
      if (!isArrivable) missed(put);
      // Another writer got there first: re-apply this window's changes onto its document.
      const ontoBase = await baseOf(layout) ?? [];
      if (stopped) return;
      const onto = await rebase(layout.tabs, ontoBase, { check: true, seed: first, place, revision: layout.revision, fromStart: baseRevision === 0 ? layout.revision : undefined });
      if (stopped) return;
      if (place && !onto?.owner?.complete) placeLater(PLACEMENT_RETRY_MS);
      const outcome = onto ? await show(layout, onto.merged, onto.mine, { check: true }) : "unshown";
      if (stopped || outcome === "shown") return;
      if (outcome === "unshown") {
        retryPublish();
        return;
      }
      rebases += 1;
      if (rebases <= MAX_REBASES) pending = true;
      else retryPublish();
      return;
    }
    rebases = 0;
    healthy();
    onPublished?.(layout);
    // The owner may answer with other leaves than were sent (a started, replaced or closed session),
    // and later polls equal this document and are dropped, so the answer is judged like any other.
    const now = localDocument();
    if (now === null) {
      retryPublish();
      return;
    }
    const answered = mergeLayouts({
      base: tabs, seen: mine, mine: now, order, shownSince, theirs: layout.tabs, keepsNames: !namesDroppedBy, isLocalId, confirm: rebased.confirm,
    });
    const outcome = await show(layout, answered, now);
    if (outcome === "unshown") {
      retryPublish();
      return;
    }
    unread = false;
    if (outcome === "ahead") pending = true;
  }

  function flush(): Promise<void> {
    clearPublishWait();
    // An edit made while a put is in flight stays pending and is sent once that put settles.
    if (publishing) return publishing;
    if (!pending) return Promise.resolve();
    if (!isReached) {
      // The next read sends it.
      paused?.();
      return Promise.resolve();
    }
    pending = false;
    publishing = publishNow().finally(() => {
      publishing = null;
      // A running timer (debounce or retry) sends it itself.
      if (pending && publishWait === null && !stopped) return flush();
    });
    return publishing;
  }

  function schedulePublish(delayMs: number) {
    pending = true;
    clearPublishWait();
    // A pass sends it before it ends.
    if (mode !== "pass") publishLater(delayMs);
  }

  function publishLater(delayMs: number) {
    pending = true;
    publishWait = later(() => {
      publishWait = null;
      void flush().catch(() => {});
    }, delayMs);
  }

  function retryPublish(delayMs = POLL_RETRY_MS) {
    // A newer local change already has its own timer.
    if (publishWait === null && !stopped) publishLater(Math.max(delayMs, applyAt - Date.now()));
  }

  function retryConsent() {
    if (publishWait === null) publishLater(backOff(undecided++));
  }

  /** Looks once for panes without a tab, after `delayMs` or when an earlier look is due. */
  function placeLater(delayMs: number) {
    // Panes without a tab are not what a pass is for, so it does not come back for them.
    if (stopped || mode === "pass" || !placesTabless?.()) return;
    const at = Date.now() + delayMs;
    if (placementTimer !== null) {
      if (placementAt <= at) return;
      clearTimeout(placementTimer);
    }
    placementAt = at;
    placementTimer = setTimeout(() => {
      placementTimer = null;
      if (!placesTabless?.()) return;
      if (!known && !adopting) {
        placeLater(PLACEMENT_GRACE_MS);
        return;
      }
      placementDue = true;
      pending = true;
      // A running timer sends it itself.
      if (publishWait === null) void flush().catch(() => {});
    }, delayMs);
  }

  /** The owner announced that its session list changed. */
  function panesChanged() {
    placeLater(PLACEMENT_COALESCE_MS);
  }

  function askLater() {
    if (questionWait !== null || stopped) return;
    questionWait = later(() => {
      questionWait = null;
      pending = true;
      // A running timer sends it itself.
      if (publishWait === null) void flush().catch(() => {});
    }, backOff(questionRounds++));
  }

  function stopAsking() {
    clearTimeout(questionWait?.timer);
    questionWait = null;
    questionRounds = 0;
    askedAbout = new Set();
  }

  function localChanged() {
    if (stopped) return;
    localDocument();
    rebases = 0;
    undecided = 0;
    failedApplies = 0;
    applyAt = 0;
    failedPuts = 0;
    schedulePublish(debounceMs);
  }

  /**
   * Judges a document that was asked for while the loop held `held`. One that could not be judged or
   * shown is "unjudged", and one that may be older than what is held now is "late": both are read again.
   */
  async function adopt(doc: SharedLayout, held: SharedLayout | null): Promise<"news" | "same" | "unjudged" | "late"> {
    // This window's own write whose answer was lost; an edit made since goes on top of it.
    const sent = sentAs(unanswered, doc);
    if (sent) {
      recordOwn(doc, sent);
      return "news";
    }
    // The daemon renames a leaf without a new revision once a forwarded session starts, and one that
    // lost its documents can be back at the revision held here with another one.
    if (known && doc.revision === known.revision && leafSessions(doc.tabs) === leafSessions(known.tabs)
      && doc.startId === known.startId && isSameRevision(doc.tabs, known.tabs)) return "same";
    // The answer to a put was recorded while this read was out, and either can be the older one. Of a lower
    // revision nothing is taken, and a higher one of another start can be the document that the owner had
    // before it lost it, and would undo what was done in the one begun since. With another start, or none
    // named, the owner is asked again for whatever it has: once back at just the revision held here, it would
    // let a read that asks past that wait. Without a document it has nothing to tell, and any later one is news.
    if (known && known !== held) {
      if (doc.revision > 0 && (doc.startId === undefined || doc.startId !== known.startId)) return "late";
      if (doc.revision < known.revision) return "news";
    }
    if (doc.revision === 0) {
      if (known && known.revision > 0 && isEvicted && !hasUnsent(known)) {
        let evicted: boolean;
        try {
          evicted = await isEvicted();
        } catch (error) {
          fail(error);
          return "unjudged";
        }
        if (stopped) return "unjudged";
        if (evicted && !hasUnsent(known)) return "same";
      }
      // An owner without a document gets this window's: everything here is an addition to it. What
      // changed here since the start still counts against a first document from another window.
      const hadDocument = known !== null;
      record(doc);
      if (hadDocument) measureFrom([]);
      if (!isPaired || ownerSessions) pending = true;
      return "news";
    }
    const base = await baseOf(doc);
    if (stopped) return "unjudged";
    const seed = isPaired && known?.revision === 0 && ownerSessions !== undefined && canSeed?.() === true;
    const rebased = await rebase(doc.tabs, base, { check: true, seed, later: !isPaired, revision: doc.revision, fromStart: (known?.revision ?? 0) === 0 ? doc.revision : undefined });
    if (stopped || !rebased) return "unjudged";
    const outcome = await show(doc, rebased.merged, rebased.mine, { check: true });
    if (stopped || outcome === "unshown") return "unjudged";
    // Shown without waiting for the owner's list: ask for it now.
    if (!isPaired && rebased.merged.unconfirmed.size > 0) schedulePublish(0);
    else if (outcome === "ahead") schedulePublish(debounceMs);
    return "news";
  }

  /** The names an owner dropped are sent once more when a newer one can have taken its place: after it was away, or in another run. */
  function retryNames(wasAway: boolean) {
    if (!namesDroppedBy || stopped) return;
    const epoch = ownerEpoch();
    if (wasAway || (epoch !== null && namesDroppedBy.epoch !== null && epoch !== namesDroppedBy.epoch)) {
      namesDroppedBy = undefined;
      schedulePublish(debounceMs);
    } else if (epoch !== null) namesDroppedBy = { epoch };
  }

  /** One long poll: resolves once a document arrived, the poll ended, or the loop stopped. */
  async function pollOnce(): Promise<"news" | "same" | "unjudged" | "late"> {
    const held = known;
    // An edit waits for this answer while the owner is out of reach, so that is no long poll.
    const fresh = unread || freshReadDue || !isReached || held === null;
    const after = fresh ? null : held.revision;
    if (freshReadDue) {
      freshReadDue = false;
      unread = true;
    }
    let doc: SharedLayout | "again" | null;
    try {
      const request = transport.get(after);
      if (after === null) {
        // A fresh read is never dropped; if readAgain() fires while it is out, freshReadDue stays
        // set so one more fresh read runs after this one finishes.
        doc = await request;
      } else {
        // Only a parked long-poll is broken; silence any late rejection so it does not surface
        // unhandled errors.
        request.catch(() => {});
        doc = await Promise.race([request, new Promise<"again">((resolve) => { readAgain = () => resolve("again"); })]);
        readAgain = null;
        if (doc === "again") {
          unread = true;
          return "unjudged";
        }
      }
    } catch (error) {
      readAgain = null;
      const wasAwaiting = isAwaitingRead();
      if (isOwnerUnreached(error)) isReached = false;
      else if (!PASSING_FAILURES.has((error as { code?: unknown } | null)?.code)) isRefused = true;
      if (!stopped) {
        if (wasAwaiting && isRefused) failing.delete("document");
        fail(error);
      }
      missedPanes = true;
      return "unjudged";
    }
    const isBack = !isReached;
    isReached = true;
    isRefused = false;
    retryNames(missedPanes);
    if (missedPanes) {
      missedPanes = false;
      panesChanged();
    }
    if (stopped || !doc) {
      if (isBack && pending) retryPublish(0);
      return "unjudged";
    }
    // What the owner supports is known now, which a paired client learns with its first answer.
    if (!hasRead) {
      hasRead = true;
      placeLater(PLACEMENT_GRACE_MS);
    }
    // Any successful read proves the transport works, even when the document is unchanged.
    healthy();
    // The owner wakes long polls before it answers a put, so this may be the window's own write:
    // judge it only once that answer is recorded. A put still unanswered after the wait leaves the
    // document unjudged: the loop pauses and reads it again, until the transport ends the request.
    while (publishing) {
      if (!(await settledWithin(publishing, ANSWER_WAIT_MS))) return "unjudged";
    }
    if (stopped) return "unjudged";
    const adoption = adopt(doc, held).finally(() => {
      adopting = null;
    });
    adopting = adoption.catch(() => {});
    const outcome = await adoption;
    unread = outcome === "unjudged" || outcome === "late";
    if (unread) return outcome;
    if (pending && publishWait === null && !stopped) await flush().catch(() => {});
    return outcome;
  }

  function pause(): Promise<void> {
    return new Promise<void>((resolve) => {
      const end = () => {
        if (paused === end) paused = null;
        clearTimeout(pauseTimer);
        resolve();
      };
      const pauseTimer = setTimeout(end, POLL_RETRY_MS);
      paused = end;
    });
  }

  function runAs(next: "loop" | "pass") {
    if (mode !== null && mode !== next) throw new Error("A layout sync loop runs either start or syncOnce");
    mode = next;
  }

  async function start(): Promise<void> {
    runAs("loop");
    let wasLate = false;
    while (!stopped) {
      // A poll that brought nothing either failed or timed out host-side; either way a
      // bounded pause keeps a broken transport from spinning.
      const outcome = await pollOnce();
      // Read again at once, it may say nothing new: the next read waits for news at the owner.
      let isWaiting = !freshReadDue && outcome !== "news" && outcome !== "late" && !(wasLate && outcome === "same");
      wasLate = outcome === "late";
      while (isWaiting && !stopped) {
        await pause();
        // While an apply waits for its next try, so does the read that brings its document.
        isWaiting = Date.now() < applyAt;
      }
    }
  }

  async function pass(): Promise<"settled" | "unsettled"> {
    runAs("pass");
    // What was left to a wait is done now.
    pending ||= questionWait !== null;
    clearWaits();
    rebases = 0;
    unread = true;
    let outcome = await pollOnce();
    // Only the answer to a put of this pass makes one late.
    while (outcome === "late" && !stopped) outcome = await pollOnce();
    return stopped || outcome === "unjudged" || pending || questionWait !== null ? "unsettled" : "settled";
  }

  function syncOnce(): Promise<"settled" | "unsettled"> {
    passing ??= pass().finally(() => {
      passing = null;
    });
    return passing;
  }

  async function settled(): Promise<void> {
    let last: typeof putting;
    do {
      last = putting;
      // A put without an answer is in `unanswered`.
      await last.catch(() => {});
    } while (last !== putting);
  }

  return {
    start,
    syncOnce,
    settled,
    stop() {
      stopped = true;
      clearWaits();
      readAgain?.();
      paused?.();
    },
    localChanged,
    panesChanged,
    readAgain() {
      if (stopped) return;
      freshReadDue = true;
      readAgain?.();
      paused?.();
    },
    flush,
    revision: () => known?.revision ?? 0,
    memory,
    isAwaitingRead,
  };
}
