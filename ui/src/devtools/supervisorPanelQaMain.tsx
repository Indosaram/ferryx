import React, { useMemo, useState } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { DesktopActivityBar } from "../components/activity/DesktopActivityBar";
import { DesktopSupervisorWorkspace } from "../components/supervisorPanel/DesktopSupervisorWorkspace";
import { SupervisorPanelShowcase } from "../components/supervisorPanel/SupervisorPanelShowcase";
import { SupervisorPanelHost } from "../components/supervisorPanel/SupervisorPanelHost";
import { EMPTY_SNAPSHOT, setSupervisorSnapshotForTest } from "../lib/supervisor";
import type { SidebarLiveSignals, SidebarModel } from "../components/sidebar/sidebarModel";
import type { ActivitySummary } from "../lib/activity";
import { laneLifecycleKey } from "../lib/sidebarPersistence";
import type { PanelActions } from "../lib/supervisorPanel/actions";
import { panelSnapshotFixture } from "../lib/supervisorPanel/fixtures";
import type { UnifiedSupervisorClient, UnifiedSupervisorView } from "../lib/unifiedSupervisor";
import { useVoiceConversation } from "../lib/useVoiceConversation";
import type { VoiceCallPort } from "../lib/voiceCall";
import { PhoneHomeView } from "../remote/home/PhoneHomeView";
import { QaOrchestrationApp } from "./orchestrationQa";
import { seededSupervisorChat } from "./supervisorChatQaSeed";
import type { PhoneDestination } from "../remote/home/usePhoneNavigation";
import { WorktreesHome } from "../remote/home/WorktreesHome";
import { RemoteSidebar } from "../remote/RemoteSidebar";
import type { RemoteSidebarSection } from "../remote/useRemoteSidebarModel";

const QA_NOW = Date.UTC(2026, 10, 2, 14, 17, 0);

const qaVoicePort: VoiceCallPort = {
  status: async () => ({
    available: true,
    reason: null,
    sttModel: "whisper-1",
    ttsModel: "tts-1",
    sttSource: "key",
    speakAvailable: false,
    speakReason: null,
    ttsVoice: "alloy",
    sampleRate: 24_000,
    channels: 1,
    maxUtteranceMs: 30_000,
    minSpeechMs: 400,
    silenceMs: 700,
  }),
  record: async () => "UklGRg==",
  stopRecording: () => undefined,
  transcribe: async () => "status",
  speak: async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 }),
  play: async () => undefined,
  stopPlayback: () => undefined,
};

const qaUnifiedView: UnifiedSupervisorView = {
  identity: { supervisorId: "sup-qa", ownerPrincipal: "owner" },
  projects: [{ projectId: "ferryx", name: "ferryx" }],
  goals: [],
  error: null,
};

const qaUnifiedClient: UnifiedSupervisorClient = {
  request: async () => ({ kind: "ok", value: { outcome: "conversational", acknowledgment: "All systems nominal." } }),
  conversation: async () => ({ kind: "ok", value: { messages: [], next: 0 } }),
  memory: async () => ({ kind: "ok", value: {} }),
  remember: async () => ({ kind: "ok", value: {} }),
  refresh: () => undefined,
};

function makeSidebarModel(
  workspaceId: string,
  projectLabel: string,
  worktrees: readonly { slug: string; label: string }[],
): SidebarModel {
  return {
    schemaVersion: 1,
    revision: 1,
    generatedAt: "2026-11-29T00:00:00.000Z",
    source: "desktop",
    collapsedGroupIds: [],
    advancedFeatures: false,
    emptyState: null,
    signals: { unreadWorktreePaths: {}, agentStateByPath: {} },
    projects: [
      {
        groupId: workspaceId,
        label: projectLabel,
        hostLabel: null,
        members: [{ workspaceId, kind: "local", machineId: null }],
        primaryWorkspaceId: workspaceId,
        status: null,
        filterLabels: [projectLabel],
        worktreesEmptyHint: null,
        worktrees: worktrees.map((w) => {
          const path = `/work/${projectLabel}/${w.slug}`;
          return {
            key: `sidebar-worktree:${workspaceId}:${path}`,
            workspaceId,
            path,
            worktreeSlug: w.slug,
            lifecycleKey: laneLifecycleKey({ workspaceId, path, worktreeSlug: w.slug }),
            lifecycle: "active",
            pinnedTabs: [],
            label: w.label,
            hostLabel: null,
            stale: false,
            listingFailure: null,
          };
        }),
      },
    ],
  };
}

function makeSignals(entries: readonly { path: string; activity: "working" | "waiting" }[]): SidebarLiveSignals {
  const activityByWorktreePath: Record<string, ActivitySummary> = {};
  for (const e of entries) {
    const working = e.activity === "working";
    const waiting = e.activity === "waiting";
    activityByWorktreePath[e.path] = {
      workingCount: working ? 1 : 0,
      waitingCount: waiting ? 1 : 0,
      doneCount: 0,
      runningCount: 1,
      hasWorking: working,
      hasWaiting: waiting,
      hasDone: false,
      hasUnread: false,
    };
  }
  return { activityByWorktreePath };
}

const qaSections: readonly RemoteSidebarSection[] = [
  {
    machineId: "this-mac",
    platform: "macos",
    label: "This Mac",
    state: "ok",
    error: null,
    model: makeSidebarModel("ws-ferryx", "ferryx", [
      { slug: "relay-fix", label: "relay-fix" },
      { slug: "main", label: "main" },
    ]),
    signals: makeSignals([{ path: "/work/ferryx/relay-fix", activity: "waiting" }]),
  },
  {
    machineId: "maho-win",
    platform: "windows",
    label: "maho-win",
    state: "ok",
    error: null,
    model: makeSidebarModel("ws-roblox", "roblox-game-forge", [
      { slug: "physics-fix", label: "physics-fix" },
      { slug: "win-tests", label: "win-tests" },
    ]),
    signals: makeSignals([
      { path: "/work/roblox-game-forge/physics-fix", activity: "waiting" },
      { path: "/work/roblox-game-forge/win-tests", activity: "working" },
    ]),
  },
  {
    machineId: "omarchy",
    platform: "linux",
    label: "omarchy",
    state: "ok",
    error: null,
    model: makeSidebarModel("ws-site", "site", [{ slug: "main", label: "main" }]),
    signals: makeSignals([{ path: "/work/site/main", activity: "working" }]),
  },
];

function useQaActions() {
  const [snapshot, setSnapshot] = useState(panelSnapshotFixture);
  const [lastOpened, setLastOpened] = useState<string | null>(null);
  const actions: PanelActions = useMemo(
    () => ({
      answer: async (target) => {
        setSnapshot((curr) => ({
          ...curr,
          decisions: curr.decisions.filter((d) => d.sessionRef !== target.sessionRef),
        }));
        return { ok: true };
      },
      setPaused: async (paused) => {
        setSnapshot((curr) => ({ ...curr, paused }));
        return { ok: true };
      },
      setLanePaused: async () => ({ ok: true }),
      converse: async (text) => ({
        ok: true,
        reply: { text: `Handled: ${text}`, evidence: [{ kind: "receipt", id: "qa-1" }] },
      }),
      stop: async (sessionRef) => {
        setSnapshot((curr) => ({
          ...curr,
          handling: curr.handling.filter((h) => h.sessionRef !== sessionRef),
        }));
        return { ok: true };
      },
      undo: async (actionId) => {
        setSnapshot((curr) => ({
          ...curr,
          log: curr.log.filter((l) => l.id !== actionId),
        }));
        return { ok: true };
      },
      turnOn: async () => {
        setSnapshot((curr) => ({ ...curr, setupRequired: false }));
        return { ok: true };
      },
      openSession: (ref) => setLastOpened(ref),
    }),
    [],
  );
  return { snapshot, actions, lastOpened };
}

function QaMobileApp({ initialTab, state }: { readonly initialTab: PhoneDestination; readonly state: string | null }) {
  const { snapshot: liveSnapshot, actions, lastOpened } = useQaActions();
  const snapshot =
    state === "empty" ? { ...liveSnapshot, decisions: [], handling: [], log: [], sessions: liveSnapshot.sessions.filter((s) => s.state !== "blocked") } : liveSnapshot;
  const chat = useMemo(
    () => ({ direct: { client: seededSupervisorChat(QA_NOW, { empty: state === "empty" }), holderLabel: "MacBook Pro" } }),
    [state],
  );
  const [tab, setTab] = useState<PhoneDestination>(initialTab);
  return (
    <div
      data-testid="qa-mobile-shell"
      data-last-opened={lastOpened ?? ""}
      className="remote-app-root flex h-[100dvh] w-full flex-col overflow-hidden bg-chat-screen text-chat-foreground"
    >
      <PhoneHomeView
        destination={tab}
        onSelectTab={setTab}
        panel={{
          state: { kind: "ready", snapshot },
          now: QA_NOW,
          actions,
          onRefresh: () => undefined,
          onStartSession: () => setTab("worktrees"),
          onOpenAccount: () => undefined,
          onOpenAppearance: () => undefined,
          voice: { port: qaVoicePort, view: qaUnifiedView, client: qaUnifiedClient, projectId: "ferryx" },
          chat,
        }}
        worktrees={
          <WorktreesHome onOpenAccount={() => undefined}>
            <div data-testid="remote-worktrees-inline" className="flex min-h-0 flex-1 flex-col">
              <RemoteSidebar
                sections={qaSections}
                density="touch"
                groupedTouch
                pending={null}
                view="worktrees"
                onSelect={(target) => actions.openSession(`${target.machineId}:${target.node.worktreeSlug ?? "main"}`)}
              />
            </div>
          </WorktreesHome>
        }
      />
    </div>
  );
}

function QaDesktopApp({ state }: { readonly state: string | null }) {
  const { snapshot, actions, lastOpened } = useQaActions();
  const chat = useMemo(() => ({ client: seededSupervisorChat(QA_NOW, { empty: state === "empty" }) }), [state]);
  const voiceConversation = useVoiceConversation({ port: qaVoicePort, send: () => undefined });
  const shown =
    state === "loading"
      ? null
      : state === "setup"
        ? { ...snapshot, setupRequired: true }
        : state === "paused"
          ? { ...snapshot, paused: true }
          : state === "empty"
            ? { ...snapshot, decisions: [], handling: [], log: [], sessions: snapshot.sessions.filter((s) => s.state !== "blocked") }
            : snapshot;
  return (
    <div
      data-testid="qa-desktop-shell"
      data-last-opened={lastOpened ?? ""}
      className="flex h-screen w-screen overflow-hidden bg-background text-foreground"
    >
      <DesktopActivityBar
        mode="supervisor"
        onModeChange={() => undefined}
        supervisorBadge={shown?.decisions.length || null}
        worktreesBadge={2}
        sidebarOpen={true}
        onToggleSidebar={() => undefined}
        onOpenResources={() => undefined}
        onOpenSettings={() => undefined}
        isMac={true}
      />
      <DesktopSupervisorWorkspace
        snapshot={shown}
        actions={actions}
        nowMs={QA_NOW}
        computerLabel="MacBook Pro"
        connection={{ updatedAtMs: QA_NOW - 20_000, reconnecting: state === "readonly" }}
        call={{ view: qaUnifiedView, client: qaUnifiedClient, projectId: "ferryx", port: () => qaVoicePort }}
        trafficLightClearancePx={28}
        readOnly={state === "readonly"}
        chat={chat}
        voiceConversation={voiceConversation}
      />
    </div>
  );
}

/**
 * The real SupervisorPanelHost on a standby paired to the holder (`?mode=standby&layout=sidebar`,
 * `&offline=1` for an unreachable holder), with the hub snapshot and every read stubbed.
 */
function QaStandbyApp({ layout, offline }: { readonly layout: "workspace" | "sidebar"; readonly offline: boolean }) {
  useState(() => {
    setSupervisorSnapshotForTest({
      ...EMPTY_SNAPSHOT,
      hub: {
        available: true,
        running: false,
        role: "standby",
        holderMachineId: "pro",
        holderLabel: "MacBook Pro",
        holderPaired: true,
        holderPairing: "paired",
        holderView: {
          reachedAtMs: QA_NOW - 4 * 60_000,
          error: offline ? { code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer" } : null,
        },
        adoptable: [{ goalId: "goal-old", title: "Keep the release notes current", supervisorId: "sup-air", fromMachine: "MacBook Air" }],
      },
    });
    return null;
  });
  const host = (
    <SupervisorPanelHost
      onFocusSession={() => undefined}
      load={async () => panelSnapshotFixture}
      subscribe={async () => () => undefined}
      now={() => QA_NOW}
      loadTranscript={async (cursor) => ({ messages: [], nextCursor: cursor, hasMore: false })}
      loadPrs={async () => ({ prs: [], outage: null, refreshedAtMs: QA_NOW })}
      refreshHub={async () => undefined}
      adoptArchived={async () => ({ kind: "ok", value: {} })}
      projectMemory={{ list: async () => [], set: async () => [] }}
      visible
      layout={layout}
      trafficLightClearancePx={layout === "workspace" ? 28 : 0}
    />
  );
  return layout === "workspace" ? (
    <div data-testid="qa-standby-workspace" className="flex h-screen w-screen overflow-hidden bg-background text-foreground">
      {host}
    </div>
  ) : (
    <div data-testid="qa-standby-sidebar" className="flex h-screen w-[320px] flex-col overflow-hidden border-r border-border bg-worktree-sidebar text-foreground">
      {host}
    </div>
  );
}

function QaOrchestration() {
  const { snapshot, actions } = useQaActions();
  return <QaOrchestrationApp snapshot={snapshot} actions={actions} now={QA_NOW} />;
}

const params = new URLSearchParams(window.location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
document.documentElement.classList.remove(theme === "light" ? "dark" : "light");
document.documentElement.classList.add(theme);
document.documentElement.dataset.theme = theme;
const touch = params.get("touch") === "1";
const mode = params.get("mode");

const rootEl = document.getElementById("root");
if (rootEl) {
  ReactDOM.createRoot(rootEl).render(
    <React.StrictMode>
      {params.get("panel") === "orchestration" ? (
        <QaOrchestration />
      ) : mode === "v10-mobile" ? (
        <QaMobileApp initialTab={params.get("tab") === "worktrees" ? "worktrees" : "supervisor"} state={params.get("state")} />
      ) : mode === "v10-desktop" ? (
        <QaDesktopApp state={params.get("state")} />
      ) : mode === "standby" ? (
        <QaStandbyApp layout={params.get("layout") === "sidebar" ? "sidebar" : "workspace"} offline={params.get("offline") === "1"} />
      ) : (
        <div className="min-h-screen w-full bg-background">
          <SupervisorPanelShowcase touch={touch} />
        </div>
      )}
    </React.StrictMode>,
  );
  requestAnimationFrame(() => {
    document.documentElement.dataset.qaReady = "true";
  });
}
