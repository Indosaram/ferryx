// Dedicated Browser-session Worktree Chat panel (Aside-style).
//
// Replaces the ad-hoc supervisor text box with Ferryx's real Worktree Chat (`LocalChatPane` /
// `DesktopChatPane`) backed by a dedicated app-managed workspace (`ferryx-browser`), isolated
// from the user's coding Projects sidebar. Reuses running browser-workspace sessions across
// panel closes/reopens, supports launching new agent chats, toggling into the session's live
// terminal, injecting active page context, and stopping agent browser control.

import { isTauri } from "@tauri-apps/api/core";
import {
  CircleAlert,
  Globe,
  LoaderCircle,
  MessageSquare,
  Plus,
  RefreshCw,
  Square,
  X,
} from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import {
  DEFAULT_AGENT_COMMANDS,
  detectionTargets,
  getLaunchableAgents,
  loadAgentSettings,
  mergeDetections,
  splitAgentArgs,
  type AgentSettings,
  type ResolvedAgent,
} from "../../../lib/agentsSettings";
import {
  attachableAgentOptions,
  buildPageAgentInstruction,
  collectPageContexts,
  type PageContextReader,
} from "../../../lib/browserAgentAttach";
import { attachBrowserAgentController, getBrowserPageContext } from "../../../lib/browserAgent";
import { openSettingsSection } from "../../../lib/browserExtensions";
import { routeContextualLink } from "../../../lib/linkRouting";
import {
  desktopChatTargetFor,
  newDesktopChatRequestId,
  type DesktopChatIdentity,
} from "../../../lib/desktopChat";
import { desktopChatIdentity, desktopChatIpcTransport } from "../../../lib/desktopChatIpc";
import { isPrivateBrowserProfileId } from "../../../lib/browserSettings";
import { isLaunchableChatAgent } from "../../../lib/chatLaunchTypes";
import { NativeTerminalVisibilityProvider } from "../../../lib/nativeTerminalVisibility";
import { isMacHost, isWindowsHost } from "../../../lib/platform";
import { BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY } from "../../../lib/storageKeys";
import {
  BROWSER_SESSION_WORKSPACE_ID,
  detectAgents,
  ensureBrowserWorkspace,
  listTerminalSessions,
  spawnTerminalDetailed,
  type BrowserWorkspaceInfo,
  type SpawnTerminalResult,
  type TerminalSessionSummary,
} from "../../../lib/tauri";
import type { TerminalSession } from "../../../lib/types";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { referenceDrafts } from "../../../remote/chat/referenceDraft";
import type { BrowserStoreTab } from "../../../state/browserStore";
import { ErrorNote } from "../../ui/ErrorNote";
const LocalChatPane = lazy(() =>
  import("../../LocalChatPane").then((m) => ({ default: m.LocalChatPane })),
);
import { TerminalPane } from "../../TerminalPane";
import type { RenderChatPaneArgs } from "../../TerminalSplitView";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { displayHost } from "./mahoBrowserTabActions";
import "./surfaces/agent.css";

type BrowserChatAgentOption = {
  id: string;
  label: string;
  command: string;
  args: string[];
};

function defaultFallbackAgents(defaultAgentId: string | null): BrowserChatAgentOption[] {
  const settings: AgentSettings = (() => {
    try {
      return loadAgentSettings();
    } catch {
      return { version: 1, defaultAgentId: null, overrides: {}, custom: [] };
    }
  })();
  return attachableAgentOptions(defaultAgentId ?? settings.defaultAgentId)
    .filter((option) => isLaunchableChatAgent(option.id))
    .map((option) => {
      const override = settings.overrides?.[option.id];
      const fallbackCmd =
        DEFAULT_AGENT_COMMANDS[option.id as keyof typeof DEFAULT_AGENT_COMMANDS] ?? option.id;
      const command = override?.command?.trim() || fallbackCmd;
      const args = splitAgentArgs(override?.args ?? "");
      return { id: option.id, label: option.label, command, args };
    });
}

function launchableOptionsFromResolved(
  resolved: readonly ResolvedAgent[],
  defaultAgentId: string | null,
): BrowserChatAgentOption[] {
  const launchable = getLaunchableAgents([...resolved]).filter((agent) =>
    isLaunchableChatAgent(agent.name),
  );
  const sorted = [...launchable].sort((a, b) => {
    if (defaultAgentId && a.name === defaultAgentId) return -1;
    if (defaultAgentId && b.name === defaultAgentId) return 1;
    return 0;
  });
  return sorted.map((agent) => ({
    id: agent.name,
    label:
      attachableAgentOptions(null).find((opt) => opt.id === agent.name)?.label ?? agent.name,
    command: agent.command,
    args: splitAgentArgs(agent.args),
  }));
}

function normalizeDirPath(path: string | null | undefined): string {
  let normalized = (path ?? "").trim().replace(/\\/g, "/");
  if (normalized.startsWith("//?/UNC/")) {
    normalized = `//${normalized.slice("//?/UNC/".length)}`;
  } else if (normalized.startsWith("//?/")) {
    normalized = normalized.slice("//?/".length);
  }
  normalized = normalized.replace(/\/+$/, "");
  if (isWindowsHost() || isMacHost()) {
    normalized = normalized.toLowerCase();
  }
  return normalized;
}

const MAX_PERSISTED_SESSION_AGENT_TYPES = 64;

/** In-memory fallback for environments where localStorage is unavailable. */
const knownSessionAgentTypes = new Map<string, string>();

let cachedPersistedSessionAgentsRaw: string | null | undefined = undefined;
let cachedPersistedSessionAgentsMap: Map<string, string> | null = null;
let sessionAgentsStorageListenerAttached = false;

function attachSessionAgentsStorageListenerOnce(): void {
  if (sessionAgentsStorageListenerAttached || typeof window === "undefined") return;
  sessionAgentsStorageListenerAttached = true;
  window.addEventListener("storage", (event: StorageEvent) => {
    if (event.key !== null && event.key !== BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY) return;
    cachedPersistedSessionAgentsRaw = undefined;
    cachedPersistedSessionAgentsMap = null;
  });
}

function readPersistedSessionAgentTypesMap(): Map<string, string> | null {
  if (typeof window === "undefined" || !window.localStorage) return null;
  attachSessionAgentsStorageListenerOnce();
  try {
    const raw = window.localStorage.getItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY);
    if (cachedPersistedSessionAgentsMap !== null && raw === cachedPersistedSessionAgentsRaw) {
      return cachedPersistedSessionAgentsMap;
    }
    const next = new Map<string, string>();
    if (raw) {
      const parsed: unknown = JSON.parse(raw);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
          if (typeof value === "string" && value.trim()) {
            next.set(key, value);
          }
        }
      }
    }
    cachedPersistedSessionAgentsRaw = raw;
    cachedPersistedSessionAgentsMap = next;
    return next;
  } catch {
    return null;
  }
}

function writePersistedSessionAgentTypesMap(map: Map<string, string>): void {
  if (typeof window === "undefined" || !window.localStorage) return;
  try {
    while (map.size > MAX_PERSISTED_SESSION_AGENT_TYPES) {
      const oldest = map.keys().next().value;
      if (oldest === undefined) break;
      map.delete(oldest);
    }
    const out: Record<string, string> = {};
    for (const [key, value] of map.entries()) {
      out[key] = value;
    }
    const serialized = JSON.stringify(out);
    window.localStorage.setItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY, serialized);
    cachedPersistedSessionAgentsRaw = serialized;
    cachedPersistedSessionAgentsMap = map;
  } catch {
    // Ignore quota or disabled storage errors.
  }
}

export function getKnownSessionAgentType(
  sessionId: string,
  persisted?: Map<string, string> | null,
): string | undefined {
  const map = persisted !== undefined ? persisted : readPersistedSessionAgentTypesMap();
  return map?.get(sessionId) ?? knownSessionAgentTypes.get(sessionId);
}

export function recordKnownSessionAgentType(sessionId: string, agentType: string): void {
  knownSessionAgentTypes.set(sessionId, agentType);
  const persisted = readPersistedSessionAgentTypesMap();
  if (persisted !== null) {
    persisted.delete(sessionId);
    persisted.set(sessionId, agentType);
    writePersistedSessionAgentTypesMap(persisted);
  }
}

type BootResult = {
  workspace: BrowserWorkspaceInfo;
  sessions: TerminalSession[];
  noInstalledAgents: boolean;
  agentOptions: BrowserChatAgentOption[] | null;
};

const DETECT_AGENTS_TTL_MS = 60_000;
let cachedDefaultDetections: {
  at: number;
  settingsKey: string;
  options: BrowserChatAgentOption[];
  zeroAgents: boolean;
} | null = null;

/** @internal Test helper to reset cached agent detections between test runs. */
export function __resetBrowserChatAgentCacheForTests(): void {
  cachedDefaultDetections = null;
}

/** Deduplicates concurrent initial boots (React StrictMode double-mount, rapid open/close/open). */
const inFlightBoots = new WeakMap<object, Promise<BootResult>>();

function summaryToTerminalSession(
  summary: TerminalSessionSummary,
  workspace: BrowserWorkspaceInfo,
  persistedAgentTypes?: Map<string, string> | null,
): TerminalSession {
  return {
    id: `browser-chat:${summary.sessionId}`,
    cwd: summary.worktreePath || workspace.cwd,
    workspaceId: workspace.workspaceId,
    worktree: null,
    backendSessionId: summary.sessionId,
    lifecycle: summary.running === false ? "exited" : "working",
    daemonEpoch: summary.daemonEpoch ?? summary.targetEpoch ?? undefined,
    agentType: getKnownSessionAgentType(summary.sessionId, persistedAgentTypes),
  };
}

function spawnResultToTerminalSession(
  result: SpawnTerminalResult,
  workspace: BrowserWorkspaceInfo,
  agentType: string,
): TerminalSession {
  recordKnownSessionAgentType(result.sessionId, agentType);
  return {
    id: `browser-chat:${result.sessionId}`,
    cwd: result.session?.cwd || workspace.cwd,
    workspaceId: workspace.workspaceId,
    worktree: null,
    backendSessionId: result.sessionId,
    lifecycle: "working",
    daemonEpoch: result.daemonEpoch,
    agentType,
  };
}

export type MahoBrowserChatPanelProps = {
  tab: BrowserStoreTab | null;
  activity: BrowserAgentActivity;
  tabs?: readonly BrowserStoreTab[];
  visible?: boolean;
  pendingPrompt?: {
    id: number;
    text: string;
    mentions?: string[];
    source?: "command-bar" | "lasso" | "routine";
    includePageContext?: boolean;
  } | null;
  onPendingPromptHandled?: () => void;
  prefill?: { id: number; text: string; source?: "selection" | "lasso" | "routine" } | null;
  onPrefillHandled?: () => void;
  onClose: () => void;
  defaultAgentId?: string | null;
  detectInstalledAgents?: typeof detectAgents;
  ensureWorkspace?: () => Promise<BrowserWorkspaceInfo>;
  listSessions?: () => Promise<TerminalSessionSummary[]>;
  spawnSession?: typeof spawnTerminalDetailed;
  readContext?: PageContextReader;
  resolveIdentity?: () => Promise<DesktopChatIdentity>;
  submitChatMessage?: (
    session: TerminalSession,
    identity: DesktopChatIdentity,
    text: string,
    signal?: AbortSignal,
  ) => Promise<void>;
  renderChatPane?: (args: RenderChatPaneArgs & { headerActions?: ReactNode }) => ReactNode;
};

async function defaultSubmitChatMessage(
  session: TerminalSession,
  identity: DesktopChatIdentity,
  text: string,
  signal?: AbortSignal,
): Promise<void> {
  const target = desktopChatTargetFor(session, identity);
  if (!target) {
    throw new Error("Browser chat session is not ready yet.");
  }
  const controller = signal ? null : new AbortController();
  const result = await desktopChatIpcTransport(
    {
      kind: "submit",
      requestId: newDesktopChatRequestId(),
      target,
      registryId: session.agentType ?? null,
      params: {
        text,
        attachmentIds: [],
        origin: "chat",
      },
    },
    signal ?? controller!.signal,
  );
  if (!result.ok) {
    throw new Error(result.message || result.code);
  }
}

export function MahoBrowserChatPanel({
  tab,
  activity,
  tabs = [],
  visible = true,
  pendingPrompt = null,
  onPendingPromptHandled,
  prefill = null,
  onPrefillHandled,
  onClose,
  defaultAgentId: defaultAgentIdProp,
  detectInstalledAgents: detectInstalledAgentsProp,
  ensureWorkspace = ensureBrowserWorkspace,
  listSessions = listTerminalSessions,
  spawnSession = spawnTerminalDetailed,
  readContext = getBrowserPageContext,
  resolveIdentity = desktopChatIdentity,
  submitChatMessage = defaultSubmitChatMessage,
  renderChatPane,
}: MahoBrowserChatPanelProps) {
  const resolvedDefaultAgentId = useMemo(() => {
    if (defaultAgentIdProp !== undefined) return defaultAgentIdProp;
    try {
      return loadAgentSettings().defaultAgentId;
    } catch {
      return null;
    }
  }, [defaultAgentIdProp]);

  const [agentOptions, setAgentOptions] = useState<BrowserChatAgentOption[]>(() =>
    defaultFallbackAgents(resolvedDefaultAgentId),
  );
  const [selectedAgentId, setSelectedAgentId] = useState<string>(
    () => defaultFallbackAgents(resolvedDefaultAgentId)[0]?.id ?? "claude",
  );
  const [workspace, setWorkspace] = useState<BrowserWorkspaceInfo | null>(null);
  const [sessions, setSessions] = useState<TerminalSession[]>([]);
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null);
  const [viewMode, setViewMode] = useState<"chat" | "terminal">("chat");
  const [booting, setBooting] = useState(true);
  const [noInstalledAgents, setNoInstalledAgents] = useState(false);
  const [spawning, setSpawning] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [contextBusy, setContextBusy] = useState(false);
  const [bootAttempt, setBootAttempt] = useState(0);

  const handledPendingIdRef = useRef<number | null>(null);
  const handledPrefillIdRef = useRef<number | null>(null);
  const callbacksRef = useRef({
    onPendingPromptHandled,
    onPrefillHandled,
    readContext,
    resolveIdentity,
    submitChatMessage,
    tab,
    tabs,
  });
  callbacksRef.current = {
    onPendingPromptHandled,
    onPrefillHandled,
    readContext,
    resolveIdentity,
    submitChatMessage,
    tab,
    tabs,
  };
  const activeSession = useMemo(
    () => sessions.find((s) => s.id === activeSessionId) ?? sessions[0] ?? null,
    [activeSessionId, sessions],
  );
  const sessionMap = useMemo<Record<string, TerminalSession>>(
    () => Object.fromEntries(sessions.map((s) => [s.id, s])),
    [sessions],
  );

  const isControlled = Boolean(tab && activity.controlledBrowserIds.includes(tab.browserId));
  const activeHost = tab ? displayHost(tab.url) : null;

  const launchNewSession = useCallback(
    async (
      targetWorkspace: BrowserWorkspaceInfo,
      agentOption: BrowserChatAgentOption,
    ): Promise<TerminalSession> => {
      const result = await spawnSession({
        workspaceId: targetWorkspace.workspaceId,
        worktree: null,
        cwd: targetWorkspace.cwd,
        cols: 120,
        rows: 36,
        startup: {
          kind: "agentLaunch",
          command: agentOption.command,
          args: agentOption.args,
        },
      });
      return spawnResultToTerminalSession(result, targetWorkspace, agentOption.id);
    },
    [spawnSession],
  );

  // Boot the dedicated `app.ferryx-browser` workspace, detect installed chat agents, reuse any
  // live browser-workspace session, or launch the first one cleanly.
  useEffect(() => {
    let cancelled = false;
    setBooting(true);
    setError(null);

    const runBoot = async (): Promise<BootResult> => {
      const shouldDetect = detectInstalledAgentsProp !== undefined || isTauri();
      const useCache = detectInstalledAgentsProp === undefined && bootAttempt === 0;
      const detectPromise = (async (): Promise<{
        options: BrowserChatAgentOption[];
        resolvedAgentOptions: BrowserChatAgentOption[] | null;
        zeroAgents: boolean;
      }> => {
        const fallback = defaultFallbackAgents(resolvedDefaultAgentId);
        if (!shouldDetect) {
          return { options: fallback, resolvedAgentOptions: null, zeroAgents: false };
        }
        try {
          const settings = loadAgentSettings();
          const targets = detectionTargets(settings);
          const settingsKey = `${resolvedDefaultAgentId ?? settings.defaultAgentId ?? ""}|${targets.join(",")}`;
          if (
            useCache
            && cachedDefaultDetections
            && cachedDefaultDetections.settingsKey === settingsKey
            && Date.now() - cachedDefaultDetections.at < DETECT_AGENTS_TTL_MS
          ) {
            return {
              options: cachedDefaultDetections.options,
              resolvedAgentOptions: cachedDefaultDetections.options,
              zeroAgents: cachedDefaultDetections.zeroAgents,
            };
          }
          const detections = await (detectInstalledAgentsProp ?? detectAgents)(targets);
          const resolved = mergeDetections(settings, detections);
          const launchableOptions = launchableOptionsFromResolved(
            resolved,
            resolvedDefaultAgentId ?? settings.defaultAgentId,
          );
          const zeroAgents = launchableOptions.length === 0;
          const options = zeroAgents ? [] : launchableOptions;
          if (detectInstalledAgentsProp === undefined) {
            cachedDefaultDetections = { at: Date.now(), settingsKey, options, zeroAgents };
          }
          return { options, resolvedAgentOptions: options, zeroAgents };
        } catch {
          // Keep fallback options when detection is unavailable.
          return { options: fallback, resolvedAgentOptions: null, zeroAgents: false };
        }
      })();

      // Launch all three independent boot IPCs concurrently instead of serially.
      const [detected, ws, listed] = await Promise.all([
        detectPromise,
        ensureWorkspace(),
        listSessions(),
      ]);
      const { options: detectedOptions, resolvedAgentOptions, zeroAgents: detectedZeroAgents } = detected;

      const targetCwd = normalizeDirPath(ws.cwd);
      const existing = listed.filter(
        (item) =>
          item.running !== false &&
          targetCwd.length > 0 &&
          normalizeDirPath(item.worktreePath) === targetCwd,
      );

      if (existing.length > 0) {
        const persistedAgentTypes = readPersistedSessionAgentTypesMap();
        return {
          workspace: ws,
          sessions: existing.map((summary) => summaryToTerminalSession(summary, ws, persistedAgentTypes)),
          noInstalledAgents: detectedZeroAgents,
          agentOptions: resolvedAgentOptions,
        };
      }

      if (detectedZeroAgents) {
        return {
          workspace: ws,
          sessions: [],
          noInstalledAgents: true,
          agentOptions: resolvedAgentOptions,
        };
      }

      const defaultOption = detectedOptions[0] ?? {
        id: "claude",
        label: "Claude Code",
        command: "claude",
        args: [],
      };
      const spawned = await launchNewSession(ws, defaultOption);
      return {
        workspace: ws,
        sessions: [spawned],
        noInstalledAgents: false,
        agentOptions: resolvedAgentOptions,
      };
    };

    let shared = inFlightBoots.get(ensureWorkspace);
    if (!shared) {
      shared = runBoot().finally(() => {
        if (inFlightBoots.get(ensureWorkspace) === shared) {
          inFlightBoots.delete(ensureWorkspace);
        }
      });
      inFlightBoots.set(ensureWorkspace, shared);
    }

    void shared.then(
      (result) => {
        if (cancelled) return;
        if (result.agentOptions !== null) {
          const nextOptions = result.agentOptions;
          setAgentOptions(nextOptions);
          if (nextOptions.length > 0) {
            setSelectedAgentId((prev) =>
              nextOptions.some((opt) => opt.id === prev)
                ? prev
                : (nextOptions[0]?.id ?? "claude"),
            );
          }
        }
        setWorkspace(result.workspace);
        setSessions(result.sessions);
        setNoInstalledAgents(result.noInstalledAgents);
        setActiveSessionId(result.sessions[result.sessions.length - 1]?.id ?? null);
        setBooting(false);
      },
      (reason: unknown) => {
        if (cancelled) return;
        setError(plainError(reason, "Couldn't start browser workspace chat."));
        setBooting(false);
      },
    );

    return () => {
      cancelled = true;
    };
  }, [bootAttempt, detectInstalledAgentsProp, ensureWorkspace, launchNewSession, listSessions, resolvedDefaultAgentId]);

  const handleNewChat = useCallback(async () => {
    if (spawning) return;
    setSpawning(true);
    setError(null);
    try {
      const ws = workspace ?? (await ensureWorkspace());
      setWorkspace(ws);
      const option =
        agentOptions.find((candidate) => candidate.id === selectedAgentId) ??
        agentOptions[0] ?? {
          id: "claude",
          label: "Claude Code",
          command: "claude",
          args: [],
        };
      const next = await launchNewSession(ws, option);
      setSessions((current) => [...current, next]);
      setActiveSessionId(next.id);
      setViewMode("chat");
    } catch (reason: unknown) {
      setError(plainError(reason, "Couldn't start a new browser chat."));
    } finally {
      setSpawning(false);
    }
  }, [agentOptions, ensureWorkspace, launchNewSession, selectedAgentId, spawning, workspace]);

  // Seed composer draft when "Ask agent about selection" opens the panel with a prefill.
  useEffect(() => {
    if (!prefill || handledPrefillIdRef.current === prefill.id) return;
    if (!activeSession || activeSession.backendSessionId === null) return;
    let cancelled = false;
    setViewMode("chat");
    void callbacksRef.current
      .resolveIdentity()
      .then((identity) => {
        if (cancelled) return;
        const target = desktopChatTargetFor(activeSession, identity);
        if (target) {
          referenceDrafts.set(target, prefill.text);
        }
        handledPrefillIdRef.current = prefill.id;
        callbacksRef.current.onPrefillHandled?.();
      })
      .catch(() => {
        if (cancelled) return;
        handledPrefillIdRef.current = prefill.id;
        callbacksRef.current.onPrefillHandled?.();
      });
    return () => {
      cancelled = true;
    };
  }, [activeSession, prefill]);

  // Submit a pending prompt from Command Bar ("Ask agent on this page") directly into the real
  // Worktree Chat session, enriched with active & mentioned page context.
  useEffect(() => {
    if (!pendingPrompt || handledPendingIdRef.current === pendingPrompt.id) return;
    if (!activeSession || activeSession.backendSessionId === null) return;
    const controller = new AbortController();
    setViewMode("chat");

    const deliver = async () => {
      const { tab: currentTab, tabs: currentTabs, readContext: readCtx, resolveIdentity: resolveId, submitChatMessage: submitMsg } =
        callbacksRef.current;
      const mentionedTabs = (pendingPrompt.mentions ?? [])
        .map((id) => currentTabs.find((candidate) => candidate.browserId === id))
        .filter((candidate): candidate is BrowserStoreTab => Boolean(candidate));
      const contexts = pendingPrompt.includePageContext === false && mentionedTabs.length === 0
        ? { active: null, mentions: [] }
        : await collectPageContexts(
            currentTab,
            mentionedTabs,
            { includeActive: pendingPrompt.includePageContext !== false },
            readCtx,
          );
      if (controller.signal.aborted) return;
      const instructionTab = pendingPrompt.includePageContext === false ? null : currentTab;
      const instruction = buildPageAgentInstruction(instructionTab, pendingPrompt.text, contexts);
      const isCurrentTabPrivate = Boolean(
        currentTab && (currentTab.private || isPrivateBrowserProfileId(currentTab.profileId)),
      );
      if (currentTab && !isCurrentTabPrivate && isTauri()) {
        // Best-effort browser controller pairing so the browser workspace agent can act on this tab.
        void attachBrowserAgentController(
          currentTab.browserId,
          `Browser chat (${activeSession.agentType ?? "agent"})`,
        ).catch(() => undefined);
      }
      const identity = await resolveId();
      if (controller.signal.aborted) return;
      try {
        await submitMsg(activeSession, identity, instruction, controller.signal);
      } catch (reason: unknown) {
        if (controller.signal.aborted) return;
        const target = desktopChatTargetFor(activeSession, identity);
        if (target) referenceDrafts.set(target, instruction);
        setError(plainError(reason, "Couldn't send your prompt to browser chat."));
      }
      if (!controller.signal.aborted) {
        handledPendingIdRef.current = pendingPrompt.id;
        callbacksRef.current.onPendingPromptHandled?.();
      }
    };

    void deliver().catch((reason: unknown) => {
      if (controller.signal.aborted) return;
      setError(plainError(reason, "Couldn't read the page context."));
      handledPendingIdRef.current = pendingPrompt.id;
      callbacksRef.current.onPendingPromptHandled?.();
    });

    return () => {
      controller.abort();
    };
  }, [activeSession, pendingPrompt]);

  const handleInsertPageContext = useCallback(async () => {
    if (!tab || !activeSession || activeSession.backendSessionId === null || contextBusy) return;
    setContextBusy(true);
    setError(null);
    const isTabPrivate = Boolean(tab.private || isPrivateBrowserProfileId(tab.profileId));
    try {
      const [contexts, identity] = await Promise.all([
        collectPageContexts(tab, [], { includePrivateActive: isTabPrivate }, readContext),
        resolveIdentity(),
      ]);
      const target = desktopChatTargetFor(activeSession, identity);
      if (target) {
        const snippet = buildPageAgentInstruction(tab, "", contexts).trim();
        referenceDrafts.set(target, (previous) =>
          previous.trim() ? `${previous.trimEnd()}\n\n${snippet}\n` : `${snippet}\n`,
        );
      }
      if (!isTabPrivate && isTauri()) {
        void attachBrowserAgentController(
          tab.browserId,
          `Browser chat (${activeSession.agentType ?? selectedAgentId})`,
        ).catch(() => undefined);
      }
    } catch (reason: unknown) {
      setError(plainError(reason, "Couldn't attach the page context."));
    } finally {
      setContextBusy(false);
    }
  }, [activeSession, contextBusy, readContext, resolveIdentity, selectedAgentId, tab]);

  const chatArgs: (RenderChatPaneArgs & { headerActions?: ReactNode }) | null = activeSession
    ? {
        tabId: activeSession.id,
        leafId: activeSession.id,
        session: activeSession,
        agentType: activeSession.agentType,
        activityState: null,
        active: visible && viewMode === "chat",
        visible: visible && viewMode === "chat",
        onShowTerminal: () => setViewMode("terminal"),
        title: activeHost ? `Browser · ${activeHost}` : "Browser Chat",
        workspaceLabel: "Browser",
        branchName: null,
        onOpenExternal: (url, meta) => {
          void routeContextualLink(url, {
            source: "chat",
            origin: { kind: "local" },
            shiftKey: meta?.shiftKey,
            modifierKey: meta?.modifierKey,
          }).catch(() => undefined);
        },
      }
    : null;

  return (
    <section
      className="maho-browser-chat"
      aria-label="Browser workspace chat"
      data-testid="maho-browser-chat-panel"
      data-workspace-id={workspace?.workspaceId ?? BROWSER_SESSION_WORKSPACE_ID}
      tabIndex={-1}
    >
      <header className="maho-browser-chat__header">
        <div className="maho-browser-chat__header-left">
          <MessageSquare className="maho-browser-chat__icon" aria-hidden="true" />
          {sessions.length > 1 ? (
            <select
              aria-label="Browser chat session"
              className="maho-browser-chat__select"
              value={activeSession?.id ?? ""}
              onChange={(event) => {
                setActiveSessionId(event.target.value);
                setViewMode("chat");
              }}
            >
              {sessions.map((item, idx) => (
                <option key={item.id} value={item.id}>
                  Chat {idx + 1} ({item.agentType ?? "agent"})
                </option>
              ))}
            </select>
          ) : (
            <span className="maho-browser-chat__title">Browser Chat</span>
          )}
          <select
            aria-label="Agent for new browser chat"
            className="maho-browser-chat__agent-select"
            value={selectedAgentId}
            onChange={(event) => setSelectedAgentId(event.target.value)}
            disabled={spawning || agentOptions.length === 0}
          >
            {agentOptions.map((option) => (
              <option key={option.id} value={option.id}>
                {option.label}
              </option>
            ))}
          </select>
          <button
            type="button"
            className="maho-browser-chat__icon-btn"
            aria-label="New browser chat"
            title="New browser chat"
            disabled={spawning || booting || agentOptions.length === 0}
            onClick={() => void handleNewChat()}
          >
            {spawning ? <LoaderCircle className="animate-spin" aria-hidden="true" /> : <Plus aria-hidden="true" />}
          </button>
        </div>

        <div className="maho-browser-chat__header-right">
          {tab ? (
            <button
              type="button"
              className="maho-browser-chat__context-btn"
              aria-label={`Include context from ${activeHost ?? "current page"}`}
              title={`Insert ${activeHost ?? "current page"} context into chat`}
              disabled={!activeSession || contextBusy}
              onClick={() => void handleInsertPageContext()}
            >
              <Globe aria-hidden="true" />
              <span className="truncate">{activeHost ?? "Page"}</span>
            </button>
          ) : null}
          {isControlled && tab ? (
            <button
              type="button"
              className="maho-browser-chat__stop-btn"
              aria-label="Stop agent"
              title="Stop agent control on this tab"
              onClick={() => void activity.takeOver(tab.browserId)}
            >
              <Square aria-hidden="true" />
              <span>Stop</span>
            </button>
          ) : null}
          <button
            type="button"
            className="maho-browser-chat__icon-btn"
            aria-label="Close browser chat"
            title="Close"
            onClick={onClose}
          >
            <X aria-hidden="true" />
          </button>
        </div>
      </header>

      {error ? (
        <div className="maho-browser-chat__alert" data-testid="maho-browser-chat-error">
          <CircleAlert className="size-3.5 shrink-0" aria-hidden="true" />
          <ErrorNote error={error} className="min-w-0 flex-1 text-inherit" />
          {activeSession ? (
            <button
              type="button"
              className="maho-browser-chat__retry"
              onClick={() => setError(null)}
            >
              <X className="size-3" aria-hidden="true" />
              <span>Dismiss</span>
            </button>
          ) : (
            <button
              type="button"
              className="maho-browser-chat__retry"
              onClick={() => setBootAttempt((value) => value + 1)}
            >
              <RefreshCw className="size-3" aria-hidden="true" />
              <span>Retry</span>
            </button>
          )}
        </div>
      ) : null}

      <div className="maho-browser-chat__body">
        {booting ? (
          <div className="maho-browser-chat__empty" role="status" aria-live="polite">
            <LoaderCircle className="size-4 animate-spin text-muted-foreground" aria-hidden="true" />
            <span>Starting browser workspace chat…</span>
          </div>
        ) : !activeSession || !chatArgs ? (
          noInstalledAgents ? (
            <div className="maho-browser-chat__empty" data-testid="maho-browser-chat-no-agents">
              <p className="text-xs font-medium text-foreground">No AI coding agent found</p>
              <p className="max-w-[260px] text-xs text-muted-foreground">
                Install Claude Code, Codex, or another supported CLI agent, or configure a custom agent path in Settings.
              </p>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  className="maho-browser-chat__start-btn"
                  onClick={() => openSettingsSection("agents")}
                >
                  Configure Agents
                </button>
                <button
                  type="button"
                  className="maho-browser-chat__start-btn"
                  onClick={() => setBootAttempt((value) => value + 1)}
                >
                  <RefreshCw className="size-3" aria-hidden="true" />
                  <span>Retry</span>
                </button>
              </div>
            </div>
          ) : (
            <div className="maho-browser-chat__empty">
              <p className="text-xs text-muted-foreground">No active browser chat session.</p>
              <button
                type="button"
                className="maho-browser-chat__start-btn"
                onClick={() => void handleNewChat()}
              >
                <Plus className="size-3.5" aria-hidden="true" />
                <span>Start chat</span>
              </button>
            </div>
          )
        ) : (
          <>
            <div
              className={viewMode === "terminal" ? "hidden" : "flex h-full min-h-0 flex-1 flex-col"}
              aria-hidden={viewMode === "terminal" || undefined}
            >
              {renderChatPane ? renderChatPane(chatArgs) : (
                <Suspense fallback={null}>
                  <LocalChatPane {...chatArgs} />
                </Suspense>
              )}
            </div>
            {viewMode === "terminal" ? (
              <div className="flex h-full min-h-0 flex-1 flex-col">
                <div className="flex items-center justify-between border-b border-border bg-card px-2.5 py-1 text-[11px] text-muted-foreground">
                  <span>Browser workspace terminal</span>
                  <button
                    type="button"
                    className="rounded px-2 py-0.5 text-foreground hover:bg-muted"
                    onClick={() => setViewMode("chat")}
                  >
                    Back to chat
                  </button>
                </div>
                <div className="min-h-0 flex-1">
                  <NativeTerminalVisibilityProvider visible={visible && viewMode === "terminal"}>
                    <TerminalPane
                      session={activeSession}
                      sessions={sessionMap}
                      active={visible}
                      inputActive={visible}
                    />
                  </NativeTerminalVisibilityProvider>
                </div>
              </div>
            ) : null}
          </>
        )}
      </div>
    </section>
  );
}
