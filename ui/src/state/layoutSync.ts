import {
  type AgentProviderSession,
  type AgentProviderSessionKey,
  createBrowserPaneContent,
  createDagPaneContent,
  createFilePaneContent,
  createRemoteDesktopPaneContent,
  createTerminalPaneContent,
  isTerminalTab,
  type LayoutState,
  type PaneContent,
  type PaneContinuity,
  type PersistedTab,
  type TabPaneLayout,
  type TerminalSession,
  type TerminalTab,
  type Worktree,
  type WorkspaceTab,
} from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import { mapLimit } from "../lib/mapLimit";
import { isPairedProxySessionId, isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import { isStandbyBackendSessionId } from "../lib/sessionLifecycle";
import type { MachineSession } from "../lib/pairedDaemonContracts";
import { defaultContentForTab, normalizeLayout } from "./layout";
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

export const EMPTY_SHARED_LAYOUT = (workspaceId: string): SharedLayout => ({
  workspaceId,
  revision: 0,
  tabs: [],
});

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
  if (/^\\\\\?\\/.test(path) || /^[a-zA-Z]:[\\/]/.test(path)) {
    return path
      .replace(/^\\\\\?\\UNC\\/i, "\\\\")
      .replace(/^\\\\\?\\/, "")
      .replace(/\\/g, "/")
      .replace(/\/+$/, "")
      .toLowerCase();
  }
  return path.replace(/\/+$/, "");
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

/** The `worktreeKey` a document is bucketed under, or `undefined` for the workspace-level
 * document. Managed worktrees travel as their identity slug, the main checkout as `main`, and an
 * unmanaged external worktree as a digest - a raw path (or any part of one) never leaves the
 * machine.
 */
export function wireWorktreeKey(
  worktree: Pick<Worktree, "identity" | "path"> | undefined,
  repoRoot?: string | null,
): string | undefined {
  const slug = worktree?.identity?.slug;
  if (typeof slug === "string" && WORKTREE_SLUG_PATTERN.test(slug) && !slug.includes("..")) return `wt:${slug}`;
  const path = worktree?.path;
  if (typeof path !== "string" || !path) return undefined;
  if (path === "." || (typeof repoRoot === "string" && repoRoot !== "" && isSameWorktreePath(path, repoRoot))) return "main";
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
  return workspaceLayout.tabs.map((tab): SharedTab => {
    const base = {
      id: tab.id,
      kind: tab.kind ?? "terminal",
      label: tab.label,
      pinned: tab.pinned === true,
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
  });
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
    return {
      ...base, kind: "file", path, backendSessionId: "", line: null, col: null,
      workspaceId, previewId: sharedTab.id, ...(remote ? { remote } : {}),
    };
  }
  if (content.paneKind === "remoteDesktop" && content.hostId) {
    return { ...base, kind: "remoteDesktop", hostId: content.hostId, sessionId: "" };
  }
  return null;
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
    if (code <= 0x1f || code === 0x7f) return true;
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
  const boundLeafIds = new Map<string, Set<string>>();
  for (const tabLayout of Object.values(layout.layoutsByTabId ?? {})) {
    for (const [leafId, sessionId] of Object.entries(tabLayout?.sessionIdsByLeafId ?? {})) {
      if (!sessionId) continue;
      const leaves = boundLeafIds.get(sessionId) ?? new Set<string>();
      leaves.add(leafId);
      boundLeafIds.set(sessionId, leaves);
    }
  }
  const holderOf = (leaf: SharedLeaf): string | null => {
    const wanted = leaf.providerSession;
    if (!wanted) return null;
    for (const session of Object.values(sessions)) {
      if (!session || claimed.has(session.id)) continue;
      // A leaf that waited for its session is rebuilt under the pane id it now has.
      if (session.backendSessionId?.startsWith("ssh-pending:")) continue;
      if (session.providerSession?.key !== wanted.key || session.providerSession.id !== wanted.id) continue;
      const leaves = boundLeafIds.get(session.id);
      if (leaves && [...leaves].some((leafId) => leafId !== leaf.leafId)) continue;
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
      const kept: WorkspaceTab = { ...existing, label: sharedTab.label || existing.label, pinned: sharedTab.pinned || undefined };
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
    tabs.push(rebuildTab(existing, sharedTab, tabLayout));
  }

  const activeTabId = currentLayout.activeTabId && tabs.some((tab) => tab.id === currentLayout.activeTabId)
    ? currentLayout.activeTabId
    : tabs[0]?.id ?? null;

  // Tab groups are view state too, so they stay local: normalizeLayout prunes any group entry
  // whose tab left the document, and a workspace that never had groups stays on its default.
  const layout = normalizeLayout({
    tabs,
    activeTabId,
    layoutsByTabId,
    returnTabIdByTabId: currentLayout.returnTabIdByTabId,
    tabGroups: currentLayout.tabGroups,
    tabGroupLayout: currentLayout.tabGroupLayout,
    focusedGroupId: currentLayout.focusedGroupId,
  });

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

function rebuildTab(
  existing: WorkspaceTab | undefined,
  sharedTab: SharedTab,
  tabLayout: TabPaneLayout,
): WorkspaceTab {
  const label = sharedTab.label || existing?.label || sharedTab.id;
  const pinned = sharedTab.pinned ? true : undefined;
  if (existing && isTerminalTab(existing)) {
    return { ...existing, label, pinned };
  }
  // A remote document that mints this tab still has to name a real session: a tab whose
  // `sessionId` stays empty has no pane the window can attach to.
  return { kind: "terminal", id: sharedTab.id, label, sessionId: primaryTerminalSessionId(tabLayout), pinned };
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
      paneTree,
      ...decodeTabContent(tab.content),
    }];
  });
  return {
    workspaceId,
    ...(worktreeKey ? { worktreeKey } : {}),
    revision: revision as number,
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
  put: (baseRevision: number, tabs: SharedTab[]) => Promise<{ layout: SharedLayout; conflict: boolean }>;
};

/** The persisted shape of one workspace, as far as layout publishing needs it. */
export type PersistedLayoutSource = {
  workspaceId: string;
  repoRoot?: string;
  target?: { kind: string } | null;
  layout: { tabs: ReadonlyArray<PersistedTab>; layoutsByTabId?: LayoutState["layoutsByTabId"] };
  terminalSessions: Record<string, {
    backendSessionId?: string | null;
    lastBackendSessionId?: string | null;
    agentType?: string | null;
    providerSession?: AgentProviderSession | null;
  } | undefined>;
};

/**
 * Seeds the daemon with the layout of every local workspace the window is not showing. Only a
 * workspace the daemon holds at revision 0 is written: a newer document may have come from a
 * paired client, and it stays authoritative until this window opens that workspace and syncs it.
 * Paired workspaces and `skipWorkspaceId` (the active one, which has its own loop) are left alone.
 * Returns the workspace ids that were published.
 */
export async function publishPersistedLayouts(
  workspaces: Iterable<PersistedLayoutSource>,
  transportFor: (workspaceId: string) => LayoutSyncTransport,
  skipWorkspaceId: string | null,
): Promise<string[]> {
  // Each workspace is its own document, so the reads and seeds run side by side, a few at a time:
  // each read opens its own daemon connection, so the fan-out stays bounded.
  const outcomes = await mapLimit(
    Array.from(workspaces),
    PUBLISH_LAYOUT_CONCURRENCY,
    async (workspace): Promise<string | null> => {
      if (workspace.workspaceId === skipWorkspaceId) return null;
      if (workspace.target?.kind === "pairedDaemon") return null;
      const transport = transportFor(workspace.workspaceId);
      const current = await transport.get(null);
      if (!current || current.revision !== 0) return null;
      const sessions: Record<string, LayoutSyncSession> = {};
      for (const [id, session] of Object.entries(workspace.terminalSessions)) {
        sessions[id] = {
          id,
          backendSessionId: session?.backendSessionId ?? null,
          lastBackendSessionId: session?.lastBackendSessionId ?? null,
          agentType: session?.agentType ?? null,
          providerSession: session?.providerSession ?? null,
        };
      }
      // A saved session keeps each pane tree on its tab (`tab.terminal`, or the legacy pane
      // fields); only an older save carries `layoutsByTabId`. Reading that map alone published
      // every terminal tab of a current save with no panes.
      const layoutsByTabId: Record<string, TabPaneLayout> = { ...(workspace.layout.layoutsByTabId ?? {}) };
      for (const tab of workspace.layout.tabs) {
        const pane = tab.terminal ?? tab;
        if (!pane.paneTree || !pane.sessionIdsByLeafId) continue;
        layoutsByTabId[tab.id] = {
          root: pane.paneTree,
          sessionIdsByLeafId: pane.sessionIdsByLeafId,
          // A retired Changes leaf is dropped on restore, so it is never published either.
          contentsByLeafId: pane.contentsByLeafId
            ? Object.fromEntries(
              Object.entries(pane.contentsByLeafId).filter(
                (entry): entry is [string, PaneContent] => entry[1].kind !== RETIRED_CHANGES_KIND,
              ),
            )
            : undefined,
          activeLeafId: pane.activeLeafId ?? null,
          expandedLeafId: pane.expandedLeafId ?? null,
        };
      }
      const tabs = toSharedLayout(
        { tabs: workspace.layout.tabs, layoutsByTabId, activeTabId: null } as unknown as LayoutState,
        sessions,
        undefined,
        workspace.repoRoot,
      );
      if (tabs.length === 0) return null;
      const result = await transport.put(0, tabs);
      return result.conflict ? null : workspace.workspaceId;
    },
  );
  return outcomes.filter((id): id is string => id !== null);
}

const PUBLISH_LAYOUT_CONCURRENCY = 4;

export type LayoutSyncLoopOptions = {
  transport: LayoutSyncTransport;
  /** Host-local workspaces publish first; see `firstDocument` for a paired client. */
  isPaired: boolean;
  /**
   * Lets a paired client write the owner's first document: answers what to publish for the local
   * tabs, or `null` while that would not be the whole of it. Absent for an owner that cannot take it.
   */
  firstDocument?: (local: SharedTab[]) => Promise<SharedTab[] | null>;
  // `null` means "not known yet" and is asked again; an empty list means there is nothing to write.
  /** The sessions the owner still runs or is starting, or `null` when it cannot say. */
  liveSessions?: () => Promise<ReadonlySet<string> | null>;
  /** Reads the current local document (already stripped of view state). */
  readLocal: () => SharedTab[];
  /** Applies a remote document to the local layout; a promise holds polls and puts until it is applied. */
  applyRemote: (doc: SharedLayout) => unknown;
  /** The document accepted this window's publish. */
  onPublished?: (doc: SharedLayout) => void;
  onError?: (error: unknown) => void;
  debounceMs?: number;
};

export type LayoutSyncLoop = {
  /** Long-polls for remote documents and publishes the host's layout when it owns revision 0. */
  start: () => Promise<void>;
  stop: () => void;
  /** A local layout change: publish it once the debounce elapses. */
  localChanged: () => void;
  /** Publishes now; resolves once this publish settled. */
  flush: () => Promise<void>;
  revision: () => number;
};

/**
 * Keeps one document in step with the local layout. Local changes are published against the
 * last revision seen; every publish and poll updates that revision, and a document this loop
 * itself produced is never re-applied to the layout it came from.
 *
 * A failed poll or publish is reported and the loop keeps going: a transient host or transport
 * failure must not silently stop syncing for the rest of the session.
 */
/** Which session each leaf of a document names. */
function leafSessions(tabs: SharedTab[]): string {
  const sessions: string[] = [];
  for (const tab of tabs) {
    if (tab.paneTree) forEachSharedLeaf(tab.paneTree, (leaf) => sessions.push(`${leaf.leafId}\t${leaf.backendSessionId}`));
  }
  return sessions.sort().join("\n");
}

/** How long a poll holds its document for a put answer; the transports give up on a request by then. */
const PUT_ANSWER_WAIT_MS = 15_000;

/** Whether `promise` settled before `ms` passed. */
function settledWithin(promise: Promise<void>, ms: number): Promise<boolean> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), ms);
    void promise.then(() => {
      clearTimeout(timer);
      resolve(true);
    });
  });
}

/** JSON with sorted keys: the owner writes the same document with its own key order. */
export function canonicalJson(value: unknown): string {
  return JSON.stringify(value, (_key, part: unknown) =>
    part && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).sort(([a], [b]) => (a < b ? -1 : 1)))
      : part);
}

const MAX_UNANSWERED_PUTS = 8;

/** Consecutive conflicts an edit is re-sent over before it waits for the next local change. */
const MAX_REBASES = 4;
const MAX_UNKNOWN_RETRY_MS = 30_000;

/** Failures that mean the document's owner was not reached, so the edit is still worth sending. */
const CONNECTION_LOSS_CODES: ReadonlySet<unknown> = new Set([
  "MACHINE_SERVICE_UNAVAILABLE", "PAIRED_HOST_UNAVAILABLE", "HOST_UNAVAILABLE", "TIMEOUT", "DAEMON_UNAVAILABLE",
]);

type SharedLeafNode = Extract<SharedPane, { type: "leaf" }>;

function paneLeaves(pane: SharedPane | null): SharedLeafNode[] {
  if (!pane) return [];
  return pane.type === "leaf" ? [pane] : [...paneLeaves(pane.first), ...paneLeaves(pane.second)];
}

/** `pane` without the leaves `keep` refuses; a split that lost a side collapses. */
export function filterPane(pane: SharedPane | null, keep: (leaf: SharedLeafNode) => boolean): SharedPane | null {
  if (!pane) return null;
  if (pane.type === "leaf") return keep(pane) ? pane : null;
  const first = filterPane(pane.first, keep);
  const second = filterPane(pane.second, keep);
  if (!first || !second) return first ?? second;
  return { ...pane, first, second };
}

/** Puts `leafId` of `mine` into `target`, beside the nearest neighbour it has in `mine`. */
function insertLeaf(target: SharedPane, mine: SharedPane, leaf: SharedLeafNode): SharedPane {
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
  find(mine);
  const present = new Set(paneLeaves(target).map((item) => item.leafId));
  const beside = (node: SharedPane, anchor: string, split: Extract<SharedPane, { type: "split" }>, inFirst: boolean): SharedPane => {
    if (node.type === "split") {
      return { ...node, first: beside(node.first, anchor, split, inFirst), second: beside(node.second, anchor, split, inFirst) };
    }
    if (node.leafId !== anchor) return node;
    return { ...split, first: inFirst ? leaf : node, second: inFirst ? node : leaf };
  };
  for (const { split, inFirst } of path) {
    const anchor = paneLeaves(inFirst ? split.second : split.first).find((item) => present.has(item.leafId));
    if (anchor) return beside(target, anchor.leafId, split, inFirst);
  }
  return { type: "split", direction: path[0]?.split.direction ?? "horizontal", ratio: 0.5, first: target, second: leaf };
}

/** A session the document's owner lists, as far as writing its first document needs it. */
export type OwnerLayoutSession = {
  sessionId: string;
  running: boolean;
  /** The pane is kept without a process and may get one back. */
  held: boolean;
  recoveredFrom?: string | null;
  inWorktree: boolean;
  label?: string | null;
  agentType?: string | null;
  providerSession?: AgentProviderSession | null;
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
  const match = /\/(?:\.orca-worktrees\/wt-([^/]+)|\.(?:ferryx|orca)-worktrees\/[^/]+\/([^/]+))(?:\/|$)/.exec(path);
  return match ? match[1] ?? match[2] : null;
}

/** The owner's session list as the documents of the worktree `wireKey` see it. */
export function ownerLayoutSessions(rows: readonly MachineSession[], wireKey: string, repoRoot: string): OwnerLayoutSession[] {
  const root = repoRoot.replace(/\\/g, "/").replace(/\/+$/, "");
  const placed = (cwd: string): boolean => {
    // Sessions the owner started itself can name a directory relative to the repository.
    const path = cwd.replace(/\\/g, "/");
    const full = /^(\/|[A-Za-z]:)/.test(path) ? path : `${root}/${path.replace(/^\.(\/|$)/, "")}`.replace(/\/+$/, "");
    const slug = managedWorktreeSlug(full);
    if (slug) return wireKey === `wt:${slug}`;
    return wireKey === "main" ? `${full}/`.startsWith(`${root}/`) : wireWorktreeKey({ path: full }) === wireKey;
  };
  return rows.map((row) => ({
    sessionId: row.target.sessionId,
    running: row.running,
    held: isHeldPane(row.continuity),
    recoveredFrom: row.continuity?.recoveredFrom,
    inWorktree: row.worktree ? wireKey === `wt:${row.worktree.slug}` : placed(row.cwd),
    label: row.title,
    agentType: row.agentType,
    providerSession: row.providerSession ?? row.launchProviderSession,
  }));
}

/**
 * The first document of a worktree, written by a window that does not own it: its tabs without
 * the panes the owner no longer runs, plus every live pane of the worktree it did not name.
 * `null` while a pane here is not yet known to the owner; empty when there is nothing to say.
 */
export function firstSharedTabs(
  local: SharedTab[],
  rows: readonly OwnerLayoutSession[],
  /** Leaves whose pane exited or failed before the owner's id was known: nothing to wait for. */
  dead: ReadonlySet<string> = new Set(),
): SharedTab[] | null {
  const live = rows.filter((row) => row.running || row.held);
  const current = new Map(live.map((row) => [row.sessionId, row.sessionId]));
  for (const row of live) if (row.recoveredFrom) current.set(row.recoveredFrom, row.sessionId);
  const unstarted = local.some((tab) => paneLeaves(tab.paneTree).some((leaf) =>
    !leaf.paneKind && !dead.has(leaf.leafId) && (!leaf.backendSessionId || isStandbyBackendSessionId(leaf.backendSessionId)
      // The owner's id of a proxy pane is not known yet.
      || isPairedProxySessionId(leaf.backendSessionId))));
  if (unstarted) return null;
  const named = new Set<string>();
  const rename = (pane: SharedPane): SharedPane => {
    if (pane.type === "split") return { ...pane, first: rename(pane.first), second: rename(pane.second) };
    const id = current.get(pane.backendSessionId);
    if (!id) return pane;
    named.add(id);
    return { ...pane, backendSessionId: id };
  };
  const tabs = local.flatMap((tab): SharedTab[] => {
    if (!tab.paneTree) return [tab];
    const kept = filterPane(tab.paneTree, (leaf) => Boolean(leaf.paneKind) || current.has(leaf.backendSessionId));
    return kept ? [{ ...tab, paneTree: rename(kept) }] : [];
  });
  for (const row of live) {
    if (!row.inWorktree || named.has(row.sessionId)) continue;
    // Ids come from the session, so two windows writing at once name the same tab.
    tabs.push({
      id: `tab:owner-${row.sessionId}`,
      kind: "terminal",
      label: row.label || "Terminal",
      pinned: false,
      paneTree: {
        type: "leaf",
        leafId: `pane:owner-${row.sessionId}`,
        backendSessionId: row.sessionId,
        ...sharedAgentIdentity({ id: row.sessionId, backendSessionId: row.sessionId, ...row }),
      },
    });
  }
  return tabs;
}

/**
 * Re-applies the changes made from `base` to `mine` onto `theirs`. What either side added stays,
 * what either side closed stays closed, and a tab only this side changed is taken as it is here.
 */
export function mergeSharedTabs(
  base: SharedTab[],
  mine: SharedTab[],
  theirs: SharedTab[],
  /** The sessions the owner still runs or is starting; absent when it could not say. */
  live?: ReadonlySet<string> | null,
): SharedTab[] {
  const byId = (tabs: SharedTab[]) => new Map(tabs.map((tab) => [tab.id, tab]));
  const leafIds = (tabs: SharedTab[]) => new Set(tabs.flatMap((tab) => paneLeaves(tab.paneTree)).map((leaf) => leaf.leafId));
  const same = (left: SharedTab, right: SharedTab) => canonicalJson(left) === canonicalJson(right);
  const baseTabs = byId(base);
  const mineTabs = byId(mine);
  const baseLeaves = leafIds(base);
  const mineLeaves = leafIds(mine);
  const theirLeaves = leafIds(theirs);
  const closed = (leafId: string) => baseLeaves.has(leafId) && (!mineLeaves.has(leafId) || !theirLeaves.has(leafId));
  const placed = new Set<string>();
  const sessions = new Set<string>();
  const place = (pane: SharedPane | null, keep: (leaf: SharedLeafNode) => boolean) => filterPane(pane, (leaf) => {
    if (closed(leaf.leafId) || placed.has(leaf.leafId) || !keep(leaf)) return false;
    placed.add(leaf.leafId);
    if (leaf.backendSessionId) sessions.add(leaf.backendSessionId);
    return true;
  });

  const merged = theirs.flatMap((their): SharedTab[] => {
    const before = baseTabs.get(their.id);
    const own = mineTabs.get(their.id);
    const closedHere = before !== undefined && !own;
    let tab = before && own && same(their, before) ? own : their;
    if (before && own && tab === their) {
      // Both changed the tab: a rename or pin only this side made still applies.
      tab = {
        ...their,
        label: their.label === before.label ? own.label : their.label,
        pinned: their.pinned === before.pinned ? own.pinned : their.pinned,
      };
    }
    if (!tab.paneTree) return closedHere ? [] : [tab];
    // A tab closed here keeps only what the other side put into it.
    const paneTree = place(tab.paneTree, (leaf) => !closedHere || !baseLeaves.has(leaf.leafId));
    return paneTree ? [{ ...tab, paneTree }] : [];
  });

  mine.forEach((own, index) => {
    const at = merged.findIndex((tab) => tab.id === own.id);
    const missing = paneLeaves(own.paneTree).filter((leaf) =>
      !closed(leaf.leafId) && !placed.has(leaf.leafId)
      // Only here: put back only while it runs, or another window's close would be undone.
      && !(live && !leaf.paneKind && leaf.backendSessionId && !isStandbyBackendSessionId(leaf.backendSessionId)
        && !isPairedProxySessionId(leaf.backendSessionId) && !live.has(leaf.backendSessionId))
      && !(leaf.backendSessionId && sessions.has(leaf.backendSessionId)));
    const target = at >= 0 ? merged[at].paneTree : null;
    if (own.paneTree && target) {
      let paneTree = target;
      for (const leaf of missing) {
        paneTree = insertLeaf(paneTree, own.paneTree, leaf);
        placed.add(leaf.leafId);
      }
      merged[at] = { ...merged[at], paneTree };
      return;
    }
    if (at >= 0) return;
    let added = own;
    if (own.paneTree) {
      const paneTree = place(own.paneTree, (leaf) => missing.includes(leaf));
      if (!paneTree) return;
      added = { ...own, paneTree };
    } else if (baseTabs.has(own.id)) {
      return;
    }
    const previous = mine.slice(0, index).reverse().find((tab) => merged.some((item) => item.id === tab.id));
    merged.splice(previous ? merged.findIndex((item) => item.id === previous.id) + 1 : merged.length, 0, added);
  });
  return merged;
}

export function createLayoutSyncLoop({
  transport,
  isPaired,
  firstDocument,
  liveSessions,
  readLocal,
  applyRemote,
  onPublished,
  onError,
  debounceMs = 300,
}: LayoutSyncLoopOptions): LayoutSyncLoop {
  let revision = 0;
  // A remote document still being applied: the local layout does not hold it yet.
  let applying: Promise<void> | null = null;
  let discovered = false;
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let publishing: Promise<void> | null = null;
  // A local change that still has to be published.
  let pending = false;
  let rebases = 0;
  // First-document attempts in a row that could not be judged yet.
  let unknown = 0;
  let publishedRevision: number | null = null;
  // Settles once the put request now in flight has been answered and recorded.
  let putAnswered: Promise<void> | null = null;
  // Puts not answered since the last recorded document: the owner may have saved any of them.
  let unanswered: { revision: number; tabs: string }[] = [];
  const savedUnanswered = (doc: SharedLayout) =>
    unanswered.some((sent) => sent.revision === doc.revision && sent.tabs === canonicalJson(doc.tabs));
  // Tabs of the document the daemon last handed us or that we last sent it. Publishing the
  // very same document again would only bump the revision and wake every other window.
  let knownTabs: string | null = null;
  // The sessions that document's leaves name.
  let knownLeaves: string | null = null;
  // A pending back-off after an empty poll. Its timer is separate from the publish debounce so a
  // local change can never cancel the pause and strand the poll loop.
  let paused: (() => void) | null = null;

  // A host that is down would otherwise report the same failure every second.
  let failing = false;
  function fail(error: unknown) {
    if (failing) return;
    failing = true;
    onError?.(error);
  }
  function healthy() {
    failing = false;
  }

  function clearTimer() {
    if (timer === null) return;
    clearTimeout(timer);
    timer = null;
  }

  function record(doc: SharedLayout) {
    revision = doc.revision;
    discovered = true;
    knownTabs = JSON.stringify(doc.tabs);
    knownLeaves = leafSessions(doc.tabs);
    unanswered = [];
  }

  /** `theirs` with the changes this window made since the last recorded document, when it has any. */
  async function rebase(theirs: SharedLayout, read: () => SharedTab[] | null): Promise<{ doc: SharedLayout; ahead: boolean }> {
    const base = knownTabs;
    if (base === null) return { doc: theirs, ahead: false };
    const sessionIds = (tabs: SharedTab[]) => tabs.flatMap((tab) => paneLeaves(tab.paneTree)).map((leaf) => leaf.backendSessionId);
    const before = new Set(sessionIds(read() ?? []));
    const listed = liveSessions ? await liveSessions().catch(() => null) : null;
    const mine = read();
    if (mine === null) return { doc: theirs, ahead: false };
    // The listing can only judge panes that were here when it was asked for.
    const live = listed && new Set([...listed, ...sessionIds(mine).filter((id) => !before.has(id))]);
    const tabs = mergeSharedTabs(JSON.parse(base) as SharedTab[], mine, theirs.tabs, live);
    const ahead = canonicalJson(tabs) !== canonicalJson(theirs.tabs);
    return { doc: ahead ? { ...theirs, tabs } : theirs, ahead };
  }

  /** `null` when the local layout could not be read: publishing then would blank the document. */
  function localDocument(): SharedTab[] | null {
    try {
      return readLocal();
    } catch (error) {
      fail(error);
      return null;
    }
  }

  function apply(doc: SharedLayout): Promise<void> | null {
    const result = applyRemote(doc);
    // A synchronous apply is done already, whatever it returned.
    if (!(result instanceof Promise)) return null;
    const settled: Promise<void> = result
      // A rejection here would end the poll loop and this window would never sync again.
      .then(() => {}, (error: unknown) => onError?.(error))
      .finally(() => {
        if (applying === settled) applying = null;
      });
    applying = settled;
    return settled;
  }

  /** Every entry is for the current base, of which the owner saves at most one. */
  function remember(saved: number, tabs: string): void {
    if (unanswered.some((sent) => sent.revision === saved && sent.tabs === tabs)) return;
    unanswered.push({ revision: saved, tabs });
    // Any may be it, so the bound keeps the first sends (made as the owner went away) and the
    // latest (made as it came back).
    if (unanswered.length > MAX_UNANSWERED_PUTS) unanswered.splice(MAX_UNANSWERED_PUTS / 2, 1);
  }

  async function publishNow(): Promise<void> {
    // Publishing before then would put the old layout back over that document.
    if (applying) await applying;
    if (stopped) return;
    const first = isPaired && revision === 0;
    // Without `firstDocument` the host owns the first one.
    if (first && !firstDocument) return;
    // Revision 0 is known only once the owner answered a read.
    if (first && !discovered) {
      retryPublish();
      return;
    }
    const local = localDocument();
    if (local === null) return;
    let tabs: SharedTab[] | null = local;
    // The daemon already holds exactly this document. Revision 0 is always published once: it
    // is the document a paired client waits for before it can show anything at all.
    if (revision > 0 && JSON.stringify(tabs) === knownTabs) return;
    const baseRevision = revision;
    let result: { layout: SharedLayout; conflict: boolean };
    try {
      if (first && firstDocument) {
        tabs = await firstDocument(local);
        // A read may have found a document meanwhile; the edit then goes on top of it.
        if (stopped) return;
        if (revision !== baseRevision) {
          pending = true;
          return;
        }
        if (!tabs) {
          schedulePublish(Math.min(POLL_RETRY_MS * 2 ** unknown++, MAX_UNKNOWN_RETRY_MS));
          return;
        }
        unknown = 0;
        if (tabs.length === 0) return;
      }
      if (!fitsOwnerLimits(tabs)) {
        // The owner would refuse it every time: say so once and wait for a smaller layout.
        fail(Object.assign(new Error("SHARED_LAYOUT_TOO_LARGE"), { code: "SHARED_LAYOUT_TOO_LARGE" }));
        return;
      }
      remember(baseRevision + 1, canonicalJson(tabs));
      const request = transport.put(baseRevision, tabs);
      // Registered before the await below, so a waiting poll resumes after the answer is recorded.
      putAnswered = request.then(() => {}, () => {});
      result = await request;
      putAnswered = null;
    } catch (error) {
      putAnswered = null;
      fail(error);
      // An unreachable document owner keeps the edit pending: it takes it once it answers again,
      // or answers with a conflict if the document moved meanwhile.
      if (!stopped && CONNECTION_LOSS_CODES.has((error as { code?: unknown } | null)?.code)) retryPublish();
      throw error;
    }
    if (stopped) return;
    if (result.conflict) {
      // The document in the way is an earlier put of this window: send the newer edit on top.
      if (savedUnanswered(result.layout)) {
        record(result.layout);
        pending = true;
        return;
      }
      // Another writer got there first: re-apply this window's changes onto its document.
      // A first document is rebased as sent, which holds only panes the owner still runs.
      const sent = tabs;
      const rebased = await rebase(result.layout, first ? () => sent : localDocument);
      if (stopped) return;
      record(result.layout);
      await apply(rebased.doc);
      if (rebased.ahead && rebases < MAX_REBASES) {
        rebases += 1;
        pending = true;
      }
      return;
    }
    rebases = 0;
    healthy();
    publishedRevision = result.layout.revision;
    record(result.layout);
    onPublished?.(result.layout);
    // The owner may answer with other leaf sessions than were sent: a pending pane whose process
    // started, or a replaced id it normalized. Later polls equal this document and are dropped, so
    // it is applied now. A newer local edit is published first and gets the same answer back.
    // A first document may name panes this window did not show; without them its next publish
    // would take them out again.
    const added = first && canonicalJson(tabs) !== canonicalJson(local);
    if (!pending && (added || leafSessions(result.layout.tabs) !== leafSessions(tabs))) await apply(result.layout);
  }

  function flush(): Promise<void> {
    clearTimer();
    // An edit made while a put is in flight stays pending and is sent once that put settles.
    if (publishing) return publishing;
    if (!pending) return Promise.resolve();
    pending = false;
    publishing = publishNow().finally(() => {
      publishing = null;
      // A running timer (debounce or retry) sends it itself.
      if (pending && timer === null && !stopped) return flush();
    });
    return publishing;
  }

  function schedulePublish(delayMs: number) {
    pending = true;
    clearTimer();
    timer = setTimeout(() => {
      timer = null;
      void flush().catch(() => {});
    }, delayMs);
  }

  function retryPublish() {
    // A newer local change already has its own timer.
    if (timer === null) schedulePublish(POLL_RETRY_MS);
  }

  function localChanged() {
    if (stopped) return;
    rebases = 0;
    unknown = 0;
    schedulePublish(debounceMs);
  }

  /** One long poll: resolves once a document arrived, the poll ended, or the loop stopped. */
  async function pollOnce(): Promise<SharedLayout | null> {
    const after = discovered ? revision : null;
    let doc: SharedLayout | null;
    try {
      doc = await transport.get(after);
    } catch (error) {
      if (!stopped) fail(error);
      return null;
    }
    // The owner wakes long polls before it answers a put, so this may be the window's own write:
    // judge it only once that answer is recorded. A put still unanswered after the wait leaves the
    // document unjudged: the loop pauses and reads it again, until the transport ends the request.
    if (doc && putAnswered && !(await settledWithin(putAnswered, PUT_ANSWER_WAIT_MS))) return null;
    if (stopped) return null;
    if (!doc) return null;
    // Any successful read proves the transport works, even when the document is unchanged.
    healthy();
    // An empty owner is a known base: what this window adds is merged onto whatever comes next.
    if (doc.revision === 0) knownTabs ??= "[]";
    // An owner with no document gets this window's without waiting for an edit.
    if (!discovered && doc.revision === 0 && isPaired && firstDocument) schedulePublish(0);
    discovered = true;
    // This window's own write whose answer was lost; an edit made since goes on top of it.
    if (savedUnanswered(doc)) {
      record(doc);
      pending = true;
      await flush().catch(() => {});
      return doc;
    }
    // The daemon renames a leaf without a new revision once a forwarded session starts; nothing
    // else at the same revision is news. Before the first record there is nothing to compare.
    const renamed = knownLeaves !== null && leafSessions(doc.tabs) !== knownLeaves;
    if (doc.revision === revision && !renamed) return null;
    // A put answered while this read was out: the read is no older than what was asked for but
    // older than what is held now, not a restarted owner. One that did restart answers the next
    // read, which asks past what it holds.
    if (after !== null && doc.revision >= after && doc.revision < revision) return doc;
    // Layouts live in daemon memory only, so a restart or a handover hands back a lower
    // revision - usually 0. Any revision that differs from the last one seen is authoritative,
    // a lower one included: keeping the old number would leave the loop waiting forever on a
    // store that only ever holds revision 0.
    const regressed = doc.revision < revision;
    if (regressed) publishedRevision = null;
    // A leaf renamed at the published revision is not an echo of the publish.
    const own = doc.revision === publishedRevision && !renamed;
    if (own) publishedRevision = null;
    // An edit not sent yet goes on top of the newer document instead of being overwritten by it.
    const held = revision;
    const rebased = !own && !regressed && (pending || publishing) ? await rebase(doc, localDocument) : null;
    // A put answered during that lookup: what it recorded is newer than this read.
    if (stopped || revision !== held) return doc;
    record(doc);
    if (regressed && doc.revision === 0) {
      // A fresh daemon forgot every layout. The host owns the document and rewrites it here; a
      // paired client must not publish over revision 0, and applying the empty document would
      // only blank its view until the host's publish arrives.
      if (!isPaired) await publishNow().catch(() => {});
      else if (firstDocument) schedulePublish(debounceMs);
      return doc;
    }
    const applied = own ? null : apply(rebased?.doc ?? doc);
    if (applied) await applied;
    if (rebased?.ahead && timer === null && !publishing && !stopped) schedulePublish(debounceMs);
    return doc;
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

  async function start(): Promise<void> {
    if (stopped) return;
    if (!discovered) {
      // Learn the current revision before deciding who publishes the first document.
      await pollOnce();
      if (stopped) return;
      // The host owns the empty document and publishes it; a paired client never does.
      if (!isPaired && revision === 0) {
        await publishNow().catch(() => {});
        if (stopped) return;
      }
    }
    while (!stopped) {
      const doc = await pollOnce();
      if (stopped) return;
      // A poll that returned nothing either failed or timed out host-side; either way a
      // bounded pause keeps a broken transport from spinning.
      if (!doc) await pause();
    }
  }


  return {
    start,
    stop() {
      stopped = true;
      clearTimer();
      paused?.();
    },
    localChanged,
    flush,
    revision: () => revision,
  };
}
