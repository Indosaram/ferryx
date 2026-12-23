// Visual QA for the supervisor bot switcher: the real desktop host and phone home over a fake
// backend. `?surface=desktop|phone&theme=light|dark&bots=many|one&shown=<id>&unreachable=1`.
import React from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { SupervisorBotHost } from "../components/supervisorBots/SupervisorBotHost";
import { BotSwitcher } from "../components/supervisorBots/BotSwitcher";
import { createSupervisorStore } from "../lib/supervisor";
import { selectBot, settledView, shownBot, type BotDirectory, type BotsView, type SupervisorBot } from "../lib/supervisorBots";
import type { DesktopBotSources } from "../lib/supervisorDesktopBot";
import type { PanelActions } from "../lib/supervisorPanel/actions";
import { panelSnapshotFixture } from "../lib/supervisorPanel/fixtures";
import { PhoneHomeView } from "../remote/home/PhoneHomeView";
import { seededSupervisorChat } from "./supervisorChatQaSeed";

const QA_NOW = Date.UTC(2026, 10, 2, 14, 17, 0);
const params = new URLSearchParams(window.location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
document.documentElement.classList.remove(theme === "light" ? "dark" : "light");
document.documentElement.classList.add(theme);
document.documentElement.dataset.theme = theme;

const bot = (id: string, name: string, over: Partial<SupervisorBot> = {}): SupervisorBot => ({
  id,
  name,
  holder: null,
  hostedBy: [],
  hostedHere: false,
  deleted: false,
  warning: null,
  ...over,
});

const many: SupervisorBot[] = [
  bot("default", "Default", { holder: { machineId: "mac", label: "MacBook Pro" }, hostedBy: ["mac"], hostedHere: true }),
  bot("work", "Work", { holder: { machineId: "box", label: "omarchy" }, hostedBy: ["box", "spare"] }),
  bot("release", "Release captain for the quarterly desktop and mobile launch", {
    hostedBy: ["spare"],
    warning: { code: "TAKEOVER_PENDING", message: "Handover pending: omarchy has not given this bot up yet." },
  }),
  bot("night", "Night shift"),
  bot("studio", "Studio", { holder: { machineId: "gone", label: "Studio iMac" }, hostedBy: ["gone"] }),
  ...Array.from({ length: 4 }, (_, index) => bot(`extra-${index}`, `Project bot ${index + 1}`)),
];
let view: BotsView = {
  machineId: "mac",
  hostedBot: "default",
  bots: params.get("bots") === "one" ? many.slice(0, 1) : many,
  registryError: null,
  settingsError: null,
};
// The relay does not answer: the list holds this machine only, and the chosen bot is kept as last known.
if (params.has("registry")) {
  localStorage.setItem("ferryx.supervisor.bot.last", JSON.stringify(many[1]));
  view = { ...view, bots: many.slice(0, 1), registryError: { code: "SUPERVISOR_REGISTRY_UNREACHABLE", message: "The relay did not answer." } };
  view = settledView(view, null, params.get("shown")) ?? view;
}
const directory: BotDirectory = {
  list: async () => view,
  run: async () => ({ ok: true, notes: [{ code: "HANDOVER_PENDING", message: "omarchy still holds this bot; it takes over when released." }], botId: null }),
  machines: async () => [
    { id: "mac", label: "This computer" },
    { id: "box", label: "omarchy" },
    { id: "spare", label: "Mac mini in the studio" },
  ],
  // A held bot out of reach has no counts: nothing read it.
  work: async (bot) => (bot.id === "work" ? { running: 3, waiting: 1 } : bot.id === "default" ? { running: 2, waiting: 0 } : null),
  subscribe: () => () => undefined,
};

const actions: PanelActions = {
  answer: async () => ({ ok: true }),
  setPaused: async () => ({ ok: true }),
  setLanePaused: async () => ({ ok: true }),
  converse: async () => ({ ok: true }),
  stop: async () => ({ ok: true }),
  undo: async () => ({ ok: true }),
  turnOn: async () => ({ ok: true }),
  openSession: () => undefined,
};

function sourcesFor(botId: string): DesktopBotSources {
  return {
    store: createSupervisorStore(botId),
    // The other machine stops answering after nothing was read from it.
    load: async () => {
      if (botId !== "default" && params.has("unreachable")) throw { code: "SUPERVISOR_HOLDER_UNREACHABLE", message: "" };
      return panelSnapshotFixture;
    },
    subscribe: async () => () => undefined,
    actionsFor: () => actions,
    triagePortFor: () => null,
    loadTranscript: async () => ({ messages: [], nextCursor: 0, hasMore: false }),
    loadPrs: async () => ({ prs: [], outage: null, refreshedAtMs: QA_NOW }),
    chatClient: seededSupervisorChat(QA_NOW),
  } as unknown as DesktopBotSources;
}

const shown = params.get("shown") ?? "default";
selectBot(shown);

function Phone() {
  const current = shownBot(view, shown);
  return (
    <div className="flex h-dvh w-screen flex-col bg-chat-screen">
      <PhoneHomeView
        destination="supervisor"
        onSelectTab={() => undefined}
        worktrees={null}
        panel={{
          ...(params.has("unreachable")
            ? { notices: [{ key: "bot-unreadable", tone: "warning" as const, body: <p className="text-phone-body text-status-warning">omarchy is unreachable, so this bot is read-only here.</p> }] }
            : {}),
          state: { kind: "ready", snapshot: panelSnapshotFixture },
          now: QA_NOW,
          actions,
          onRefresh: () => undefined,
          chat: { direct: { client: seededSupervisorChat(QA_NOW), holderLabel: current.holder?.label ?? "MacBook Pro" } },
          switcher: <BotSwitcher view={view} shownId={current.id} directory={directory} onChanged={() => undefined} here="MacBook Pro" touch />,
        }}
      />
    </div>
  );
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    {params.get("surface") === "phone" ? (
      <Phone />
    ) : (
      <div className="flex h-dvh w-screen bg-background text-foreground">
        <SupervisorBotHost layout="workspace" onFocusSession={() => undefined} directory={directory} sourcesFor={sourcesFor} />
      </div>
    )}
  </React.StrictMode>,
);
