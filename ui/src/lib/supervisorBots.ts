// The account's supervisor bots: the list `GET /api/v1/supervisor/bots` (or the desktop's
// `cmd_supervisor_bots`) answers, which one a view shows, and the actions on them. Choosing a bot
// only changes what is shown; hosting and moving are the separate actions of `BotAction`.
import { useCallback, useEffect, useRef, useState, useSyncExternalStore, useMemo } from "react";

import { SUPERVISOR_BOT_STORAGE_KEY } from "./storageKeys";
import type { PanelSnapshot } from "./supervisorPanel/contract";
import { buildPanelView, needsYouCount } from "./supervisorPanel/model";

export const DEFAULT_BOT_ID = "default";

/** A refusal or warning in the backend's own words. */
export type BotTrouble = { readonly code: string; readonly message: string };

export type SupervisorBot = {
  readonly id: string;
  readonly name: string;
  /** The machine holding the bot's lease. */
  readonly holder: { readonly machineId: string; readonly label: string | null } | null;
  /** Machines that host the bot, with or without its lease. */
  readonly hostedBy: readonly string[];
  /** Hosted by the machine that answered the list. */
  readonly hostedHere: boolean;
  readonly deleted: boolean;
  readonly warning: BotTrouble | null;
};

export type BotsView = {
  /** The answering machine's account machine id. */
  readonly machineId: string | null;
  readonly hostedBot: string | null;
  readonly bots: readonly SupervisorBot[];
  /** Why the account's registry could not be read; the list is then what the machine knows. */
  readonly registryError: BotTrouble | null;
  readonly settingsError: BotTrouble | null;
  /** The name of the chosen bot a complete list no longer has. */
  readonly deletedBot?: string;
};

export type BotAction =
  | { readonly action: "create"; readonly name: string }
  | { readonly action: "host"; readonly supervisorId: string }
  | { readonly action: "unhost"; readonly supervisorId: string }
  | { readonly action: "move"; readonly supervisorId: string; readonly to: string };

/** What an action answered. `notes` are what the backend says was not done or was lost. */
export type BotOutcome =
  | { readonly ok: true; readonly notes: readonly BotTrouble[]; readonly botId: string | null }
  | { readonly ok: false; readonly error: BotTrouble };

export type BotMachine = { readonly id: string; readonly label: string };

/** What a bot's own panel counts: agents running, and how much waits for the owner. */
export type BotWork = { readonly running: number; readonly waiting: number };

/** The counts of a bot's panel, by the panel's own rules; null while its supervisor is off. */
export function botWorkOf(snapshot: PanelSnapshot, nowMs: number): BotWork | null {
  if (snapshot.setupRequired) return null;
  const view = buildPanelView(snapshot, { nowMs });
  return { running: view.runningCount, waiting: needsYouCount(view) };
}

export interface BotDirectory {
  /** Null when this backend has no supervisor bots. */
  list(): Promise<BotsView | null>;
  run(action: BotAction): Promise<BotOutcome>;
  /** Machines a bot can be moved to, the answering one included. */
  machines(): Promise<readonly BotMachine[]>;
  /** What `bot`'s panel counts now, read where the bot runs; null when it cannot be read. */
  work(bot: SupervisorBot): Promise<BotWork | null>;
  /** Calls `onChange` when the list may have changed; returns the unsubscribe. */
  subscribe(onChange: () => void): () => void;
}

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

function text(value: unknown): string | null {
  return typeof value === "string" && value ? value : null;
}

export function botTrouble(value: unknown): BotTrouble | null {
  const raw = record(value);
  const code = text(raw?.code);
  return raw && code ? { code, message: text(raw.message) ?? code } : null;
}

function parseBot(value: unknown): SupervisorBot | null {
  const raw = record(value);
  const id = text(raw?.supervisorId);
  if (!raw || !id) return null;
  const holder = record(raw.holder);
  const machineId = text(holder?.machineId);
  return {
    id,
    name: text(raw.name) ?? id,
    holder: machineId ? { machineId, label: text(holder?.label) } : null,
    hostedBy: Array.isArray(raw.hostedBy) ? raw.hostedBy.filter((entry): entry is string => typeof entry === "string") : [],
    hostedHere: raw.hostedHere === true,
    deleted: raw.state === "deleted",
    warning: botTrouble(raw.warning),
  };
}

export function parseBotsView(value: unknown): BotsView | null {
  const raw = record(value);
  if (!raw || !Array.isArray(raw.bots)) return null;
  const bots = raw.bots.map(parseBot).filter((bot): bot is SupervisorBot => bot !== null);
  if (bots.length === 0) return null;
  return {
    machineId: text(raw.machineId),
    hostedBot: text(raw.hostedBot),
    bots,
    registryError: botTrouble(raw.registryError),
    settingsError: botTrouble(raw.settingsError),
  };
}

/** The outcome of an action's answer: the backend's `reason`, `handover` and `warning` are notes. */
export function botOutcomeOf(value: unknown): BotOutcome {
  const raw = record(value) ?? {};
  const notes = [raw.reason, raw.handover, raw.warning]
    .map(botTrouble)
    .filter((note): note is BotTrouble => note !== null);
  return { ok: true, notes, botId: text(record(raw.bot)?.supervisorId) };
}

/** The bot a view shows: the chosen one while the list has it, else what this machine hosts. */
export function shownBot(view: BotsView, selected: string | null): SupervisorBot {
  const byId = (id: string | null) => (id ? view.bots.find((bot) => bot.id === id) : undefined);
  return byId(selected) ?? byId(view.hostedBot) ?? byId(DEFAULT_BOT_ID) ?? view.bots[0];
}

/** Whether another machine than the answering one holds `bot`. */
export function heldElsewhere(view: BotsView, bot: SupervisorBot): boolean {
  return bot.holder !== null && bot.holder.machineId !== view.machineId;
}

export function holderLabel(bot: SupervisorBot): string {
  return bot.holder?.label || bot.holder?.machineId || "another machine";
}

/** Where `bot` is and whether it runs, in one line. `here` names the answering machine. */
export function botPlace(view: BotsView, bot: SupervisorBot, here: string, machines: readonly BotMachine[] = []): string {
  if (bot.deleted) return "Deleted from the account";
  if (heldElsewhere(view, bot)) {
    const elsewhere = `Runs on ${holderLabel(bot)}`;
    return bot.hostedHere ? `${elsewhere}. Standing by on ${here}` : elsewhere;
  }
  if (bot.holder) return bot.hostedHere ? `Runs on ${here}` : `Still held by ${here}, not hosted`;
  if (bot.hostedHere) {
    return view.registryError ? `Hosted on ${here}` : `Hosted on ${here}, not started`;
  }
  const hosts = bot.hostedBy
    .filter((id) => id !== view.machineId)
    .map((id) => machines.find((machine) => machine.id === id)?.label ?? id);
  if (hosts.length > 0) return `Hosted on ${hosts.join(", ")}, not running`;
  return "No machine hosts it";
}

const selectionListeners = new Set<() => void>();

export function readSelectedBot(): string | null {
  try {
    return globalThis.localStorage?.getItem(SUPERVISOR_BOT_STORAGE_KEY) || null;
  } catch {
    // Storage the browser forbids: nothing is remembered.
    return null;
  }
}

let memorySelection: string | null | undefined;

// Read when used: the key is imported, and modules that mock storage keys load this one.
const rememberedKey = () => `${SUPERVISOR_BOT_STORAGE_KEY}.last`;

function rememberedBot(id: string): SupervisorBot | null {
  try {
    const bot = JSON.parse(globalThis.localStorage?.getItem(rememberedKey()) ?? "null") as SupervisorBot | null;
    return bot?.id === id ? bot : null;
  } catch {
    return null;
  }
}

function rememberBot(bot: SupervisorBot): void {
  try {
    globalThis.localStorage?.setItem(rememberedKey(), JSON.stringify(bot));
  } catch {
    // Storage the browser forbids: only the id of the choice is kept.
  }
}

/**
 * The view to show for `selected`. A list that could not be read in full never moves the panel to
 * another bot: the chosen one stays, as last known. Only a complete list without it may drop it,
 * and then `deletedBot` says which one was dropped.
 */
export function settledView(view: BotsView | null, readFailed: string | null, selected: string | null, readBeforeChoice = false): BotsView | null {
  const trouble = readFailed
    ? { code: "BOT_LIST_UNREADABLE", message: readFailed }
    : (view?.registryError ?? view?.settingsError ?? null);
  if (!selected) return view;
  const listed = view?.bots.find((bot) => bot.id === selected);
  const last = rememberedBot(selected);
  // A list asked for before the choice was made cannot say the chosen bot is gone.
  const unconfirmed = view !== null && !listed && readBeforeChoice;
  if (!trouble && !unconfirmed) {
    if (listed) rememberBot(listed);
    if (view && listed && replacedBot?.id === selected) return { ...view, deletedBot: replacedBot.name };
    return view && !listed ? { ...view, deletedBot: last?.name ?? selected } : view;
  }
  if (listed && (listed.hostedHere || listed.holder || !last?.holder)) return view;
  if (!view && !last && selected === DEFAULT_BOT_ID) return view;
  const kept: SupervisorBot = last
    ? { ...last, hostedHere: listed?.hostedHere ?? last.hostedHere }
    : (listed ?? { id: selected, name: selected, holder: null, hostedBy: [], hostedHere: false, deleted: false, warning: null });
  const base: BotsView = view ?? { machineId: null, bots: [], hostedBot: null, registryError: trouble, settingsError: null };
  return { ...base, bots: [...base.bots.filter((bot) => bot.id !== selected), kept] };
}

/** The deleted bot that `selectBot` replaced, told while its replacement is the chosen one. */
let replacedBot: { readonly id: string; readonly name: string } | null = null;

/** Counts choices, so a list can tell whether it was asked for before the current one. */
let choices = 0;

export function selectBot(id: string, replaced?: string): void {
  choices += 1;
  replacedBot = replaced ? { id, name: replaced } : null;
  memorySelection = id;
  try {
    globalThis.localStorage?.setItem(SUPERVISOR_BOT_STORAGE_KEY, id);
  } catch {
    // Storage the browser forbids: the choice lasts until the page is left.
  }
  for (const listener of selectionListeners) listener();
}

/** The switcher's dialog and last outcome. Kept outside the views: choosing or hosting a bot remounts them. */
export type BotDialog = {
  readonly open: boolean;
  readonly busy: boolean;
  readonly report: { readonly failed: boolean; readonly notes: readonly BotTrouble[] } | null;
};
const CLOSED_DIALOG: BotDialog = { open: false, busy: false, report: null };
let dialog = CLOSED_DIALOG;
const dialogListeners = new Set<() => void>();

export function setBotDialog(next: Partial<BotDialog>): void {
  dialog = { ...dialog, ...next };
  for (const listener of dialogListeners) listener();
}

export function useBotDialog(): BotDialog {
  return useSyncExternalStore(
    (listener) => {
      dialogListeners.add(listener);
      return () => void dialogListeners.delete(listener);
    },
    () => dialog,
    () => dialog,
  );
}

export function resetSelectedBotForTest(): void {
  memorySelection = undefined;
  replacedBot = null;
  dialog = CLOSED_DIALOG;
}

function selectionSnapshot(): string | null {
  return memorySelection !== undefined ? memorySelection : readSelectedBot();
}

function subscribeSelection(listener: () => void) {
  selectionListeners.add(listener);
  return () => void selectionListeners.delete(listener);
}

export function useSelectedBot(): string | null {
  return useSyncExternalStore(subscribeSelection, selectionSnapshot, selectionSnapshot);
}

/** How often the open bot list reads the counts again. */
const BOT_WORK_REFRESH_MS = 5_000;

/**
 * The counts of every bot that runs somewhere, read while `open`. A bot has no entry until its
 * own panel answered, and loses it when a read fails or the bot moves: a count is true or absent.
 */
export function useBotWork(open: boolean, view: BotsView, directory: BotDirectory): ReadonlyMap<string, BotWork> {
  const [work, setWork] = useState<ReadonlyMap<string, BotWork>>(new Map());
  const bots = useRef(view.bots);
  bots.current = view.bots;
  const running = (bot: SupervisorBot) => !bot.deleted && (bot.hostedHere || bot.holder !== null);
  const places = view.bots.filter(running).map((bot) => `${bot.id}@${bot.holder?.machineId ?? ""}`).join("\n");
  useEffect(() => {
    setWork(new Map());
    if (!open) return;
    let disposed = false;
    const timers = new Map<string, ReturnType<typeof setTimeout>>();
    const follow = async (bot: SupervisorBot) => {
      const counts = await directory.work(bot).catch(() => null);
      if (disposed) return;
      setWork((current) => {
        const next = new Map(current);
        if (counts) next.set(bot.id, counts);
        else next.delete(bot.id);
        return next;
      });
      timers.set(bot.id, setTimeout(() => void follow(bot), BOT_WORK_REFRESH_MS));
    };
    for (const bot of bots.current.filter(running)) void follow(bot);
    return () => {
      disposed = true;
      timers.forEach((timer) => clearTimeout(timer));
    };
  }, [open, places, directory]);
  return work;
}

export type SupervisorBots = {
  /** Null before the first answer, and for a backend without bots. */
  readonly view: BotsView | null;
  readonly loading: boolean;
  /** Whether `directory` itself answered with a list; false while `view` is only what is remembered. */
  readonly read: boolean;
  /** Failed reads of `directory` since its last answer. */
  readonly failures: number;
  readonly reload: () => void;
};

/** The bot list of `directory`, read again whenever it says so. Only the newest read lands. */
export function useSupervisorBots(directory: BotDirectory | null): SupervisorBots {
  const [state, setState] = useState<{ directory: BotDirectory | null; view: BotsView | null; loading: boolean; failed: string | null; failures: number; askedAt: number }>({
    directory,
    view: null,
    failed: null,
    failures: 0,
    askedAt: 0,
    loading: directory !== null,
  });
  const seq = useRef(0);
  const reload = useCallback(() => {
    const mine = (seq.current += 1);
    const askedAt = choices;
    if (!directory) {
      setState({ directory, view: null, loading: false, failed: null, failures: 0, askedAt });
      return;
    }
    directory.list().then(
      (view) => {
        if (seq.current === mine) setState({ directory, view, loading: false, failed: null, failures: 0, askedAt });
      },
      (error: unknown) => {
        // A failed read keeps what this same source answered before.
        if (seq.current !== mine) return;
        const failed = `The bot list could not be read: ${error instanceof Error ? error.message : String(error)}`;
        setState((current) => {
          const same = current.directory === directory;
          return { directory, view: same ? current.view : null, loading: false, failed, failures: (same ? current.failures : 0) + 1, askedAt: current.askedAt };
        });
      },
    );
  }, [directory]);
  useEffect(() => {
    reload();
    const stop = directory?.subscribe(reload);
    return () => {
      seq.current += 1;
      stop?.();
    };
  }, [directory, reload]);
  // Another machine's list is never shown as this one's while its first read is under way.
  const current = state.directory === directory;
  const loading = current ? state.loading : directory !== null;
  const selected = useSelectedBot();
  const listed = current ? state.view : null;
  const failed = current ? state.failed : null;
  const readBeforeChoice = state.askedAt < choices;
  const view = useMemo(() => (loading ? listed : settledView(listed, failed, selected, readBeforeChoice)), [loading, listed, failed, selected, readBeforeChoice]);
  return { view, loading, read: listed !== null, failures: current ? state.failures : 0, reload };
}
