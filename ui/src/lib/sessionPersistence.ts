import { OWNER_ENDED_REASON } from "./paneContinuity";
import { LAST_SESSION_ASKED, TERMINAL_UNCONFIRMED } from "./recoveryReasonCopy";
import { hasValidProjectTarget } from "./projectIdentity";
import { isHubPane } from "./rolePanes";
import { localSplitIntent } from "./localSplitLifecycle";
import { createLayoutState, normalizeLayout, pruneTabWithoutSessions } from "../state/layout";
import { collectLeafIds, createLeafNode, removeLeaf, type PaneNode } from "../state/paneTree";
import type { WorkspaceState } from "../state/workspaceStore";
import type { TerminalActivity } from "./activity";
import {
  isNavigableBrowserUrl,
  isPrivateBrowserProfileId,
  loadBrowserSettings,
} from "./browserSettings";
import { getBrowserScroll, type BrowserScrollPosition } from "./browserHistory";
import { normalizeSessionId, providerSessionKeyForAgent } from "./agentResume";
import { normalizePaneExecutionMode } from "./paneExecutionMode";
import { isAbsoluteTerminalCwd } from "./terminalCwd";
import { isPairedProxySessionId } from "./remoteProject";
import type { RecoveryAuthorityEvidence } from "./tauri";
import {
  createStandbyBackendSessionId,
  getSessionProcessState,
  getSessionRecentScrollback,
  isStandbyBackendSessionId,
  REMOTE_SESSION_GONE_REASON,
  restoreSessionRecentScrollback,
} from "./sessionLifecycle";
import {
  createBrowserPaneContent,
  createDagPaneContent,
  createMailPaneContent,
  createRemoteBrowserPaneContent,
  createRemoteDesktopPaneContent,
  createTerminalPaneContent,
  isTerminalTab,
  worktreeIdentity,
  type BrowserPaneState,
  type BrowserTab,
  type LayoutState,
  type LegacyScrollFields,
  type PaneContent,
  type PersistedLayout,
  type PersistedTab,
  type PersistedTerminalSession,
  type PersistedWorkspace,
  type PersistedWorkspaceSession,
  type PersistedWorktree,
  type TabGroup,
  type TabPaneLayout,
  type SessionProcessState,
  type TerminalLifecycle,
  type TerminalSession,
  type TerminalTab,
  type WorkspaceTab,
  type Worktree,
} from "./types";
import { tabName } from "./wellFormedText";

export const WORKSPACE_SESSION_VERSION = 3;

const clampScrollAxis = (value: unknown): number =>
  typeof value === "number" && Number.isFinite(value) ? Math.max(0, Math.round(value)) : 0;

/**
 * Reads a scroll position from a browser tab/pane/persisted record that may carry the current
 * nested `scrollPosition`, the flat legacy `scrollX`/`scrollY` pair, or neither. Each axis prefers
 * the flat value; missing or non-finite axes become 0. Returns undefined only when the record has no
 * scroll data at all, so callers can fall back to the stored browser history position.
 */
export function readScrollPosition(raw: unknown): BrowserScrollPosition | undefined {
  if (typeof raw !== "object" || raw === null) return undefined;
  const fields = raw as LegacyScrollFields;
  const x = fields.scrollX ?? fields.scrollPosition?.x;
  const y = fields.scrollY ?? fields.scrollPosition?.y;
  if (x === undefined && y === undefined) return undefined;
  return { x: clampScrollAxis(x), y: clampScrollAxis(y) };
}

export { isPrivateBrowserProfileId };

const sessionPersistenceValueCache = new WeakMap<TerminalSession, string>();

/**
 * Identity of everything about the live sessions that has to reach disk. Saves are scheduled off
 * this key, so anything missing from it can change in memory and never be persisted. The agent
 * resume identity belongs here because an agent starts a new conversation inside the same pane
 * (`/new`) without touching its backend id or lifecycle.
 */
export function sessionPersistenceKey(sessions: Record<string, TerminalSession>): string {
  let result = "";
  let first = true;
  for (const id in sessions) {
    if (!Object.prototype.hasOwnProperty.call(sessions, id)) continue;
    const session = sessions[id];
    let tail = sessionPersistenceValueCache.get(session);
    if (tail === undefined) {
      const intent = localSplitIntent(session);
      const intentKey = intent === undefined ? "null" : JSON.stringify(intent);
      const attachTuple = session.attachTuple;
      const attachKey = attachTuple == null ? "null" : JSON.stringify(attachTuple);
      const executionModeKey =
        session.executionMode?.mode === "structured" ? `:${JSON.stringify(session.executionMode)}` : "";
      tail = `${session.recoveryState?.phase === "startFailed" ? session.recoveryState.reason : ""}:${session.backendSessionId ?? ""}:${session.lastBackendSessionId ?? ""}:${session.daemonEpoch ?? ""}:${session.incarnation ?? ""}:${getSessionProcessState(session)}:${session.lifecycle}:${session.agentType ?? ""}:${session.providerSession?.key ?? ""}:${session.providerSession?.id ?? ""}:${session.providerSession?.launcher ?? ""}:${session.providerSession?.transcriptPath ?? ""}:${session.ownerSessionId ?? ""}:${intentKey}:${attachKey}${executionModeKey}`;
      sessionPersistenceValueCache.set(session, tail);
    }
    if (!first) result += ",";
    first = false;
    result += `${id}:${tail}`;
  }
  return result;
}

function fnv1aUpdate(hash: number, text: string): number {
  let next = hash;
  for (let index = 0; index < text.length; index += 1) {
    next ^= text.charCodeAt(index);
    next = Math.imul(next, 0x01000193);
  }
  return next;
}

function fnv1aToken(text: string): string {
  return `${text.length}:${(fnv1aUpdate(0x811c9dc5, text) >>> 0).toString(16)}`;
}

const persistedJsonTokenCache = new WeakMap<object, string>();
const persistedTerminalSessionsTokenCache = new WeakMap<object, string>();
const persistedWorkspaceTokenCache = new WeakMap<PersistedWorkspace, string>();

function cachedJsonToken(value: unknown): string {
  if (value !== null && typeof value === "object") {
    const cached = persistedJsonTokenCache.get(value);
    if (cached !== undefined) return cached;
    const token = fnv1aToken(JSON.stringify(value) ?? "undefined");
    persistedJsonTokenCache.set(value, token);
    return token;
  }
  return fnv1aToken(JSON.stringify(value) ?? "undefined");
}

function cachedTerminalSessionsToken(
  terminalSessions: Record<string, PersistedTerminalSession> | undefined,
): string {
  if (!terminalSessions || typeof terminalSessions !== "object") return "0:811c9dc5";
  const cached = persistedTerminalSessionsTokenCache.get(terminalSessions);
  if (cached !== undefined) return cached;
  let hash = 0x811c9dc5;
  let totalLength = 0;
  for (const [sessionId, terminal] of Object.entries(terminalSessions)) {
    const serialized = terminal && typeof terminal === "object"
      ? JSON.stringify({ ...terminal, createdAt: 0 })
      : (JSON.stringify(terminal) ?? "undefined");
    hash = fnv1aUpdate(hash, sessionId);
    hash = fnv1aUpdate(hash, ":");
    hash = fnv1aUpdate(hash, serialized);
    hash = fnv1aUpdate(hash, ";");
    totalLength += sessionId.length + serialized.length + 2;
  }
  const token = `${totalLength}:${(hash >>> 0).toString(16)}`;
  persistedTerminalSessionsTokenCache.set(terminalSessions, token);
  return token;
}

function cachedWorkspaceFingerprint(workspace: PersistedWorkspace): string {
  if (!workspace || typeof workspace !== "object") {
    return fnv1aToken(JSON.stringify(workspace) ?? "undefined");
  }
  const cached = persistedWorkspaceTokenCache.get(workspace);
  if (cached !== undefined) return cached;
  // Sub-object caches keep this O(1) even when `withLayoutRecords` wraps an unchanged workspace
  // in a new shallow object solely to attach its records.
  const {
    layout,
    worktrees,
    worktreeLayouts,
    terminalSessions,
    activityBySessionId,
    ...rest
  } = workspace;
  const parts = [
    cachedJsonToken(rest),
    cachedJsonToken(worktrees),
    cachedJsonToken(layout),
    cachedJsonToken(worktreeLayouts),
    cachedTerminalSessionsToken(terminalSessions),
    cachedJsonToken(activityBySessionId),
  ];
  const token = fnv1aToken(parts.join("|"));
  persistedWorkspaceTokenCache.set(workspace, token);
  return token;
}

/**
 * Content fingerprint of a serialized session, used to skip a save whose document is identical to
 * the last one that reached disk. The save-time stamps (`timestamp`, per-session `createdAt`) are
 * rewritten on every serialization and carry no state, so they are left out; everything else is
 * hashed with FNV-1a using WeakMap-cached per-workspace and sub-object tokens so unchanged
 * workspaces never get cloned or re-serialized on save.
 */
export function persistedSessionFingerprint(session: PersistedWorkspaceSession): string {
  const { timestamp: _timestamp, workspaces, ...rest } = session;
  let hash = 0x811c9dc5;
  let totalLength = 0;
  const headerToken = fnv1aToken(JSON.stringify(rest) ?? "undefined");
  hash = fnv1aUpdate(hash, headerToken);
  totalLength += headerToken.length;
  for (const [id, workspace] of Object.entries(workspaces ?? {})) {
    const wsToken = cachedWorkspaceFingerprint(workspace);
    hash = fnv1aUpdate(hash, "|");
    hash = fnv1aUpdate(hash, id);
    hash = fnv1aUpdate(hash, "=");
    hash = fnv1aUpdate(hash, wsToken);
    totalLength += id.length + wsToken.length + 2;
  }
  return `${totalLength}:${(hash >>> 0).toString(16)}`;
}

function realPublicationBackendId(id: string | null | undefined): string | undefined {
  if (!id || isStandbyBackendSessionId(id)) return undefined;
  return id;
}

/** Persist the retained id only while the pane has no live backend, and never a standby id. */
function persistedLastBackendSessionId(session: TerminalSession): { lastBackendSessionId: string } | Record<string, never> {
  const last = realPublicationBackendId(session.lastBackendSessionId);
  const backendMissing = !session.backendSessionId || isStandbyBackendSessionId(session.backendSessionId);
  return last && backendMissing ? { lastBackendSessionId: last } : {};
}

/**
 * After restart, an exited pane keeps a real id for publication. A live backend stays the only id.
 * If the saved backend id itself was real and restore has just dropped it, that id is the last one.
 */
function restoredLastBackendSessionId(
  persistedLast: string | null | undefined,
  persistedBackend: string | null,
  restoredBackend: string | null,
  lifecycle: TerminalLifecycle,
): { lastBackendSessionId: string } | Record<string, never> {
  const exited = lifecycle === "exited" || lifecycle === "failed";
  if (!exited || realPublicationBackendId(restoredBackend)) return {};
  const retained = realPublicationBackendId(persistedLast) ?? realPublicationBackendId(persistedBackend);
  return retained ? { lastBackendSessionId: retained } : {};
}

export function serializeWorkspaceState(
  workspaceId: string,
  repoRoot: string,
  state: WorkspaceState,
  existingSession?: PersistedWorkspaceSession | null,
  project?: Pick<import("./types").RegisteredProject, "target" | "remoteWorkspaceId" | "gitRoot" | "gitRemote" | "gitCommonDir" | "gitBranch" | "gitHead" | "hostLabel">,
): PersistedWorkspaceSession {
  // A session written by a newer build holds fields this build cannot interpret. Stamping it with
  // our version would downgrade it on disk, so refuse to build a replacement and leave it untouched.
  if (existingSession && existingSession.version > WORKSPACE_SESSION_VERSION) {
    throw new Error(
      `Refusing to overwrite workspace session version ${existingSession.version} (this build writes ${WORKSPACE_SESSION_VERSION})`,
    );
  }
  const browserSettings = loadBrowserSettings();
  const restoreBrowserTabs = browserSettings.restoreTabsOnLaunch;

  const persistedWorktrees: PersistedWorktree[] = state.worktrees.map((wt) => ({
    path: wt.path,
    branch: wt.branch ?? "",
    head: wt.head,
    isMain: !wt.branch || wt.branch === "main" || wt.branch === "master",
    isLocked: Boolean(wt.locked),
  }));

  function serializeLayout(layoutState: LayoutState, layoutWorktreePath?: string | null): PersistedLayout {
    const normalizedLayout = normalizeLayout(layoutState);
    const persistedTabs: PersistedTab[] = [];

    /**
     * The persisted pane tree of one tab, with every private or non-restorable browser leaf
     * pruned. Returns null when nothing is left to restore (e.g. a split that was only private
     * browser panes).
     */
    function serializePaneTree(
      tab: WorkspaceTab,
      tabLayout: TabPaneLayout | undefined,
    ): {
      root: PaneNode;
      sessionIdsByLeafId: Record<string, string>;
      contentsByLeafId: Record<string, PaneContent>;
      activeLeafId: string | null;
      expandedLeafId: string | null;
    } | null {
      const fallbackPrimarySessionId = isTerminalTab(tab) ? tab.sessionId : "";
      let effectiveRoot: PaneNode | null = tabLayout?.root ?? createLeafNode(`leaf-persisted:${tab.id}`);
      const effectiveContents = tabLayout?.contentsByLeafId;

      if (tabLayout && effectiveContents) {
        for (const [leafId, content] of Object.entries(effectiveContents)) {
          if (content.kind !== "browser") continue;
          const rawBrowser = content.browser ?? content;
          if (!restoreBrowserTabs || isPrivateBrowserProfileId(rawBrowser.profileId)) {
            const nextRoot = removeLeaf(effectiveRoot, leafId);
            if (!nextRoot) return null;
            effectiveRoot = nextRoot;
          }
        }
      }

      const leafIds = collectLeafIds(effectiveRoot);
      if (leafIds.length === 0) return null;
      const contentsByLeafId: Record<string, PaneContent> = {};
      const sessionIdsByLeafId: Record<string, string> = {};

      for (const leafId of leafIds) {
        const content = effectiveContents?.[leafId];
        if (content) {
          if (content.kind === "browser") {
            const rawBrowser = content.browser ?? content;
            const worktreePath = rawBrowser.worktreePath || layoutWorktreePath || undefined;
            const scrollPosition: BrowserScrollPosition | undefined =
              readScrollPosition(rawBrowser) ?? getBrowserScroll(rawBrowser.browserId ?? "", rawBrowser.url ?? "") ?? undefined;
            contentsByLeafId[leafId] = createBrowserPaneContent({
              browserId: rawBrowser.browserId ?? "",
              url: rawBrowser.url ?? "",
              title: rawBrowser.title ?? null,
              loading: rawBrowser.loading ?? false,
              canGoBack: rawBrowser.canGoBack ?? false,
              canGoForward: rawBrowser.canGoForward ?? false,
              zoomFactor: rawBrowser.zoomFactor,
              profileId: rawBrowser.profileId,
              worktreePath,
              worktreeLabel: rawBrowser.worktreeLabel,
              ...(scrollPosition ? { scrollPosition, scrollX: scrollPosition.x, scrollY: scrollPosition.y } : {}),
            });
            sessionIdsByLeafId[leafId] = "";
          } else if (content.kind === "dag") {
            const rawDag = content.dag ?? content;
            contentsByLeafId[leafId] = createDagPaneContent({
              runId: rawDag.runId ?? null,
            });
            sessionIdsByLeafId[leafId] = "";
          } else if (content.kind === "file" || content.kind === "remoteDesktop" || content.kind === "remoteBrowser" || content.kind === "mail") {
            contentsByLeafId[leafId] = content;
            sessionIdsByLeafId[leafId] = "";
          } else {
            contentsByLeafId[leafId] = createTerminalPaneContent(content.sessionId);
            sessionIdsByLeafId[leafId] = content.sessionId;
          }
        } else {
          const sessId = tabLayout?.sessionIdsByLeafId?.[leafId] ?? fallbackPrimarySessionId;
          contentsByLeafId[leafId] = createTerminalPaneContent(sessId);
          sessionIdsByLeafId[leafId] = sessId;
        }
      }

      const activeLeafId =
        tabLayout?.activeLeafId && leafIds.includes(tabLayout.activeLeafId)
          ? tabLayout.activeLeafId
          : leafIds[0] ?? null;
      const expandedLeafId =
        tabLayout?.expandedLeafId && leafIds.includes(tabLayout.expandedLeafId)
          ? tabLayout.expandedLeafId
          : null;

      return { root: effectiveRoot, sessionIdsByLeafId, contentsByLeafId, activeLeafId, expandedLeafId };
    }

    /**
     * A non-terminal tab keeps its own typed record, and its split pane tree rides along in the
     * legacy pane fields: a browser tab split with a terminal pane must come back as the same
     * mixed split, not as a lone browser.
     */
    function serializeMixedPaneFields(tab: WorkspaceTab): Partial<PersistedTab> {
      const tabLayout = normalizedLayout.layoutsByTabId[tab.id];
      if (!tabLayout || tabLayout.root.type !== "split") return {};
      const pane = serializePaneTree(tab, tabLayout);
      if (!pane) return {};
      return {
        paneTree: pane.root,
        sessionIdsByLeafId: pane.sessionIdsByLeafId,
        contentsByLeafId: pane.contentsByLeafId,
        activeLeafId: pane.activeLeafId,
        expandedLeafId: pane.expandedLeafId,
      };
    }

    for (const tab of normalizedLayout.tabs) {
      if (tab.kind === "browser") {
        if (!restoreBrowserTabs || isPrivateBrowserProfileId(tab.profileId)) continue;
        const worktreePath = tab.worktreePath || layoutWorktreePath || undefined;
        const scrollPosition: BrowserScrollPosition | undefined =
          readScrollPosition(tab) ?? getBrowserScroll(tab.browserId, tab.url) ?? undefined;
        persistedTabs.push({
          id: tab.id,
          kind: "browser",
          label: tab.label,
          worktreePath,
          pinned: Boolean(tab.pinned),
          browser: {
            browserId: tab.browserId,
            url: tab.url,
            title: tab.title ?? null,
            loading: tab.loading,
            canGoBack: tab.canGoBack,
            canGoForward: tab.canGoForward,
            zoomFactor: tab.zoomFactor,
            profileId: tab.profileId,
            worktreePath,
            worktreeLabel: tab.worktreeLabel,
            scrollPosition,
            scrollX: scrollPosition?.x,
            scrollY: scrollPosition?.y,
          },
          ...serializeMixedPaneFields(tab),
        });
        continue;
      }

      if (tab.kind === "remoteDesktop") {
        persistedTabs.push({
          id: tab.id,
          kind: "remoteDesktop",
          label: tab.label,
          pinned: Boolean(tab.pinned),
          remoteDesktop: { hostId: tab.hostId },
          ...serializeMixedPaneFields(tab),
        });
        continue;
      }

      if (tab.kind === "remoteBrowser") {
        persistedTabs.push({
          id: tab.id,
          kind: "remoteBrowser",
          label: tab.label,
          pinned: Boolean(tab.pinned),
          remoteBrowser: { hostId: tab.hostId, browserId: tab.browserId, title: tab.title },
          ...serializeMixedPaneFields(tab),
        });
        continue;
      }

      if (tab.kind === "mail") {
        persistedTabs.push({
          id: tab.id,
          kind: "mail",
          label: tab.label,
          pinned: Boolean(tab.pinned),
          ...serializeMixedPaneFields(tab),
        });
        continue;
      }

      if (tab.kind === "file") {
        persistedTabs.push({
          id: tab.id,
          kind: "file",
          label: tab.label,
          ...(tab.customLabel !== undefined ? { customTitle: tab.customLabel } : {}),
          pinned: Boolean(tab.pinned),
          file: {
            path: tab.path,
            ...(tab.remote ? { remote: tab.remote } : {}),
            backendSessionId: tab.backendSessionId,
            line: tab.line,
            col: tab.col,
            workspaceId: tab.workspaceId,
            previewId: tab.previewId,
          },
          ...serializeMixedPaneFields(tab),
        });
        continue;
      }

      const tabLayout = normalizedLayout.layoutsByTabId[tab.id];
      const pane = serializePaneTree(tab, tabLayout);
      if (!pane) continue;

      persistedTabs.push({
        id: tab.id,
        kind: "terminal",
        label: tab.label,
        pinned: Boolean(tab.pinned),
        ...(tab.customLabel ? { customTitle: tab.customLabel } : {}),
        terminal: {
          primarySessionId: tab.sessionId,
          paneTree: pane.root,
          sessionIdsByLeafId: pane.sessionIdsByLeafId,
          contentsByLeafId: pane.contentsByLeafId,
          activeLeafId: pane.activeLeafId,
          expandedLeafId: pane.expandedLeafId,
        },
      });
    }

    const tabIds = new Set(persistedTabs.map((t) => t.id));
    const activeTabId =
      normalizedLayout.activeTabId && tabIds.has(normalizedLayout.activeTabId)
        ? normalizedLayout.activeTabId
        : (persistedTabs[0]?.id ?? null);
    const primaryTabId =
      normalizedLayout.primaryTabId && tabIds.has(normalizedLayout.primaryTabId)
        ? normalizedLayout.primaryTabId
        : (persistedTabs[0]?.id ?? null);

    return {
      splitMode: normalizedLayout.split ?? "none",
      primaryTabId,
      secondaryTabId: normalizedLayout.secondaryTabId ?? null,
      activeTabId,
      tabs: persistedTabs,
      tabGroups: Object.values(normalizedLayout.tabGroups ?? {}).map((group) => ({
        id: group.id,
        tabIds: group.tabIds.filter((id) => tabIds.has(id)),
        activeTabId: group.activeTabId && tabIds.has(group.activeTabId) ? group.activeTabId : null,
      })),
      tabGroupLayout: normalizedLayout.tabGroupLayout ?? null,
      focusedGroupId: normalizedLayout.focusedGroupId ?? null,
    };
  }

  const persistedLayout = serializeLayout(state.layout, state.activeWorktreePath);
  const persistedWorktreeLayouts: Record<string, PersistedLayout> = {};
  for (const [wtPath, layout] of Object.entries(state.worktreeLayouts ?? {})) {
    if (layout) {
      persistedWorktreeLayouts[wtPath] = serializeLayout(layout, wtPath);
    }
  }

  const allPersistedLayouts = [persistedLayout, ...Object.values(persistedWorktreeLayouts)];
  const referencedSessionIds = new Set<string>();
  for (const layout of allPersistedLayouts) {
    for (const tab of layout.tabs) {
      // Mixed tabs keep a terminal pane in the legacy pane fields, so the session reference walk
      // is the same for every kind and no restored PTY is dropped from the snapshot.
      const terminal = tab.terminal;
      if (terminal?.primarySessionId) referencedSessionIds.add(terminal.primarySessionId);
      const paneSessions = terminal?.sessionIdsByLeafId ?? tab.sessionIdsByLeafId;
      for (const sessionId of Object.values(paneSessions ?? {})) {
        if (sessionId) referencedSessionIds.add(sessionId);
      }
      const paneContents = terminal?.contentsByLeafId ?? tab.contentsByLeafId;
      if (paneContents) {
        for (const content of Object.values(paneContents)) {
          if (content && content.kind === "terminal" && content.sessionId) {
            referencedSessionIds.add(content.sessionId);
          }
        }
      }
    }
  }

  const persistedTerminalSessions: Record<string, PersistedTerminalSession> = {};
  const createdAt = Date.now();
  // A local pane's standby id is a frontend-only placeholder for "no process yet": it names no
  // daemon session, so it is written as the absence it stands for. Only a remote pane persists
  // one, where it records that the remote backend was confirmed gone (`isRemoteGone` on load).
  const projectTarget = project?.target ?? existingSession?.workspaces[workspaceId]?.target;
  const isRemoteProject = projectTarget?.kind === "ssh" || projectTarget?.kind === "pairedDaemon" ||
    workspaceId.startsWith("ssh:") || workspaceId.startsWith("daemon:");
  const persistedBackendId = (id: string | null): string | null =>
    !isRemoteProject && isStandbyBackendSessionId(id) ? null : id;
  for (const [id, sess] of Object.entries(state.sessions)) {
    if (!sess || (!referencedSessionIds.has(id) && !localSplitIntent(sess))) continue;
    const activity = state.activityBySessionId?.[id];
    const agentType = sess.agentType ?? (activity?.isAgent && activity?.agentType ? activity.agentType : null);
    persistedTerminalSessions[id] = {
      localSessionId: sess.id,
      backendSessionId: persistedBackendId(sess.backendSessionId),
      ...persistedLastBackendSessionId(sess),
      processState: getSessionProcessState(sess),
      worktreePath: sess.worktreePath ?? sess.cwd,
      cwd: sess.cwd,
      daemonEpoch: sess.daemonEpoch != null ? String(sess.daemonEpoch) : null,
      lastOutputSequence: sess.lastOutputSequence != null ? String(sess.lastOutputSequence) : null,
      agentType,
      agentSessionId: sess.agentSessionId ?? null,
      providerSession: sess.providerSession ?? null,
      ...(sess.ownerSessionId ? { ownerSessionId: sess.ownerSessionId } : {}),
      ...(sess.recoveryState?.phase === "startFailed" ? { startFailure: sess.recoveryState.reason } : {}),
      ...(sess.continuity?.reason === OWNER_ENDED_REASON ? { continuity: sess.continuity } : {}),
      ...(sess.executionMode?.mode === "structured" ? { executionMode: sess.executionMode } : {}),
      recentScrollback: getSessionRecentScrollback(id),
      createdAt,
      incarnation: sess.incarnation ?? null,
      attachTuple: sess.attachTuple,
      spawnIntent: localSplitIntent(sess),
    };
  }

  const persistedActivity: Record<string, TerminalActivity> = {};
  if (state.activityBySessionId) {
    for (const [sessionId, activity] of Object.entries(state.activityBySessionId)) {
      if (activity && referencedSessionIds.has(sessionId)) {
        persistedActivity[sessionId] = { ...activity };
      }
    }
  }

  const target = project?.target ?? existingSession?.workspaces[workspaceId]?.target;
  const workspace: PersistedWorkspace = {
    workspaceId,
    repoRoot,
    target: target?.kind === "pairedDaemon" ? { kind: "pairedDaemon", hostId: target.hostId } : target,
    remoteWorkspaceId: project?.remoteWorkspaceId ?? existingSession?.workspaces[workspaceId]?.remoteWorkspaceId,
    gitRoot: project?.gitRoot === undefined ? existingSession?.workspaces[workspaceId]?.gitRoot : project.gitRoot,
    gitRemote: project?.gitRemote === undefined ? existingSession?.workspaces[workspaceId]?.gitRemote : project.gitRemote,
    gitCommonDir: project?.gitCommonDir === undefined ? existingSession?.workspaces[workspaceId]?.gitCommonDir : project.gitCommonDir,
    gitBranch: project?.gitBranch === undefined ? existingSession?.workspaces[workspaceId]?.gitBranch : project.gitBranch,
    gitHead: project?.gitHead === undefined ? existingSession?.workspaces[workspaceId]?.gitHead : project.gitHead,
    hostLabel: project?.hostLabel === undefined ? existingSession?.workspaces[workspaceId]?.hostLabel : project.hostLabel,
    worktrees: persistedWorktrees,
    activeWorktreePath: state.activeWorktreePath,
    layout: persistedLayout,
    ...(Object.keys(persistedWorktreeLayouts).length > 0 ? { worktreeLayouts: persistedWorktreeLayouts } : {}),
    terminalSessions: persistedTerminalSessions,
    ...(Object.keys(persistedActivity).length > 0 ? { activityBySessionId: persistedActivity } : {}),
  };

  const workspaces = {
    ...(existingSession?.workspaces ?? {}),
    [workspaceId]: workspace,
  };

  return {
    version: WORKSPACE_SESSION_VERSION,
    timestamp: Date.now(),
    activeWorkspaceId: workspaceId,
    workspaces,
  };
}

/**
 * Persisted-before-retirement sessions carry agentType "gemini"; restore maps it
 * to "antigravity" so old panes get the Antigravity resume affordance
 * (agy --conversation <id>) instead of a dead "cannot be reconnected" card.
 */
export function migrateLegacyAgentType(agentType: string | null | undefined): string | null | undefined {
  if (agentType == null) return agentType;
  if (agentType.trim().toLowerCase() === "gemini") return "antigravity";
  return agentType;
}

/// Restore-time correction of a record persisted before the omo/maho split settled.
///
/// A pane running the native `mhc` binary used to be recorded as `omo`. The record itself carries
/// the witness that settles it: `mhc` is maho's launcher, and omo never had one. Only records that
/// already carry that witness are migrated; a record with no launcher keeps its identity and is
/// corrected by the daemon's reconciliation followed by the reducer, not by disk. Idempotent.
export function migrateOmoLaunchedByMhc(
  agentType: string | null | undefined,
  providerSession: { launcher?: string | null } | null | undefined,
): string | null | undefined {
  if (agentType == null) return agentType;
  if (agentType.trim().toLowerCase() !== "omo") return agentType;
  if (providerSession?.launcher !== "mhc") return agentType;
  return "maho";
}

export type LiveSessionInventoryItem =
  | string
  | {
      sessionId: string;
      incarnation?: string | null;
      daemonEpoch?: string | number | null;
      worktreePath?: string | null;
      running?: boolean;
      affirmativeExit?: boolean;
      recoveryAuthority?: RecoveryAuthorityEvidence | null;
      continuity?: import("./types").PaneContinuity | null;
    };

export type LiveSessionInventory =
  | Iterable<LiveSessionInventoryItem>
  | {
      authoritative?: boolean;
      complete?: boolean;
      epoch?: string | null;
      daemonEpoch?: string | null;
      sessionIds?: Iterable<LiveSessionInventoryItem>;
      sessions?: Iterable<LiveSessionInventoryItem>;
    }
  | Map<string, { incarnation?: string | null; daemonEpoch?: string | number | null; running?: boolean; affirmativeExit?: boolean; recoveryAuthority?: RecoveryAuthorityEvidence | null } | boolean>
  | null;

export function deserializeWorkspaceState(
  workspaceId: string,
  persistedSession: PersistedWorkspaceSession,
  liveBackendSessionIds?: LiveSessionInventory,
  options?: { hostBootMs?: number | null },
): WorkspaceState | null {
  const ws = persistedSession.workspaces?.[workspaceId];
  if (!ws) return null;
  // Unknown future schema: unreadable here, not reinterpreted as v3 (the stored data is left as is).
  if (persistedSession.version > WORKSPACE_SESSION_VERSION) return null;
  if ((workspaceId.startsWith("daemon:") || ws.target?.kind === "pairedDaemon") &&
    !hasValidProjectTarget({ ...ws, workspaceId })) return null;
  const isV2 = (persistedSession.version ?? 1) >= 2;
  const hostBootMs = typeof options?.hostBootMs === "number" && Number.isFinite(options.hostBootMs)
    ? options.hostBootMs
    : null;

  const browserSettings = loadBrowserSettings();
  const restoreBrowser = browserSettings.restoreTabsOnLaunch;
  // A tab keeps every profile the settings still list. Whether this platform can open it now
  // (a named profile on macOS needs the Chromium engine) is decided when the tab is created
  // (`resolveCreateProfileId`), which reads the engine status first: restore runs before the
  // startup status read, and filtering here moved every named-profile tab to Default for good.
  const knownProfiles = new Set(browserSettings.profiles.map((profile) => profile.id));
  const fallbackProfileId = browserSettings.defaultProfileId;

  let globalLiveEpoch: string | null = null;
  const liveSessionMap = new Map<string, { daemonEpoch: string | null; running: boolean; incarnation?: string | null; recoveryAuthority?: RecoveryAuthorityEvidence | null; continuity?: import("./types").PaneContinuity | null }>();
  const hasLiveSessionQuery = liveBackendSessionIds !== null && liveBackendSessionIds !== undefined;
  let isAuthoritative = hasLiveSessionQuery;
  if (typeof liveBackendSessionIds === "object" && liveBackendSessionIds !== null) {
    if ("authoritative" in liveBackendSessionIds && liveBackendSessionIds.authoritative === false) {
      isAuthoritative = false;
    } else if ("complete" in liveBackendSessionIds && liveBackendSessionIds.complete === false) {
      isAuthoritative = false;
    }
  }

  if (hasLiveSessionQuery && liveBackendSessionIds) {
    if (
      liveBackendSessionIds instanceof Map ||
      (typeof liveBackendSessionIds === "object" &&
        "has" in liveBackendSessionIds &&
        "get" in liveBackendSessionIds &&
        "entries" in liveBackendSessionIds &&
        typeof liveBackendSessionIds.get === "function" &&
        typeof liveBackendSessionIds.entries === "function")
    ) {
      for (const [key, value] of (liveBackendSessionIds as Map<any, any>).entries()) {
        const itemEpoch = typeof value === "object" && value !== null && value.daemonEpoch != null ? String(value.daemonEpoch) : globalLiveEpoch;
        const isRunning = typeof value === "object" && value !== null && "running" in value ? value.running !== false : value !== false;
        liveSessionMap.set(String(key), {
          daemonEpoch: itemEpoch,
          running: isRunning,
          incarnation: typeof value === "object" && value !== null ? value.incarnation ?? null : null,
          recoveryAuthority: typeof value === "object" && value !== null ? value.recoveryAuthority ?? null : null,
        });
      }
    } else if (
      typeof liveBackendSessionIds === "object" &&
      !("length" in liveBackendSessionIds) &&
      !liveBackendSessionIds[Symbol.iterator as keyof typeof liveBackendSessionIds]
    ) {
      const container = liveBackendSessionIds as {
        authoritative?: boolean;
        complete?: boolean;
        epoch?: string | null;
        daemonEpoch?: string | null;
        sessionIds?: Iterable<LiveSessionInventoryItem>;
        sessions?: Iterable<LiveSessionInventoryItem>;
      };
      const rawEpoch = container.epoch ?? container.daemonEpoch;
      if (rawEpoch != null) {
        globalLiveEpoch = String(rawEpoch);
      }
      const sessionList = container.sessions ?? container.sessionIds ?? [];
      for (const item of sessionList) {
        if (typeof item === "string") {
          liveSessionMap.set(item, { daemonEpoch: globalLiveEpoch, running: true });
        } else if (item && typeof item === "object" && "sessionId" in item) {
          const itemEpoch = item.daemonEpoch != null ? String(item.daemonEpoch) : globalLiveEpoch;
          const isRunning = item.running !== false;
          liveSessionMap.set(item.sessionId, {
            daemonEpoch: itemEpoch,
            running: isRunning,
            incarnation: item.incarnation ?? null,
            recoveryAuthority: item.recoveryAuthority ?? null,
            continuity: item.continuity ?? null,
          });
        }
      }
    } else {
      for (const item of liveBackendSessionIds as Iterable<LiveSessionInventoryItem>) {
        if (typeof item === "string") {
          liveSessionMap.set(item, { daemonEpoch: null, running: true });
        } else if (item && typeof item === "object" && "sessionId" in item) {
          const itemEpoch = item.daemonEpoch != null ? String(item.daemonEpoch) : null;
          if (itemEpoch !== null && globalLiveEpoch === null) {
            globalLiveEpoch = itemEpoch;
          }
          const isRunning = item.running !== false;
          liveSessionMap.set(item.sessionId, {
            daemonEpoch: itemEpoch,
            running: isRunning,
            incarnation: item.incarnation ?? null,
            recoveryAuthority: item.recoveryAuthority ?? null,
            continuity: item.continuity ?? null,
          });
        }
      }
    }
  }

  const worktrees: Worktree[] = (ws.worktrees || []).map((wt) => ({
    // HMR snapshots predate project metadata but retain the reserved backend ID.
    ...(ws.target?.kind === "pairedDaemon" || ws.target?.kind === "ssh" || workspaceId.startsWith("ssh:") ? { workspaceId } : {}),
    path: wt.path,
    branch: wt.branch ? (wt.branch.startsWith("refs/heads/") ? wt.branch : `refs/heads/${wt.branch}`) : null,
    head: wt.head,
    bare: false,
    detached: false,
    locked: wt.isLocked ? "locked" : null,
    prunable: null,
  }));
  // A pane can outlive its worktree's row. Its row comes back with it, and the next complete listing
  // decides with the owner whether it stays.
  const listedPaths = new Set(worktrees.map((wt) => wt.path));
  if (listedPaths.size > 0) {
    const panePaths = new Set(Object.values(ws.terminalSessions ?? {}).map((session) => session.worktreePath));
    for (const path of Object.keys(ws.worktreeLayouts ?? {})) {
      if (listedPaths.has(path) || !panePaths.has(path)) continue;
      worktrees.push({ ...(worktrees[0].workspaceId ? { workspaceId } : {}), path, head: "", branch: null,
        bare: false, detached: false, locked: null, prunable: null });
    }
  }
  const knownWorktreePaths = new Set(worktrees.map((wt) => wt.path));

  const sessions: Record<string, TerminalSession> = {};
  for (const [mapKey, persisted] of Object.entries(ws.terminalSessions || {})) {
    // A saved local pane whose session the daemon replaced restores as the current one.
    const savedId = persisted.backendSessionId;
    const replaced = ws.target?.kind !== "ssh" && ws.target?.kind !== "pairedDaemon" && !workspaceId.startsWith("ssh:") &&
      savedId && !liveSessionMap.has(savedId)
      ? [...liveSessionMap].find(([, row]) => row.continuity?.recoveredFrom === savedId)
      : undefined;
    const sess = replaced
      ? { ...persisted, backendSessionId: replaced[0], daemonEpoch: replaced[1].daemonEpoch,
          incarnation: replaced[1].incarnation ?? null, lastOutputSequence: null }
      : persisted;
    const localSessionId = sess.localSessionId || mapKey || sess.sessionId || "";
    if (!localSessionId) continue;
    // A pane the supervisor's hub launched, saved by a build that adopted it, is not restored: its
    // tab or split leaf goes with it (`pruneLayoutMissingSessions`) and its process keeps running.
    if (isHubPane(sess.rolePane)) continue;
    const savedBackendSessionId = isV2 ? (sess.backendSessionId ?? null) : (sess.backendSessionId ?? sess.sessionId ?? null);
    const isSshSession = ws.target?.kind === "ssh" || workspaceId.startsWith("ssh:");
    const isPairedSession = ws.target?.kind === "pairedDaemon";
    // A local pane that was asleep when this file was saved carries the frontend-only standby id
    // `prepareDiskRestoredState` gave it. It names no daemon session and never did: no process
    // backs it. Read as a real id it restored as "reconnecting" (no epoch, so the pre-boot proof
    // could not fire), recovery then confirmed it absent and the shell pane stayed exited for
    // good - every pane not opened since the previous restore was lost on the next one (a second
    // crash, or even a clean relaunch after a crash). It restores exactly like a pane with no id.
    const persistedBackendSessionId = !isSshSession && !isPairedSession && isStandbyBackendSessionId(savedBackendSessionId)
      ? null
      : savedBackendSessionId;
    const persistedEpoch = sess.daemonEpoch != null ? String(sess.daemonEpoch) : null;
    const persistedSequence = sess.lastOutputSequence != null ? String(sess.lastOutputSequence) : null;

    let backendSessionId: string | null = null;
    let daemonEpoch: string | null = null;
    let lastOutputSequence: string | null = null;
    let lifecycle: TerminalLifecycle = "exited";
    let processState: SessionProcessState = sess.processState === "suspended" ? "suspended" : sess.processState === "hibernated" ? "hibernated" : "standby";

    // A remote pane saved after its backend was confirmed gone carries a frontend-only standby id.
    // It names no remote target, so it restores in the same gone shape instead of a reattach.
    const isRemoteGone = (isSshSession || isPairedSession) && isStandbyBackendSessionId(persistedBackendSessionId);
    // daemonEpoch is the owning local daemon's start wall-clock (ms). A daemon that started
    // before the host booted cannot have survived the reboot, nor can its PTYs: this is
    // positive exit evidence, unlike inventory absence (INV-1).
    const persistedEpochMs = persistedEpoch !== null && /^\d+$/.test(persistedEpoch.trim())
      ? Number(persistedEpoch.trim())
      : null;
    const isPreBootLocal = !isSshSession && !isPairedSession && Boolean(persistedBackendSessionId) &&
      hostBootMs !== null && persistedEpochMs !== null && Number.isSafeInteger(persistedEpochMs) &&
      persistedEpochMs < hostBootMs &&
      !(sess.spawnIntent && (!sess.spawnIntent.ready || sess.spawnIntent.cancelRequested));
    const persistedLifecycle: TerminalLifecycle = "working";
    let isReconnecting = false;
    let isBlockedConflict = false;
    if (isRemoteGone) {
      backendSessionId = createStandbyBackendSessionId(localSessionId);
      daemonEpoch = null;
      lastOutputSequence = null;
      lifecycle = "exited";
      processState = "standby";
    } else if (isPairedSession) {
      // Local inventory is not authority for remote liveness or remote epochs.
      // Retain the proxy binding for exact-target reattach, never create a shell.
      backendSessionId = persistedBackendSessionId;
      daemonEpoch = persistedEpoch;
      lastOutputSequence = null;
      lifecycle = persistedBackendSessionId ? "working" : "exited";
      processState = persistedBackendSessionId ? "running" : processState;
    } else if (isSshSession && persistedBackendSessionId) {
      // SSH backend IDs identify persisted remote targets across daemon epochs.
      // List absence/running=false cannot establish remote process death; status can.
      backendSessionId = persistedBackendSessionId;
      // A proxy pane keeps the paired machine's epoch; the live list names the serving daemon, which
      // may have been replaced since, so the saved cursor cannot be trusted either.
      const isProxy = isPairedProxySessionId(persistedBackendSessionId);
      daemonEpoch = isProxy ? persistedEpoch
        : liveSessionMap.get(persistedBackendSessionId)?.daemonEpoch ?? persistedEpoch;
      lastOutputSequence = !isProxy && daemonEpoch === persistedEpoch ? persistedSequence : null;
      lifecycle = "working";
      processState = "running";
    } else if (isPreBootLocal) {
      backendSessionId = null;
      daemonEpoch = null;
      lastOutputSequence = null;
      lifecycle = "exited";
      processState = "standby";
    } else if (!hasLiveSessionQuery || !isAuthoritative) {
      // When we have not heard an authoritative daemon answer (e.g. during launch / handover
      // reconciliation), a persisted session is assumed alive and treated as reconnecting.
      // Keep its persisted backendSessionId so the user can reattach or recover.
      const isLive = Boolean(persistedBackendSessionId);
      backendSessionId = isLive ? persistedBackendSessionId : null;
      daemonEpoch = isLive ? persistedEpoch : null;
      lastOutputSequence = isLive ? (daemonEpoch === persistedEpoch ? persistedSequence : null) : null;
      lifecycle = isLive ? persistedLifecycle : "exited";
      processState = isLive ? processState : "standby";
      if (isLive && (!hasLiveSessionQuery || !liveSessionMap.has(persistedBackendSessionId!))) {
        isReconnecting = true;
      }
    } else {
      if (!persistedBackendSessionId) {
        backendSessionId = null;
        daemonEpoch = null;
        lastOutputSequence = null;
        lifecycle = "exited";
      } else if (!liveSessionMap.has(persistedBackendSessionId)) {
        // Under consistent recovery (INV-1):
        // Scoped absence in listSessions does NOT establish process death.
        // Preserve persistedBackendSessionId, mark reconnecting, retain persisted lifecycle.
        backendSessionId = persistedBackendSessionId;
        daemonEpoch = persistedEpoch;
        lastOutputSequence = persistedSequence;
        lifecycle = persistedLifecycle;
        isReconnecting = true;
      } else {
        const liveInfo = liveSessionMap.get(persistedBackendSessionId);
        const effectiveLiveEpoch = liveInfo?.daemonEpoch ?? globalLiveEpoch;
        const isProcessRunning = liveInfo ? liveInfo.running !== false : true;

        // Under consistent recovery, daemon epoch change alone cannot prove identity without matching incarnation.
        // A live hit with missing incarnation under changed epoch stays unconfirmed, not adopted.
        let epochMatches = false;
        if (effectiveLiveEpoch !== null && persistedEpoch !== null) {
          if (effectiveLiveEpoch === persistedEpoch) {
            epochMatches = true;
          } else if (sess.incarnation && liveInfo?.incarnation && sess.incarnation === liveInfo.incarnation) {
            epochMatches = true;
          } else {
            epochMatches = false;
          }
        } else if (effectiveLiveEpoch === null && persistedEpoch === null) {
          epochMatches = true;
        }

        const hasIncarnationConflict = Boolean(
          sess.incarnation && liveInfo?.incarnation && sess.incarnation !== liveInfo.incarnation
        );
        const authority = liveInfo?.recoveryAuthority;
        const matchesIncarnation = Boolean(
          sess.incarnation &&
          (authority?.incarnation ?? liveInfo?.incarnation) === sess.incarnation
        );
        const authEpoch = authority?.daemonEpoch != null ? String(authority.daemonEpoch) : null;
        const liveEpoch = effectiveLiveEpoch != null ? String(effectiveLiveEpoch) : null;
        const matchesEpoch = Boolean(
          persistedEpoch &&
          authEpoch &&
          authEpoch === persistedEpoch &&
          (!liveEpoch || liveEpoch === persistedEpoch)
        );
        const hasAffirmativeExitProof = Boolean(
          liveInfo &&
          liveInfo.running === false &&
          authority &&
          authority.status === "affirmative_exit" &&
          matchesIncarnation &&
          matchesEpoch
        );

        if (hasIncarnationConflict) {
          // Different incarnation is blocked (identity conflict), NOT adopted, NOT killed, and NOT speculative running (INV-3)
          backendSessionId = persistedBackendSessionId;
          daemonEpoch = persistedEpoch;
          lastOutputSequence = persistedSequence;
          lifecycle = persistedLifecycle;
          isBlockedConflict = true;
        } else if (hasAffirmativeExitProof) {
          backendSessionId = null;
          daemonEpoch = null;
          lastOutputSequence = null;
          lifecycle = "exited";
        } else if (epochMatches && isProcessRunning && Boolean(sess.incarnation && liveInfo?.incarnation === sess.incarnation)) {
          backendSessionId = persistedBackendSessionId;
          daemonEpoch = effectiveLiveEpoch ?? persistedEpoch;
          lastOutputSequence = daemonEpoch === persistedEpoch ? persistedSequence : null;
          lifecycle = "working";
          processState = "running";
        } else {
          // Unconfirmed absence or epoch mismatch with missing incarnation: retain identity (INV-1)
          backendSessionId = persistedBackendSessionId;
          daemonEpoch = persistedEpoch;
          lastOutputSequence = persistedSequence;
          lifecycle = persistedLifecycle;
          isReconnecting = true;
        }
      }
    }
    if (!isSshSession && !isPairedSession && !isPreBootLocal && persistedBackendSessionId && lifecycle === "exited") {
      const live = liveSessionMap.get(persistedBackendSessionId);
      const epoch = live?.daemonEpoch ?? globalLiveEpoch;
      // Absence in a new epoch cannot establish death in a draining predecessor.
      if (live?.running !== false && persistedEpoch !== null && epoch !== null && epoch !== persistedEpoch &&
          (!live || !sess.incarnation || !live.incarnation)) {
        backendSessionId = persistedBackendSessionId;
        daemonEpoch = persistedEpoch;
        lastOutputSequence = persistedSequence;
        lifecycle = persistedLifecycle;
        isReconnecting = true;
      }
    }

    const worktreePath = sess.worktreePath || sess.cwd;
    const matchingWorktree = worktrees.find((wt) => wt.path === worktreePath);
    const activity = ws.activityBySessionId?.[localSessionId];
    const fallbackAgentType = activity?.isAgent && activity?.agentType ? activity.agentType : null;
    const agentType = migrateLegacyAgentType(sess.agentType) ?? migrateLegacyAgentType(fallbackAgentType);
    const agentSessionId = sess.agentSessionId ?? null;
    const legacyProviderKey = agentType ? providerSessionKeyForAgent(agentType) : null;
    const normalizedLegacyId = agentSessionId ? normalizeSessionId(agentSessionId) : null;
    const restoredProviderSession = sess.providerSession ?? (
      legacyProviderKey && normalizedLegacyId
        ? { key: legacyProviderKey, id: normalizedLegacyId }
        : null
    );
    // Records written before the split settled say `omo` while their own launcher witness says the
    // native `mhc` owned the conversation; migrate on the witness, never on the label alone.
    const migratedAgentType =
      migrateOmoLaunchedByMhc(agentType, restoredProviderSession) ?? agentType;
    restoreSessionRecentScrollback(localSessionId, sess.recentScrollback);
    // A cwd persisted before the value was validated can be probe output rather than a path
    // (`cwd|rtd info error: …`); such a value must never become a pane's cwd again.
    const restoredCwd = isAbsoluteTerminalCwd(sess.cwd) ? sess.cwd : null;
    sessions[localSessionId] = {
      id: localSessionId,
      cwd: restoredCwd ?? worktreePath,
      worktreePath,
      workspaceId,
      worktree: matchingWorktree ? worktreeIdentity(matchingWorktree) : null,
      backendSessionId,
      ...restoredLastBackendSessionId(sess.lastBackendSessionId, persistedBackendSessionId, backendSessionId, lifecycle),
      processState,
      lifecycle,
      daemonEpoch,
      lastOutputSequence,
      incarnation: isPreBootLocal ? null : sess.incarnation ?? null,
      attachTuple: sess.attachTuple,
      agentType: migratedAgentType,
      agentSessionId,
      providerSession: restoredProviderSession,
      ...(normalizePaneExecutionMode(sess.executionMode)
        ? { executionMode: normalizePaneExecutionMode(sess.executionMode) }
        : {}),
      ...(isPairedSession && sess.ownerSessionId ? { ownerSessionId: sess.ownerSessionId } : {}),
      ...(!isSshSession && !isPairedSession && persistedBackendSessionId && liveSessionMap.get(persistedBackendSessionId)?.continuity
        ? { continuity: liveSessionMap.get(persistedBackendSessionId)!.continuity }
        : sess.continuity ? { continuity: sess.continuity } : {}),
      reconnectLifecycle: isBlockedConflict ? "failed" : "idle",
      reconnectError: isBlockedConflict
        ? {
            code: "IDENTITY_CONFLICT",
            message: "Different incarnation detected for session; recovery blocked",
          }
        : null,
      backendUnavailableReason: isBlockedConflict ? "identity_conflict" : isRemoteGone ? REMOTE_SESSION_GONE_REASON : null,
      reconnectRequestId: null,
      ...(isRemoteGone
        ? {}
        : isSshSession && !persistedBackendSessionId && sess.continuity?.reason === OWNER_ENDED_REASON
        ? { lifecycle: "exited" as const, remoteConnectionState: "expired" as const }
        : isSshSession && !persistedBackendSessionId && realPublicationBackendId(sess.lastBackendSessionId)
        // The pane had this terminal; what became of it is asked before anything is said.
        ? { lifecycle: "exited" as const, recoveryState: { phase: "recovering" as const, reason: LAST_SESSION_ASKED } }
        : isSshSession && !persistedBackendSessionId
        // No id was saved, but a terminal may run whose start was not saved in time.
        ? {
            lifecycle: "exited" as const,
            remoteConnectionState: "disconnected" as const,
            recoveryState: { phase: "startFailed" as const, reason: sess.startFailure ?? TERMINAL_UNCONFIRMED },
          }
        : isSshSession || isPairedSession
        ? { remoteConnectionState: persistedBackendSessionId ? "reconnecting" : "legacyLost" }
        : isBlockedConflict
          ? { remoteConnectionState: "disconnected" }
        : isReconnecting
          ? { remoteConnectionState: "reconnecting" }
          : {}),
    };
    const persistedIncarnation = sess.incarnation ?? null;
    const savedIntent = sess.spawnIntent;
    if (savedIntent && (!savedIntent.ready || savedIntent.cancelRequested)) {
      Object.assign(sessions[localSessionId], {
        spawnIntent: savedIntent,
        reconnectRequestId: savedIntent.requestId,
        backendSessionId: persistedBackendSessionId,
        daemonEpoch: persistedEpoch,
        incarnation: persistedIncarnation,
        lifecycle: "starting",
        reconnectLifecycle: "failed",
        reconnectError: {
          code: "SPAWN_ATTEMPT_TIMEOUT",
          message: "Couldn't confirm that the shell started. Try again.",
          details: { delivery: "ambiguous" },
        },
      });
    } else if (persistedIncarnation && !isPreBootLocal) {
      sessions[localSessionId].incarnation = persistedIncarnation;
    }
    // Completed spawns restore as ordinary durable sessions. Only unfinished or
    // cancelled requests above retain their reconciliation coordinator.
  }

  function deserializeLayout(
    persistedLayout: PersistedLayout | undefined,
    targetWorktreePath?: string | null,
  ): LayoutState {
    if (!persistedLayout) return createLayoutState();

    const tabs: WorkspaceTab[] = [];
    // Compat: where the retired Changes tab stood among the restored tabs when it was active.
    let retiredActiveTabIndex: number | null = null;
    for (const persistedTab of persistedLayout.tabs || []) {
      if (persistedTab.kind === "browser" || persistedTab.browser) {
        if (!restoreBrowser) continue;
        const browser = persistedTab.browser;
        const rawProfileId = browser?.profileId;
        // Private-profile tabs must be excluded from restore (privacy policy)
        if (isPrivateBrowserProfileId(rawProfileId)) continue;

        const url = browser?.url ?? "about:blank";
        // Stale state check: skip invalid URLs without breaking the rest of restore
        if (!isNavigableBrowserUrl(url)) continue;

        const tabExplicitWorktree = browser?.worktreePath ?? persistedTab.worktreePath ?? undefined;
        // Stale state check: skip tab if its worktree no longer exists
        if (tabExplicitWorktree && knownWorktreePaths.size > 0 && !knownWorktreePaths.has(tabExplicitWorktree)) {
          continue;
        }
        // Worktree partition: tab belongs to its worktree, not mixed into another
        if (tabExplicitWorktree && tabExplicitWorktree !== (targetWorktreePath || undefined)) {
          continue;
        }
        const tabWorktreePath = tabExplicitWorktree ?? (targetWorktreePath || undefined);

        const profileId = rawProfileId && knownProfiles.has(rawProfileId) ? rawProfileId : fallbackProfileId;

        // Backward-compatible scroll tolerance: missing/NaN/null positions default gracefully to { x: 0, y: 0 }
        const scrollPosition: BrowserScrollPosition = readScrollPosition(browser)
          ?? getBrowserScroll(browser?.browserId ?? persistedTab.sessionId ?? "", url)
          ?? { x: 0, y: 0 };

        const tab: BrowserTab = {
          id: persistedTab.id,
          kind: "browser",
          label: persistedTab.label,
          browserId: browser?.browserId ?? persistedTab.sessionId ?? `restored-browser:${persistedTab.id}`,
          url,
          title: browser?.title ?? persistedTab.label,
          canGoBack: browser?.canGoBack ?? false,
          canGoForward: browser?.canGoForward ?? false,
          zoomFactor: browser?.zoomFactor,
          loading: browser?.loading ?? false,
          pinned: Boolean(persistedTab.pinned),
          profileId,
          worktreePath: tabWorktreePath,
          worktreeLabel: browser?.worktreeLabel,
          scrollPosition,
          scrollX: scrollPosition.x,
          scrollY: scrollPosition.y,
        };
        tabs.push(tab);
        continue;
      }

      if (persistedTab.kind === "remoteBrowser") {
        const target = persistedTab.remoteBrowser;
        if (!target?.hostId || !target.browserId) continue;
        tabs.push({
          id: persistedTab.id,
          kind: "remoteBrowser",
          label: persistedTab.label,
          hostId: target.hostId,
          browserId: target.browserId,
          title: target.title,
          sessionId: "",
          pinned: Boolean(persistedTab.pinned),
        });
        continue;
      }

      if (persistedTab.kind === "mail") {
        tabs.push({ id: persistedTab.id, kind: "mail", label: persistedTab.label, sessionId: "", pinned: Boolean(persistedTab.pinned) });
        continue;
      }

      if (persistedTab.kind === "remoteDesktop" || persistedTab.remoteDesktop) {
        const hostId = persistedTab.remoteDesktop?.hostId;
        if (!hostId) continue;
        tabs.push({
          id: persistedTab.id,
          kind: "remoteDesktop",
          label: persistedTab.label,
          hostId,
          sessionId: "",
          pinned: Boolean(persistedTab.pinned),
        });
        continue;
      }

      if (persistedTab.kind === "changes" || persistedTab.changes) {
        // Compat: the Changes tab is retired. A saved one is dropped; when it was active, the
        // tab that now takes its place becomes active, as if it had been closed.
        if (persistedTab.id === persistedLayout.activeTabId) retiredActiveTabIndex = tabs.length;
        continue;
      }

      if (persistedTab.kind === "file" || persistedTab.file) {
        const file = persistedTab.file;
        if (!file?.path) continue;
        tabs.push({
          id: persistedTab.id,
          kind: "file",
          label: persistedTab.label,
          ...(typeof persistedTab.customTitle === "string" && persistedTab.customTitle.trim()
            ? { customLabel: tabName(persistedTab.customTitle.trim()) }
            : {}),
          path: file.path,
          ...(file.remote ? { remote: file.remote } : {}),
          backendSessionId: file.backendSessionId,
          line: file.line,
          col: file.col,
          workspaceId: file.workspaceId,
          previewId: file.previewId || persistedTab.id,
          pinned: Boolean(persistedTab.pinned),
        });
        continue;
      }

      const primarySessionId = persistedTab.terminal?.primarySessionId ?? persistedTab.sessionId ?? "";
      const customLabel = typeof persistedTab.customTitle === "string" ? tabName(persistedTab.customTitle.trim()) : "";
      const tab: TerminalTab = {
        id: persistedTab.id,
        kind: "terminal",
        sessionId: primarySessionId,
        label: persistedTab.label,
        pinned: Boolean(persistedTab.pinned),
        ...(customLabel ? { customLabel } : {}),
      };
      tabs.push(tab);
    }

    const layoutsByTabId: LayoutState["layoutsByTabId"] = {};

    const hasPersistedPaneTree = (persistedTab: PersistedTab): boolean =>
      Boolean(persistedTab.paneTree ?? persistedTab.contentsByLeafId ?? persistedTab.sessionIdsByLeafId);

    /**
     * Rebuilds one tab's pane tree from its persisted record, dropping browser leaves that are
     * private, non-navigable, or owned by another/stale worktree. `null` means every leaf was
     * pruned, so the tab keeps no layout at all.
     */
    function restorePaneTreeLayout(
      persistedTab: PersistedTab,
      fallbackPrimarySessionId: string,
    ): TabPaneLayout | null {
      const terminal = persistedTab.terminal;
      const legacyTabLayout = persistedLayout?.layoutsByTabId?.[persistedTab.id];
      const paneTree = terminal?.paneTree ?? persistedTab.paneTree ?? legacyTabLayout?.root;
      const primarySessionId = terminal?.primarySessionId ?? persistedTab.sessionId ?? fallbackPrimarySessionId;
      let root: PaneNode | null = paneTree ?? createLeafNode(`leaf-restored:${persistedTab.id}`);
      const persistedContents = terminal?.contentsByLeafId ?? persistedTab.contentsByLeafId;
      const persistedMapping =
        terminal?.sessionIdsByLeafId ?? persistedTab.sessionIdsByLeafId ?? legacyTabLayout?.sessionIdsByLeafId;

      if (persistedContents) {
        for (const [leafId, content] of Object.entries(persistedContents)) {
          // Compat: a leaf of the retired Changes pane is dropped and its split collapses to
          // the sibling, so the terminals beside it keep their leaf and session.
          if (content && content.kind === "changes") {
            const nextRoot = removeLeaf(root, leafId);
            if (!nextRoot) {
              root = null;
              break;
            }
            root = nextRoot;
            continue;
          }
          if (content && content.kind === "browser") {
            const rawBrowser = content.browser ?? content;
            const paneExplicitWt = rawBrowser.worktreePath;
            const paneWtPath = paneExplicitWt ?? (targetWorktreePath || undefined);
            const isStaleWt = Boolean(paneWtPath && knownWorktreePaths.size > 0 && !knownWorktreePaths.has(paneWtPath));
            const isOtherWt = Boolean(paneExplicitWt && paneExplicitWt !== (targetWorktreePath || undefined));
            if (
              !restoreBrowser ||
              isPrivateBrowserProfileId(rawBrowser.profileId) ||
              !isNavigableBrowserUrl(rawBrowser.url ?? "about:blank") ||
              isStaleWt ||
              isOtherWt
            ) {
              const nextRoot = removeLeaf(root, leafId);
              if (!nextRoot) {
                root = null;
                break;
              }
              root = nextRoot;
            }
          }
        }
        if (!root) return null;
      }

      const leafIds = collectLeafIds(root);
      const contentsByLeafId: Record<string, PaneContent> = {};
      const sessionIdsByLeafId: Record<string, string> = {};

      for (const leafId of leafIds) {
        const storedContent = persistedContents?.[leafId];
        // Retired Changes leaves were pruned from `root` above.
        const rawContent = storedContent?.kind === "changes" ? undefined : storedContent;
        if (rawContent) {
          if (rawContent.kind === "browser") {
            const rawBrowser = rawContent.browser ?? rawContent;
            const rawProfileId = rawBrowser.profileId;
            if (
              isPrivateBrowserProfileId(rawProfileId) ||
              !isNavigableBrowserUrl(rawBrowser.url ?? "about:blank")
            ) {
              continue;
            }
            const paneExplicitWt = rawBrowser.worktreePath;
            if (paneExplicitWt && paneExplicitWt !== (targetWorktreePath || undefined)) {
              continue;
            }
            const paneWtPath = paneExplicitWt ?? (targetWorktreePath || undefined);
            if (paneWtPath && knownWorktreePaths.size > 0 && !knownWorktreePaths.has(paneWtPath)) {
              continue;
            }

            const profileId = rawProfileId && knownProfiles.has(rawProfileId) ? rawProfileId : fallbackProfileId;
            const scrollPosition: BrowserScrollPosition = readScrollPosition(rawBrowser)
              ?? getBrowserScroll(rawBrowser.browserId ?? "", rawBrowser.url ?? "")
              ?? { x: 0, y: 0 };

            contentsByLeafId[leafId] = createBrowserPaneContent({
              browserId: rawBrowser.browserId || `restored-browser:${persistedTab.id}:${leafId}`,
              url: rawBrowser.url || "about:blank",
              title: rawBrowser.title ?? null,
              loading: Boolean(rawBrowser.loading),
              canGoBack: Boolean(rawBrowser.canGoBack),
              canGoForward: Boolean(rawBrowser.canGoForward),
              zoomFactor: typeof rawBrowser.zoomFactor === "number" ? rawBrowser.zoomFactor : undefined,
              profileId,
              worktreePath: paneWtPath,
              worktreeLabel: rawBrowser.worktreeLabel,
              scrollPosition,
              scrollX: scrollPosition.x,
              scrollY: scrollPosition.y,
            });
            sessionIdsByLeafId[leafId] = "";
          } else if (rawContent.kind === "dag") {
            const rawDag = rawContent.dag ?? rawContent;
            contentsByLeafId[leafId] = createDagPaneContent({
              runId: rawDag.runId ?? null,
            });
            sessionIdsByLeafId[leafId] = "";
          } else if (rawContent.kind === "file" || rawContent.kind === "remoteDesktop" || rawContent.kind === "remoteBrowser" || rawContent.kind === "mail") {
            contentsByLeafId[leafId] = rawContent;
            sessionIdsByLeafId[leafId] = "";
          } else {
            const sessId = rawContent.sessionId || persistedMapping?.[leafId] || primarySessionId;
            contentsByLeafId[leafId] = createTerminalPaneContent(sessId);
            sessionIdsByLeafId[leafId] = sessId;
          }
        } else {
          const sessId = persistedMapping?.[leafId] || primarySessionId;
          contentsByLeafId[leafId] = createTerminalPaneContent(sessId);
          sessionIdsByLeafId[leafId] = sessId;
        }
      }

      const requestedActiveLeafId =
        terminal?.activeLeafId ?? persistedTab.activeLeafId ?? legacyTabLayout?.activeLeafId ?? null;
      const requestedExpandedLeafId =
        terminal?.expandedLeafId ?? persistedTab.expandedLeafId ?? legacyTabLayout?.expandedLeafId ?? null;
      return {
        root,
        activeLeafId: requestedActiveLeafId && leafIds.includes(requestedActiveLeafId) ? requestedActiveLeafId : leafIds[0] ?? null,
        expandedLeafId:
          requestedExpandedLeafId && leafIds.includes(requestedExpandedLeafId) ? requestedExpandedLeafId : null,
        sessionIdsByLeafId,
        contentsByLeafId,
      };
    }

    for (const persistedTab of persistedLayout.tabs || []) {
      if (persistedTab.kind === "browser" || persistedTab.browser) {
        if (!restoreBrowser) continue;
        const browser = persistedTab.browser;
        const rawProfileId = browser?.profileId;
        if (isPrivateBrowserProfileId(rawProfileId)) continue;
        const url = browser?.url ?? "about:blank";
        if (!isNavigableBrowserUrl(url)) continue;

        const tabExplicitWorktree = browser?.worktreePath ?? persistedTab.worktreePath ?? undefined;
        if (tabExplicitWorktree && knownWorktreePaths.size > 0 && !knownWorktreePaths.has(tabExplicitWorktree)) continue;
        if (tabExplicitWorktree && tabExplicitWorktree !== (targetWorktreePath || undefined)) continue;
        const tabWorktreePath = tabExplicitWorktree ?? (targetWorktreePath || undefined);

        const profileId = rawProfileId && knownProfiles.has(rawProfileId) ? rawProfileId : fallbackProfileId;
        const leafId = `leaf-browser:${persistedTab.id}`;
        const scrollPosition: BrowserScrollPosition = readScrollPosition(browser)
          ?? getBrowserScroll(browser?.browserId ?? persistedTab.sessionId ?? "", url)
          ?? { x: 0, y: 0 };

        const browserState: BrowserPaneState = {
          browserId: browser?.browserId ?? persistedTab.sessionId ?? `restored-browser:${persistedTab.id}`,
          url,
          title: browser?.title ?? persistedTab.label,
          canGoBack: browser?.canGoBack ?? false,
          canGoForward: browser?.canGoForward ?? false,
          zoomFactor: browser?.zoomFactor,
          loading: browser?.loading ?? false,
          profileId,
          worktreePath: tabWorktreePath,
          worktreeLabel: browser?.worktreeLabel,
          scrollPosition,
          scrollX: scrollPosition.x,
          scrollY: scrollPosition.y,
        };
        const mixedPaneLayout = hasPersistedPaneTree(persistedTab) ? restorePaneTreeLayout(persistedTab, "") : null;
        layoutsByTabId[persistedTab.id] = mixedPaneLayout ?? {
          root: createLeafNode(leafId),
          activeLeafId: leafId,
          expandedLeafId: null,
          sessionIdsByLeafId: { [leafId]: "" },
          contentsByLeafId: { [leafId]: createBrowserPaneContent(browserState) },
        };
        continue;
      }

      if (persistedTab.kind === "remoteBrowser") {
        const target = persistedTab.remoteBrowser;
        if (!target?.hostId || !target.browserId) continue;
        const leafId = `leaf-remote-browser:${persistedTab.id}`;
        layoutsByTabId[persistedTab.id] =
          (hasPersistedPaneTree(persistedTab) ? restorePaneTreeLayout(persistedTab, "") : null) ?? {
            root: createLeafNode(leafId),
            activeLeafId: leafId,
            expandedLeafId: null,
            sessionIdsByLeafId: { [leafId]: "" },
            contentsByLeafId: { [leafId]: createRemoteBrowserPaneContent(target.hostId, target.browserId, target.title) },
          };
        continue;
      }

      if (persistedTab.kind === "mail") {
        const leafId = `leaf-mail:${persistedTab.id}`;
        layoutsByTabId[persistedTab.id] =
          (hasPersistedPaneTree(persistedTab) ? restorePaneTreeLayout(persistedTab, "") : null) ?? {
            root: createLeafNode(leafId),
            activeLeafId: leafId,
            expandedLeafId: null,
            sessionIdsByLeafId: { [leafId]: "" },
            contentsByLeafId: { [leafId]: createMailPaneContent() },
          };
        continue;
      }

      if (persistedTab.kind === "remoteDesktop" || persistedTab.remoteDesktop) {
        const hostId = persistedTab.remoteDesktop?.hostId;
        if (!hostId) continue;
        const leafId = `leaf-remote-desktop:${persistedTab.id}`;
        layoutsByTabId[persistedTab.id] =
          (hasPersistedPaneTree(persistedTab) ? restorePaneTreeLayout(persistedTab, "") : null) ?? {
            root: createLeafNode(leafId),
            activeLeafId: leafId,
            expandedLeafId: null,
            sessionIdsByLeafId: { [leafId]: "" },
            contentsByLeafId: { [leafId]: createRemoteDesktopPaneContent(hostId) },
          };
        continue;
      }

      if (persistedTab.kind === "changes" || persistedTab.changes) {
        // Compat: the retired Changes tab was dropped above, so it keeps no layout.
        continue;
      }

      if (persistedTab.kind === "file" || persistedTab.file) {
        const file = persistedTab.file;
        if (!file?.path) continue;
        const leafId = `leaf-file:${persistedTab.id}`;
        layoutsByTabId[persistedTab.id] =
          (hasPersistedPaneTree(persistedTab) ? restorePaneTreeLayout(persistedTab, "") : null) ?? {
            root: createLeafNode(leafId),
            activeLeafId: leafId,
            expandedLeafId: null,
            sessionIdsByLeafId: { [leafId]: "" },
            contentsByLeafId: {
              [leafId]: {
                kind: "file",
                path: file.path,
                ...(file.remote ? { remote: file.remote } : {}),
                ...(typeof persistedTab.customTitle === "string" && persistedTab.customTitle.trim()
                  ? { customLabel: tabName(persistedTab.customTitle.trim()) }
                  : {}),
                backendSessionId: file.backendSessionId,
                line: file.line,
                col: file.col,
                workspaceId: file.workspaceId,
                previewId: file.previewId || persistedTab.id,
              },
            },
          };
        continue;
      }

      const layouts = restorePaneTreeLayout(persistedTab, "");
      if (layouts) layoutsByTabId[persistedTab.id] = layouts;
    }

    const tabGroups: Record<string, TabGroup> | undefined = persistedLayout.tabGroups?.length
      ? Object.fromEntries(
          persistedLayout.tabGroups.map((group) => [
            group.id,
            { id: group.id, tabIds: [...group.tabIds], activeTabId: group.activeTabId },
          ]),
        )
      : undefined;

    const retiredActiveTabId =
      retiredActiveTabIndex === null ? null : tabs[Math.min(retiredActiveTabIndex, tabs.length - 1)]?.id ?? null;
    return normalizeLayout({
      tabs,
      primaryTabId: persistedLayout.primaryTabId || (tabs[0]?.id ?? null),
      secondaryTabId: persistedLayout.secondaryTabId || null,
      activeTabId: retiredActiveTabId ?? (persistedLayout.activeTabId || (tabs[0]?.id ?? null)),
      split: (persistedLayout.splitMode as LayoutState["split"]) || "none",
      nestedSplit: null,
      layoutsByTabId,
      tabGroups,
      tabGroupLayout: persistedLayout.tabGroupLayout ?? null,
      focusedGroupId: persistedLayout.focusedGroupId ?? null,
    });
  }

  const pruneLayoutMissingSessions = (layout: LayoutState): LayoutState =>
    layout.tabs.reduce(
      (next, tab) => pruneTabWithoutSessions(next, tab, (sessionId) => Boolean(sessions[sessionId])),
      layout,
    );

  const activeLayout = pruneLayoutMissingSessions(deserializeLayout(ws.layout, ws.activeWorktreePath));
  const worktreeLayouts: Record<string, LayoutState> = {};
  if (ws.worktreeLayouts) {
    for (const [wtPath, persistedWtLayout] of Object.entries(ws.worktreeLayouts)) {
      if (persistedWtLayout) {
        if (knownWorktreePaths.size > 0 && !knownWorktreePaths.has(wtPath)) {
          // Stale worktree: skip layout belonging to deleted worktree
          continue;
        }
        worktreeLayouts[wtPath] = pruneLayoutMissingSessions(deserializeLayout(persistedWtLayout, wtPath));
      }
    }
  }

  const allLayouts = [activeLayout, ...Object.values(worktreeLayouts)];
  const referencedSessionIds = new Set<string>();
  for (const layout of allLayouts) {
    for (const tab of layout.tabs) {
      const tabLayout = layout.layoutsByTabId[tab.id];
      // A terminal pane inside a browser/file tab is a real restored PTY and must be
      // referenced, or restore would drop the session the mixed split just rebuilt.
      if (isTerminalTab(tab) && tab.sessionId) referencedSessionIds.add(tab.sessionId);
      for (const sessionId of Object.values(tabLayout?.sessionIdsByLeafId ?? {})) {
        if (sessionId) referencedSessionIds.add(sessionId);
      }
      if (tabLayout?.contentsByLeafId) {
        for (const content of Object.values(tabLayout.contentsByLeafId)) {
          if (content && content.kind === "terminal" && content.sessionId) {
            referencedSessionIds.add(content.sessionId);
          }
        }
      }
    }
  }

  const referencedSessions = Object.fromEntries(
    Object.entries(sessions).filter(([sessionId, session]) => referencedSessionIds.has(sessionId) || localSplitIntent(session)),
  );

  const restoredActivity: Record<string, TerminalActivity> = {};
  if (ws.activityBySessionId) {
    for (const [sessionId, activity] of Object.entries(ws.activityBySessionId)) {
      if (activity && referencedSessionIds.has(sessionId)) {
        const session = sessions[sessionId];
        const isSessionLive = Boolean(session && session.backendSessionId !== null && session.lifecycle !== "exited");
        // If the session died or has exited across restart, any in-flight working claim is stale and settles to done.
        // If the session survived in the daemon and is still running, preserve its working state so
        // that running indicators (e.g. sidebar running count, tab spinner) reflect reality.
        const isStaleRunClaim = activity.state === "working" && !isSessionLive;
        restoredActivity[sessionId] = {
          state: isStaleRunClaim ? "done" : activity.state,
          title: activity.title || "",
          isAgent: Boolean(activity.isAgent),
          ...(activity.agentType ? { agentType: migrateLegacyAgentType(activity.agentType) ?? activity.agentType } : {}),
          ...(activity.source ? { source: activity.source } : {}),
          ...(activity.agentSource ? { agentSource: activity.agentSource } : {}),
          seen: true,
        };
      }
    }
  }

  return {
    workspaceId,
    worktrees,
    activeWorktreePath: ws.activeWorktreePath || (worktrees[0]?.path ?? null),
    sessions: referencedSessions,
    layout: activeLayout,
    worktreeLayouts,
    activityBySessionId: restoredActivity,
  };
}
