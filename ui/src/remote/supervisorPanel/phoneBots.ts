// The phone's side of the bot switcher: the list and actions over `/api/v1/supervisor/bots`, and
// which computer serves the chosen bot. The phone talks to that computer over the connection it
// already has and names the bot on every supervisor call, so a computer that stopped hosting it
// refuses instead of answering with another bot's data.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  botOutcomeOf,
  botPlace,
  botTrouble,
  botWorkOf,
  DEFAULT_BOT_ID,
  holderLabel,
  parseBotsView,
  shownBot,
  selectBot, useSelectedBot,
  useSupervisorBots,
  type BotAction,
  type BotDirectory,
  type BotMachine,
  type BotsView,
  type SupervisorBot,
} from "../../lib/supervisorBots";
import { emptyPanelSnapshot } from "../../lib/supervisorPanel/emptySnapshot";
import type { SupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import {
  isResyncBoundaryFrame,
  isSupervisorChangedFrame,
  type SupervisorFetch,
  type SupervisorHttpResponse,
} from "../remoteSupervisor";
import { fetchPanel, type PanelState } from "./usePhonePanel";

const BOTS = "/api/v1/supervisor/bots";
const scoped = new WeakMap<SupervisorFetch, Map<string, SupervisorFetch>>();

/** `fetchLike` naming `botId` on every supervisor route; the same function for the same pair. */
export function botScopedFetch(fetchLike: SupervisorFetch, botId: string): SupervisorFetch {
  let byBot = scoped.get(fetchLike);
  if (!byBot) scoped.set(fetchLike, (byBot = new Map()));
  let named = byBot.get(botId);
  if (!named) {
    named = (path, init) => {
      const supervisor = path === "/api/v1/supervisor" || path.startsWith("/api/v1/supervisor/") || path.startsWith("/api/v1/supervisor?");
      const target =
        supervisor && !path.startsWith(BOTS) ? `${path}${path.includes("?") ? "&" : "?"}supervisorId=${encodeURIComponent(botId)}` : path;
      return init ? fetchLike(target, init) : fetchLike(target);
    };
    byBot.set(botId, named);
  }
  return named;
}

function decode(res: SupervisorHttpResponse): unknown {
  try {
    return JSON.parse(typeof res.body === "string" ? res.body : new TextDecoder().decode(res.body));
  } catch {
    return null;
  }
}

function actionRequest(action: BotAction): { path: string; body?: unknown } {
  switch (action.action) {
    case "create":
      return { path: BOTS, body: { name: action.name } };
    case "unhost":
      return { path: `${BOTS}/unhost`, body: { supervisorId: action.supervisorId } };
    case "host":
      return { path: `${BOTS}/${encodeURIComponent(action.supervisorId)}/host` };
    case "move":
      return { path: `${BOTS}/${encodeURIComponent(action.supervisorId)}/move`, body: { to: action.to } };
  }
}

export function phoneBotDirectory(input: {
  readonly fetch: SupervisorFetch;
  readonly machines: () => readonly BotMachine[];
  /** The request function of the connected computer serving `bot`, if any. */
  readonly servedBy: (bot: SupervisorBot) => SupervisorFetch | null;
}): BotDirectory {
  const { fetch, machines, servedBy } = input;
  return {
    async list() {
      const res = await fetch(BOTS);
      if (res.status === 404) return null;
      if (res.status < 200 || res.status >= 300) throw new Error(`supervisor bot list failed (${res.status})`);
      return parseBotsView(decode(res));
    },
    async run(action) {
      const request = actionRequest(action);
      let res: SupervisorHttpResponse;
      try {
        res = await fetch(
          request.path,
          request.body === undefined
            ? { method: "POST" }
            : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(request.body) },
        );
      } catch {
        return { ok: false, error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "The computer did not answer. Check the list before trying again." } };
      }
      const data = decode(res);
      if (res.status >= 200 && res.status < 300) return botOutcomeOf(data);
      const refusal = botTrouble((data as { error?: unknown } | null)?.error ?? data);
      return { ok: false, error: refusal ?? { code: `HTTP_${res.status}`, message: "That didn't go through." } };
    },
    async machines() {
      return machines();
    },
    async work(bot) {
      const served = servedBy(bot);
      const panel = served ? await fetchPanel(botScopedFetch(served, bot.id)) : null;
      return panel?.kind === "ready" ? botWorkOf(panel.snapshot, Date.now()) : null;
    },
    // `usePhoneBots` listens to every computer's frames, which change with the machine list.
    subscribe() {
      return () => undefined;
    },
  };
}

/** The computer that serves `bot`: its holder, else the listing computer or another that hosts it. */
export function servingMachine(bot: SupervisorBot, listedBy: string, connected: (machineId: string) => boolean): string | null {
  if (bot.deleted) return null;
  if (bot.holder) return connected(bot.holder.machineId) ? bot.holder.machineId : null;
  if (bot.hostedHere) return listedBy;
  return bot.hostedBy.find(connected) ?? null;
}

/** How long one computer may take over its first list while another connected one could answer. */
export const BOT_LIST_PATIENCE_MS = 8_000;
const BOT_LIST_RETRY_MS = 1_000;
const BOT_LIST_RETRY_MAX_MS = 30_000;
const NONE_FAILED: ReadonlySet<string> = new Set();

export type PhoneBots = {
  /** Null while there is no list: an older computer, or none connected. */
  readonly view: BotsView | null;
  readonly bot: SupervisorBot | null;
  readonly directory: BotDirectory | null;
  readonly reload: () => void;
  /** The listing computer's name, as the switcher's "here". */
  readonly here: string;
  /**
   * Whether the chosen bot decides which computer is read. False for an account with only the
   * default bot, where the panel stays on the computer holding the supervisor.
   */
  readonly routed: boolean;
  /** The bot the chat names, known before the list is read when one was chosen. */
  readonly chatBotId: string;
  /** The computer serving the chosen bot; null when this phone cannot read it. */
  readonly servingId: string | null;
  /** Changes with the bot or its computer: everything drawn for one is keyed by it. */
  readonly scope: string;
  /** Request functions that name the chosen bot; the plain ones when not routed. */
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  /** Why the chosen bot cannot be read. */
  readonly unreadable: string | null;
  /** What the panel shows instead of a computer's answer: still listing, or the bot unreadable. */
  readonly panelOverride: PanelState | null;
  /**
   * What the desktop-width panel shows while no computer is known to run the supervisor, instead
   * of offering to turn one on: the list is not read yet, or its holder is out of reach. Null once
   * the list says that nobody holds the bot, and for computers without the bot list.
   */
  readonly unsettled: PanelState | null;
  /** The connected holder the list names for the only bot, for a panel no snapshot pinned. */
  readonly listedHolderId: string | null;
  /** Where the chat sends: the bot's lease holder, which may be out of reach (sends then queue). */
  readonly chatHolderId: string | null;
  /** Computers the chat may queue on: only those hosting the same bot. */
  readonly chatMachines: readonly SupervisorMachineView[];
};

export function usePhoneBots(input: {
  readonly enabled: boolean;
  readonly machines: readonly SupervisorMachineView[];
  readonly holderId: string | null;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly bus: SupervisorFrameBus;
}): PhoneBots {
  const { enabled, machines, holderId, fetchFor, bus } = input;
  // One listing computer for as long as it stays connected: "here" must not wander.
  // One that did not answer gives way to the next, until every connected one failed.
  const listedRef = useRef<string | null>(null);
  const [failedLists, setFailedLists] = useState(NONE_FAILED);
  const linked = enabled ? machines.filter((machine) => fetchFor(machine.machineId)) : [];
  const candidates = [
    ...linked.filter((machine) => machine.machineId === listedRef.current),
    ...linked.filter((machine) => machine.machineId === holderId),
    ...linked.filter((machine) => machine.state === "ok"),
    ...linked.filter((machine) => machine.state === "error" || machine.state === "offline"),
  ].map((machine) => machine.machineId);
  const listedBy = candidates.find((machineId) => !failedLists.has(machineId)) ?? candidates[0] ?? null;
  const another = candidates.some((machineId) => machineId !== listedBy && !failedLists.has(machineId));
  listedRef.current = listedBy;
  const machinesRef = useRef(machines);
  machinesRef.current = machines;
  const fetchForRef = useRef(fetchFor);
  fetchForRef.current = fetchFor;
  const directory = useMemo(
    () =>
      listedBy
        ? phoneBotDirectory({
            // Read through the ref: a replaced tunnel keeps the same list source.
            fetch: (path, init) => {
              const fetchLike = fetchForRef.current(listedBy);
              if (!fetchLike) return Promise.reject(new Error("not connected"));
              return init ? fetchLike(path, init) : fetchLike(path);
            },
            machines: () => machinesRef.current.map((machine) => ({ id: machine.machineId, label: machine.label })),
            servedBy: (bot) => {
              const machineId = servingMachine(bot, listedBy, (id) => fetchForRef.current(id) !== null);
              return machineId ? fetchForRef.current(machineId) : null;
            },
          })
        : null,
    [listedBy],
  );
  const { view, loading, read, failures, reload } = useSupervisorBots(directory);
  const selected = useSelectedBot();

  // A first list that fails, or takes too long, is asked of the next connected computer; with
  // none left, and for a list that was read before, the same one is asked again.
  const rounds = useRef(0);
  useEffect(() => {
    if (read && failures === 0) rounds.current = 0;
    if (!listedBy || (failures === 0 && !(loading && another))) return;
    const giveUp = () => setFailedLists((failed) => new Set(failed).add(listedBy));
    if (failures > 0 && !read && another) {
      giveUp();
      return;
    }
    const again = () => {
      rounds.current += 1;
      setFailedLists(NONE_FAILED);
      reload();
    };
    const timer =
      failures > 0
        ? setTimeout(again, Math.min(BOT_LIST_RETRY_MS * 2 ** rounds.current, BOT_LIST_RETRY_MAX_MS))
        : setTimeout(giveUp, BOT_LIST_PATIENCE_MS);
    return () => clearTimeout(timer);
  }, [listedBy, another, read, loading, failures, reload]);

  // Any computer may host or move a bot: the list is read again on each one's change frames.
  const machineIds = machines.map((machine) => machine.machineId).join("\n");
  useEffect(() => {
    if (!directory) return;
    const stops = machineIds.split("\n").filter(Boolean).map((machineId) =>
      bus.subscribe(machineId, (frame) => {
        if (isSupervisorChangedFrame(frame) || isResyncBoundaryFrame(frame)) reload();
      }),
    );
    return () => stops.forEach((stop) => stop());
  }, [directory, bus, machineIds, reload]);

  const bot = view ? shownBot(view, selected) : null;
  // The shown bot is saved from the first list read in full on, so it does not follow whichever
  // computer happens to answer the list next.
  useEffect(() => {
    if (!view || loading || view.registryError || view.settingsError) return;
    if (!view.bots.some((item) => item.id === selected)) selectBot(shownBot(view, null).id, view.deletedBot);
  }, [view, loading, selected]);
  // A remembered choice, or an account already seen with bots, waits for the list: the hosted
  // bot is never shown in place of the chosen one.
  const wasRouted = useRef(false);
  const pending = !view && loading && (wasRouted.current || (selected !== null && selected !== DEFAULT_BOT_ID));
  // A list not read in full never counts as a one-bot account: its requests name the bot.
  const routed = pending || (view !== null && (Boolean(view.registryError || view.settingsError) || view.bots.length > 1 || view.bots[0].id !== DEFAULT_BOT_ID));
  if (view) wasRouted.current = routed;
  const here = machines.find((machine) => machine.machineId === listedBy)?.label ?? "that computer";
  const servingId = routed && bot && listedBy ? servingMachine(bot, listedBy, (id) => fetchFor(id) !== null) : null;
  const botId = routed ? (bot?.id ?? selected) : null;
  const holder = !routed ? (bot?.holder ?? null) : null;
  const listedHolderId = holder && fetchFor(holder.machineId) ? holder.machineId : null;
  // A computer that answered without a list is an older one: it has no bots to wait for.
  const listless = (listedBy !== null && !loading && !read && failures === 0) || machines.some((machine) => machine.state === "unsupported");
  const linking = loading || machines.some((machine) => machine.state === "loading" || machine.state === "not-connected");
  const unsettledKind = !enabled || machines.length === 0 ? null : holder ? "held" : read || listless ? null : linking ? "linking" : "unread";
  const holderName = holder && bot ? holderLabel(bot) : null;
  const unsettled = useMemo<PanelState | null>(() => {
    if (unsettledKind === null) return null;
    if (unsettledKind === "linking") return { kind: "loading" };
    return {
      kind: "error",
      message: unsettledKind === "held"
        ? `The supervisor runs on ${holderName}, which can't be reached right now. This page keeps trying.`
        : "The supervisor list can't be read right now. This page keeps trying.",
    };
  }, [unsettledKind, holderName]);

  const scopedFetchFor = useCallback(
    (machineId: string) => {
      const fetchLike = fetchFor(machineId);
      return fetchLike && botId ? botScopedFetch(fetchLike, botId) : fetchLike;
    },
    [fetchFor, botId],
  );

  const unreadable =
    routed && view && bot && !servingId
      ? bot.holder
        ? `${bot.name} runs on ${holderLabel(bot)}. This phone can't reach ${holderLabel(bot)} right now, so ${bot.name} can't be read or answered here.`
        : `${bot.name}: ${botPlace(view, bot, here, machines.map((machine) => ({ id: machine.machineId, label: machine.label })))}. Open the bot list to host it.`
      : null;
  // A queued send or a memory write only ever goes to a computer that hosts the same bot. With
  // the registry unread, hosts are unknown: a named request is then refused by any other bot.
  const chatMachines = useMemo(
    () =>
      bot && view && !view.registryError
        ? machines.filter((machine) => machine.machineId === servingId || machine.machineId === bot.holder?.machineId || bot.hostedBy.includes(machine.machineId))
        : machines,
    [bot, view, machines, servingId],
  );
  // A held bot out of reach keeps its chat, so a send can queue; a bot nobody holds has none.
  const panelOverride = useMemo<PanelState | null>(() => {
    if (!routed) return null;
    if (!view) return { kind: "loading" };
    if (!unreadable) return null;
    return bot?.holder ? { kind: "ready", snapshot: { ...emptyPanelSnapshot(), setupRequired: false } } : { kind: "error", message: unreadable };
  }, [routed, view, unreadable, bot]);

  return {
    view,
    bot,
    directory,
    reload,
    here,
    routed,
    chatBotId: bot?.id ?? botId ?? DEFAULT_BOT_ID,
    servingId,
    scope: routed ? `${botId}@${servingId ?? ""}` : "hosted",
    fetchFor: routed ? scopedFetchFor : fetchFor,
    unreadable,
    panelOverride,
    unsettled,
    listedHolderId,
    chatHolderId: routed ? (bot?.holder?.machineId ?? servingId) : holderId,
    chatMachines,
  };
}
