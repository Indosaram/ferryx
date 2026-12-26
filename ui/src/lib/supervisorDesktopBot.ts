// The desktop's side of the bot switcher: the list and actions over `cmd_supervisor_bots`, and the
// supervisor panel's sources bound to one bot. A bot another machine holds is read and written on
// that machine by the daemon; its live frames do not come here, so its view is read again on a
// timer.
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { agentControlTeam, getSupervisorPanel, getSupervisorPrs, isStructuredIpcError, onSupervisorPanelEvent, toIpcError } from "./tauri";
import { nativePairedHostCommands } from "./pairedHostInventory";
import { createSupervisorStore, SUPERVISOR_CHANGED_EVENT, type SupervisorStore } from "./supervisor";
import { createSupervisorChatClient, desktopChatTransport, type SupervisorChatClient, type SupervisorChatTransport } from "./supervisorChat";
import { botOutcomeOf, botWorkOf, parseBotsView, type BotDirectory } from "./supervisorBots";
import { desktopPanelActions } from "./supervisorPanel/desktopActions";
import { desktopSessionTriagePort } from "./supervisorPanel/desktopTriagePort";
import type { PanelActions } from "./supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot, PrLane, SessionRef } from "./supervisorPanel/contract";
import { loadDesktopTranscriptPage, type TranscriptPageLoader } from "./supervisorPanel/transcript";
import type { SessionTriagePort } from "./supervisorPanel/usePanelAttention";
import type { ProjectMemoryActions } from "./projectMemory";
import { projectMemoryActionsFor } from "./supervisorSetup";

const panelReads = new Map<string, ReturnType<typeof getSupervisorPanel>>();

/** One read of a bot's panel at a time: the counts and the polled panel share the one under way. */
function sharedPanelRead(botId: string): ReturnType<typeof getSupervisorPanel> {
  const underWay = panelReads.get(botId);
  if (underWay) return underWay;
  const read: ReturnType<typeof getSupervisorPanel> = getSupervisorPanel(botId).finally(() => {
    // A write may have replaced this read with a newer one.
    if (panelReads.get(botId) === read) panelReads.delete(botId);
  });
  panelReads.set(botId, read);
  return read;
}

/** How often a bot held on another machine is read again. */
export const REMOTE_BOT_REFRESH_MS = 5_000;

const botsCommand = (request: unknown) => invoke<unknown>("cmd_supervisor_bots", { request });

const desktopBotDirectory: BotDirectory = {
  async list() {
    return parseBotsView(await botsCommand({ action: "list" }));
  },
  async run(action) {
    try {
      return botOutcomeOf(await botsCommand(action));
    } catch (error) {
      const refusal = isStructuredIpcError(error) ? error : toIpcError(error);
      return { ok: false, error: { code: refusal.code, message: refusal.message } };
    }
  },
  async machines() {
    const view = parseBotsView(await botsCommand({ action: "list" }));
    const hosts = await nativePairedHostCommands.list();
    const machines = new Map<string, string>();
    if (view?.machineId) machines.set(view.machineId, "This computer");
    for (const host of hosts) if (host.machineId && !machines.has(host.machineId)) machines.set(host.machineId, host.displayLabel);
    return [...machines].map(([id, label]) => ({ id, label }));
  },
  async work(bot) {
    return botWorkOf(await sharedPanelRead(bot.id), Date.now());
  },
  subscribe(onChange) {
    let stop: (() => void) | null = null;
    let disposed = false;
    listen(SUPERVISOR_CHANGED_EVENT, () => onChange()).then(
      (unlisten) => {
        if (disposed) unlisten();
        else stop = unlisten;
      },
      () => undefined,
    );
    return () => {
      disposed = true;
      stop?.();
    };
  },
};

/** The bots of this computer's daemon; null outside the desktop app, which has none to ask. */
export const desktopBots = (): BotDirectory | null => (isTauri() ? desktopBotDirectory : null);

/** Where one bot's supervisor panel reads and writes. */
export type DesktopBotSources = {
  readonly store: SupervisorStore;
  readonly load: () => Promise<PanelSnapshot>;
  readonly subscribe: (handler: (event: PanelEvent) => void) => Promise<() => void>;
  readonly actionsFor: (input: { openSession: (sessionRef: SessionRef) => void; onChanged: () => void }) => PanelActions;
  readonly triagePortFor: (input: { onChanged: () => void }) => SessionTriagePort | null;
  readonly loadTranscript: TranscriptPageLoader;
  readonly loadPrs: () => Promise<PrLane>;
  readonly projectMemory: ProjectMemoryActions;
  readonly chatClient: SupervisorChatClient;
};

/** A chat whose holder sends this machine no live events: the open thread is read again on a timer. */
export function polledChatTransport(transport: SupervisorChatTransport, shown: () => boolean = () => true): SupervisorChatTransport {
  return {
    ...transport,
    subscribe: () => () => undefined,
    watchThread: (_threadId, onChange) => {
      const timer = setInterval(() => void (document.hidden || !shown() || onChange()), REMOTE_BOT_REFRESH_MS);
      return () => clearInterval(timer);
    },
  };
}

/**
 * The sources for `botId`, every command naming it. `heldBy` is the other machine that holds it,
 * or null for the bot this machine serves itself.
 */
export function desktopBotSources(botId: string, botName: string, heldBy: string | null, shown: () => boolean = () => true): DesktopBotSources {
  const supervisorId = botId;
  const store = createSupervisorStore(supervisorId);
  const chat = desktopChatTransport({
    invoke: (command, args) => invoke(command, { ...args, supervisorId }),
  });
  const remote = heldBy !== null;
  // A read under way may have left before the write: the reload after it starts its own.
  const afterWrite = (onChanged: () => void) =>
    remote
      ? () => {
          panelReads.delete(supervisorId);
          onChanged();
        }
      : onChanged;
  return {
    store,
    // A remote bot's read may outlast the poll: later polls share it, so its answer still lands.
    load: remote
      ? () => sharedPanelRead(supervisorId)
      : () => getSupervisorPanel(supervisorId),
    subscribe: remote
      ? async (handler) => {
          const timer = setInterval(() => {
            if (!document.hidden && shown()) handler({ type: "panel.resync", reason: "poll" });
          }, REMOTE_BOT_REFRESH_MS);
          return () => clearInterval(timer);
        }
      : onSupervisorPanelEvent,
    actionsFor: (input) =>
      desktopPanelActions({
        ...input,
        onChanged: afterWrite(input.onChanged),
        supervisorId,
        setLanePaused: store.setLanePaused,
        ...(remote ? { turnOnBlocked: `${botName} runs on ${heldBy}. Turn its supervisor on there.` } : {}),
      }),
    triagePortFor: ({ onChanged }) =>
      desktopSessionTriagePort({
        onChanged: afterWrite(onChanged),
        send: (op, body) => agentControlTeam(op, body, remote ? supervisorId : undefined),
      }),
    loadTranscript: (cursor) => loadDesktopTranscriptPage(cursor, supervisorId),
    loadPrs: () => getSupervisorPrs(supervisorId),
    projectMemory: projectMemoryActionsFor(supervisorId),
    chatClient: {
      ...createSupervisorChatClient(remote ? polledChatTransport(chat, shown) : chat),
      botId,
      ...(remote ? { computer: heldBy } : {}),
    },
  };
}
