// The supervisor's parts, delivery and backlog panel against a fake hub and a fake messenger:
// ?panel=orchestration&surface=desktop|phone&state=full|empty|paused|offline|refused&theme=light|dark
import { OrchestrationPanel } from "../components/supervisorPanel/OrchestrationPanel";
import type { PanelActions } from "../lib/supervisorPanel/actions";
import type { PanelSnapshot } from "../lib/supervisorPanel/contract";
import type { SupervisorEnvelope, UnifiedSupervisorClient } from "../lib/unifiedSupervisor";
import { PhoneSupervisorHome } from "../remote/supervisorPanel/PhoneSupervisorHome";

const MESSENGERS = [{ id: "qa-messenger", buttons: true, maxText: 3900 }];
const PAUSED_REASON = "Backlog automatic start is paused.";

const item = (itemId: string, title: string, state: string, priority: number, reason: string | null = null) => ({
  itemId,
  title,
  projectId: "ferryx",
  projectName: "ferryx",
  priority,
  state,
  attempts: 0,
  reason,
  goalId: null,
});

const delivery = (goalId: string, title: string, state: string, over: Record<string, unknown> = {}) => ({
  goalId,
  projectId: "ferryx",
  title,
  mode: "pr",
  state,
  reasonCode: null,
  reason: null,
  target: "main",
  mergedCommit: null,
  prUrl: null,
  canAnswer: state === "asking",
  canRetry: state === "needs_owner",
  ...over,
});

function fakeView(state: string) {
  const empty = state === "empty";
  const paused = state === "paused";
  return {
    parents: [],
    harnesses: [{ id: "alpha", label: "Alpha", available: true, models: [] }],
    harnessError: null,
    core: { core: "alpha", coreModel: null, fallback: null, fallbackModel: null, state: "running", reason: null },
    limits: [],
    projects: [
      { projectId: "ferryx", name: "ferryx", deliveryMode: "local_push", deliveryModeSet: null as string | null },
      { projectId: "site", name: "site", deliveryMode: "pr", deliveryModeSet: "pr" as string | null },
    ],
    ruleActions: ["merge"],
    rules: [],
    usage: { goalLimit: null, dayLimit: null, tokensToday: 12_400 },
    stoppedAt: null,
    deliveryModes: [
      { projectId: "", mode: "local_push" },
      { projectId: "site", mode: "pr" },
    ],
    deliveries: empty
      ? []
      : [
          delivery("d1", "Add keyboard shortcuts to the pane switcher", "asking", { reason: "waiting for your yes to merge" }),
          delivery("d2", "Tidy the settings screen", "needs_owner", {
            reason: "uncommitted files in the main checkout would be overwritten: ui/src/components/settings/AppearanceSection.tsx, ui/src/components/settings/PlanSection.tsx, ui/src/lib/storageKeys.ts",
          }),
          delivery("d3", "Speed up session restore", "waiting_ci", { prUrl: "https://github.com/example/ferryx/pull/128" }),
          delivery("d4", "Fix the reconnect banner", "delivered", { mergedCommit: "0123456789abcdef0123456789abcdef01234567" }),
          delivery("d5", "Update the release notes", "needs_owner", {
            mode: "local_push",
            reason: "local main has the change, but origin cannot be reached to push it",
          }),
        ],
    backlog: {
      items: empty
        ? []
        : [
            item("b1", "Choose the port for the preview server", "question", 0, "Which port should the preview server use?"),
            item("b2", "Rewrite the onboarding flow so that a person who has never used a terminal can pair a computer, open a project and start the first agent without reading any documentation", "started", 1),
            item("b3", "알림 설정 화면의 문구를 다듬고 소리 미리 듣기를 추가하기", "queued", 2),
          ],
      settings: { maxOpen: 2, paused },
      blockedReason: paused ? PAUSED_REASON : empty ? null : "Two tasks are already open, which is the limit.",
    },
  };
}

/** Changes its view as the hub would, so every control can be clicked through. */
function fakeClient(state: string): UnifiedSupervisorClient {
  const view = fakeView(state);
  const apply = (change: Record<string, unknown>) => {
    const entry = view.backlog.items.find((candidate) => candidate.itemId === change.itemId);
    const finished = view.deliveries.find((candidate) => candidate.goalId === change.goalId);
    switch (change.op) {
      case "setBacklogPriority":
        if (entry) entry.priority = change.priority as number;
        // The hub's order: priority, then age. The ids here count up with age.
        view.backlog.items.sort((left, right) => left.priority - right.priority || left.itemId.localeCompare(right.itemId));
        break;
      case "cancelBacklogItem":
        view.backlog.items = view.backlog.items.filter((candidate) => candidate !== entry);
        break;
      case "answerBacklogItem":
        if (entry) Object.assign(entry, { state: "queued", reason: null });
        break;
      case "setBacklogPaused":
        view.backlog.settings.paused = change.paused as boolean;
        view.backlog.blockedReason = change.paused ? PAUSED_REASON : null;
        break;
      case "setBacklogLimit":
        view.backlog.settings.maxOpen = change.maxOpen as number;
        break;
      case "answerDelivery":
        if (finished) Object.assign(finished, { state: change.approve ? "landing" : "declined", reason: null, canAnswer: false });
        break;
      case "retryDelivery":
        if (finished) Object.assign(finished, { state: "pending", reason: null, canRetry: false });
        break;
      case "setDelivery": {
        const mode = change.mode as string | null;
        view.deliveryModes = view.deliveryModes.filter((rule) => rule.projectId !== change.projectId);
        if (mode) view.deliveryModes.push({ projectId: change.projectId as string, mode });
        const common = view.deliveryModes.find((rule) => rule.projectId === "")?.mode ?? "local";
        for (const project of view.projects) {
          project.deliveryModeSet = view.deliveryModes.find((rule) => rule.projectId === project.projectId)?.mode ?? null;
          project.deliveryMode = project.deliveryModeSet ?? common;
        }
        break;
      }
    }
  };
  return {
    request: async ({ payload }: SupervisorEnvelope) => {
      if (state === "offline") {
        return { kind: "error", code: "OFFLINE", message: "The supervisor's computer cannot be reached right now.", status: null };
      }
      if (payload.op !== "view") {
        if (state === "refused") {
          return { kind: "error", code: "INVALID", message: "The item changed in the meantime. Check it again.", status: 400 };
        }
        apply(payload);
      }
      // A fresh copy, as a real answer would be.
      return { kind: "ok", value: { view: structuredClone(view) } };
    },
    conversation: async () => ({ kind: "ok", value: { messages: [], next: 0 } }),
    memory: async () => ({ kind: "ok", value: {} }),
    remember: async () => ({ kind: "ok", value: {} }),
    refresh: () => undefined,
  };
}

const params = new URLSearchParams(window.location.search);
// One client for the page's life, so a click's change survives rerenders.
const client = fakeClient(params.get("state") ?? "full");

export function QaOrchestrationApp({
  snapshot,
  actions,
  now,
}: {
  readonly snapshot: PanelSnapshot;
  readonly actions: PanelActions;
  readonly now: number;
}) {
  if (params.get("surface") === "phone") {
    return (
      <div data-testid="qa-orchestration" className="remote-app-root flex h-[100dvh] w-full flex-col overflow-hidden bg-chat-screen text-chat-foreground">
        <PhoneSupervisorHome
          state={{ kind: "ready", snapshot }}
          now={now}
          actions={actions}
          onRefresh={() => undefined}
          orchestration={{ client, changed: 0, messengers: MESSENGERS }}
        />
      </div>
    );
  }
  return (
    <div data-testid="qa-orchestration" className="min-h-screen w-full bg-background p-4 text-foreground">
      <div className="mx-auto max-w-2xl">
        <OrchestrationPanel client={client} changed={0} surface="desktop" messengers={MESSENGERS} />
      </div>
    </div>
  );
}
