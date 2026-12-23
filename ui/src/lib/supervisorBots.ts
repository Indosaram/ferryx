// The account's supervisor bots: the list `GET /api/v1/supervisor/bots` (or the desktop's
// `cmd_supervisor_bots`) answers, which one a view shows, and the actions on them. Choosing a bot
// only changes what is shown; hosting and moving are the separate actions of `BotAction`.
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";

import { SUPERVISOR_BOT_STORAGE_KEY } from "./storageKeys";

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
};

export type BotAction =
  | { readonly action: "create"; readonly name: string }
  | { readonly action: "host"; readonly supervisorId: string }
  | { readonly action: "unhost" }
  | { readonly action: "move"; readonly supervisorId: string; readonly to: string };

/** What an action answered. `notes` are what the backend says was not done or was lost. */
export type BotOutcome =
  | { readonly ok: true; readonly notes: readonly BotTrouble[]; readonly botId: string | null }
  | { readonly ok: false; readonly error: BotTrouble };

export type BotMachine = { readonly id: string; readonly label: string };

export interface BotDirectory {
  /** Null when this backend has no supervisor bots. */
  list(): Promise<BotsView | null>;
  run(action: BotAction): Promise<BotOutcome>;
  /** Machines a bot can be moved to, the answering one included. */
  machines(): Promise<readonly BotMachine[]>;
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
    return bot.hostedHere ? `${elsewhere}. ${here} stands by` : elsewhere;
  }
  if (bot.holder) return bot.hostedHere ? `Runs on ${here}` : `${here} still holds it but does not host it`;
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

export function selectBot(id: string): void {
  memorySelection = id;
  try {
    globalThis.localStorage?.setItem(SUPERVISOR_BOT_STORAGE_KEY, id);
  } catch {
    // Storage the browser forbids: the choice lasts until the page is left.
  }
  for (const listener of selectionListeners) listener();
}

export function resetSelectedBotForTest(): void {
  memorySelection = undefined;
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

export type SupervisorBots = {
  /** Null before the first answer, and for a backend without bots. */
  readonly view: BotsView | null;
  /** True until the first answer. */
  readonly loading: boolean;
  readonly reload: () => void;
};

/** The bot list of `directory`, read again whenever it says so. Only the newest read lands. */
export function useSupervisorBots(directory: BotDirectory | null): SupervisorBots {
  const [state, setState] = useState<{ directory: BotDirectory | null; view: BotsView | null; loading: boolean }>({
    directory,
    view: null,
    loading: directory !== null,
  });
  const seq = useRef(0);
  const reload = useCallback(() => {
    const mine = (seq.current += 1);
    if (!directory) {
      setState({ directory, view: null, loading: false });
      return;
    }
    directory.list().then(
      (view) => {
        if (seq.current === mine) setState({ directory, view, loading: false });
      },
      () => {
        // A failed read keeps what this same source answered before.
        if (seq.current !== mine) return;
        setState((current) => ({ directory, view: current.directory === directory ? current.view : null, loading: false }));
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
  return { view: current ? state.view : null, loading: current ? state.loading : directory !== null, reload };
}
