// Supervisor chat from the phone, routed across the account's machines: every op goes to the
// lease holder (following a `409 SUPERVISOR_STANDBY` that names another holder). When the holder
// cannot be reached, a send goes to the first reachable standby, whose daemon queues it in its
// outbox (`202 queued`); that standby also answers the outbox and memory routes. Thread reads
// and creation stay holder-only, so they fail with the holder's error.
import { useEffect, useMemo, useRef, useState } from "react";

import {
  CHAT_OFFLINE,
  SUPERVISOR_STANDBY,
  chatEventTouchesThread,
  createSupervisorChatClient,
  phoneChatTransport,
  type ChatAnswer,
  type ChatError,
  type ChatEvent,
  type ChatOp,
  type ChatResult,
  type SupervisorChatClient,
  type SupervisorChatTransport,
} from "../../lib/supervisorChat";
import type { SupervisorBotSummary } from "../../components/supervisorChat/BotRosterRail";
import type { SupervisorFetch } from "../remoteSupervisor";
import type { PhoneChatInputs } from "./PhoneChatPanel";

/** Reads `/api/v1/supervisor/bots` from a reachable machine into normalized roster rows. */
export async function fetchSupervisorBots(fetchFn: SupervisorFetch): Promise<readonly SupervisorBotSummary[]> {
  const response = await fetchFn("/api/v1/supervisor/bots");
  if (response.status < 200 || response.status >= 300) return [];
  const text = typeof response.body === "string" ? response.body : new TextDecoder().decode(response.body);
  let data: { bots?: readonly Partial<SupervisorBotSummary>[] };
  try {
    data = JSON.parse(text) as { bots?: readonly Partial<SupervisorBotSummary>[] };
  } catch {
    return [];
  }
  if (!Array.isArray(data.bots)) return [];
  return data.bots
    .filter((entry): entry is Partial<SupervisorBotSummary> & { supervisorId: string; name: string } =>
      typeof entry?.supervisorId === "string" && typeof entry?.name === "string",
    )
    .map((entry) => ({
      supervisorId: entry.supervisorId,
      name: entry.name,
      holder: entry.holder ?? null,
      hostedBy: entry.hostedBy,
      hostedHere: entry.hostedHere,
      state: entry.state,
      hostLabel: entry.hostLabel ?? entry.holder?.label ?? entry.holder?.machineId ?? null,
      reachable: entry.reachable ?? true,
      runningCount: typeof entry.runningCount === "number" ? entry.runningCount : 0,
      waitingCount: typeof entry.waitingCount === "number" ? entry.waitingCount : 0,
    }));
}

/** Ops a reachable standby answers while the holder is unreachable. */
const STANDBY_OPS: ReadonlySet<ChatOp["op"]> = new Set(["sendTurn", "outboxList", "outboxDiscard", "queryMemories", "putMemory", "forgetMemory"]);

export type ChatMachine = { readonly machineId: string; readonly label: string };

export type PhoneChatRoute = {
  /** The machine holding the supervisor lease, or null before any names one. */
  readonly holder: ChatMachine | null;
  /** False once a holder call found it unreachable; true again on its next answer. */
  readonly holderReachable: boolean;
  /** The standby holding queued sends while the holder is unreachable. */
  readonly queueMachine: ChatMachine | null;
  /** Queued sends on `queueMachine`. */
  readonly queued: number;
};

export type RoutedChatTransport = SupervisorChatTransport & {
  route(): PhoneChatRoute;
  /** Calls `onChange` after every route change; returns the unsubscribe. */
  onRouteChange(onChange: () => void): () => void;
  /** Re-reads the inputs (new machines, a new holder) and tells the route listeners. */
  refresh(): void;
};

/** A failure that says the machine was not reached, as opposed to a refusal it gave. */
function unreachable(error: ChatError): boolean {
  return error.code === CHAT_OFFLINE || error.status === 502 || error.status === 504;
}

function failure(code: string, message: string): ChatResult<never> {
  return { ok: false, error: { code, message, status: null, holderMachineId: null, holderLabel: null } };
}

/** `source` may be a getter so one transport (and its route) outlives new input objects. */
export function createRoutedChatTransport(source: PhoneChatInputs | (() => PhoneChatInputs)): RoutedChatTransport {
  const inputs = typeof source === "function" ? source : () => source;
  const cache = new Map<string, { fetch: SupervisorFetch; transport: SupervisorChatTransport }>();
  const listeners = new Set<() => void>();
  // A 409 SUPERVISOR_STANDBY moves the holder until the inputs name a different one.
  let redirect: { readonly from: string | null; readonly to: string; readonly label: string | null } | null = null;
  const holderNow = () => {
    const named = inputs().holderMachineId;
    return redirect && redirect.from === named ? redirect.to : named;
  };
  let holderReachable = true;
  let queueMachineId: string | null = null;
  let queued = 0;
  let snapshot: PhoneChatRoute | null = null;

  const labelOf = (machineId: string) => inputs().machines.find((machine) => machine.machineId === machineId)?.label ?? null;
  const machine = (machineId: string | null, hint: string | null = null): ChatMachine | null =>
    machineId ? { machineId, label: labelOf(machineId) ?? hint ?? "your computer" } : null;
  const holderMachine = () => {
    const holderId = holderNow();
    return machine(holderId, redirect?.to === holderId ? redirect.label : null);
  };
  const changed = () => {
    snapshot = null;
    for (const listener of [...listeners]) listener();
  };
  const update = (next: { holderReachable?: boolean; queueMachineId?: string | null; queued?: number }) => {
    const reach = next.holderReachable ?? holderReachable;
    const queue = next.queueMachineId === undefined ? queueMachineId : next.queueMachineId;
    const count = next.queued ?? queued;
    if (reach === holderReachable && queue === queueMachineId && count === queued) return;
    holderReachable = reach;
    queueMachineId = queue;
    queued = count;
    changed();
  };

  const transportFor = (machineId: string): SupervisorChatTransport | null => {
    const fetch = inputs().fetchFor(machineId);
    if (!fetch) return null;
    const cached = cache.get(machineId);
    if (cached?.fetch === fetch) return cached.transport;
    const transport = phoneChatTransport({ fetch, machineId, bus: inputs().bus });
    cache.set(machineId, { fetch, transport });
    return transport;
  };
  const standbys = () => {
    const holderId = holderNow();
    return inputs().machines.flatMap((entry) => {
      if (entry.machineId === holderId || entry.state === "not-connected") return [];
      const transport = transportFor(entry.machineId);
      return transport ? [{ machineId: entry.machineId, transport }] : [];
    });
  };

  const refreshQueue = async (machineId: string, transport: SupervisorChatTransport) => {
    const list = await transport.run({ op: "outboxList" });
    if (list.ok && queueMachineId === machineId) {
      update({ queued: list.value.entries.filter((entry) => entry.state === "queued").length });
    }
  };
  const observe = (event: ChatEvent) => {
    if (event.kind === "outboxChanged" && event.machineId === queueMachineId) update({ queued: event.queued });
  };

  const onHolder = async <O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>> | null> => {
    const holderId = holderNow();
    if (!holderId) return null;
    const transport = transportFor(holderId);
    if (!transport) return null;
    let result = await transport.run(op);
    if (!result.ok && result.error.code === SUPERVISOR_STANDBY && result.error.holderMachineId && result.error.holderMachineId !== holderId) {
      const named = transportFor(result.error.holderMachineId);
      if (named) {
        redirect = { from: inputs().holderMachineId, to: result.error.holderMachineId, label: result.error.holderLabel };
        changed();
        result = await named.run(op);
      }
    }
    return result;
  };

  const run = async <O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> => {
    const answer = await onHolder(op);
    if (answer && (answer.ok || !unreachable(answer.error))) {
      update({ holderReachable: true, queueMachineId: null, queued: 0 });
      return answer;
    }
    update({ holderReachable: false });
    const holderError: ChatResult<ChatAnswer<O>> =
      answer ?? failure(CHAT_OFFLINE, `${holderMachine()?.label ?? "The supervisor's computer"} is unreachable`);
    if (!STANDBY_OPS.has(op.op)) return holderError;
    let last = holderError;
    for (const standby of standbys()) {
      const result = await standby.transport.run(op);
      if (!result.ok && unreachable(result.error)) {
        last = result;
        continue;
      }
      // An older Ferryx has no such route: it queues nothing, so it is not the one to wait on.
      if (!result.ok && result.error.status === 404 && op.op !== "outboxDiscard" && op.op !== "forgetMemory") continue;
      if (queueMachineId !== standby.machineId) update({ queueMachineId: standby.machineId, queued: 0 });
      const value = result.ok ? (result.value as unknown as { status?: unknown }) : null;
      if (op.op === "sendTurn" && value?.status === "queued") update({ queued: queued + 1 });
      if (op.op === "outboxList" && result.ok) {
        const { entries } = result.value as unknown as ChatAnswer<{ op: "outboxList" }>;
        update({ queued: entries.filter((entry) => entry.state === "queued").length });
      } else if (op.op === "sendTurn" || op.op === "outboxDiscard") {
        void refreshQueue(standby.machineId, standby.transport);
      }
      return result;
    }
    return last;
  };

  /** The holder and every reachable standby: chat and outbox events can come from any of them. */
  const sources = () => {
    const holderId = holderNow();
    const holder = holderId ? transportFor(holderId) : null;
    return [...(holder ? [holder] : []), ...standbys().map((standby) => standby.transport)];
  };

  const currentRoute = (): PhoneChatRoute => {
    snapshot ??= { holder: holderMachine(), holderReachable, queueMachine: machine(queueMachineId), queued };
    return snapshot;
  };

  return {
    kind: "phone",
    run,
    subscribe(handler) {
      const stops = sources().map((transport) =>
        transport.subscribe((event) => {
          observe(event);
          handler(event);
        }),
      );
      return () => stops.forEach((stop) => stop());
    },
    watchThread(threadId, onChange) {
      // The holder's watch also polls while it sends no frames; a standby only tells about its queue.
      const holderId = holderNow();
      const holder = holderId ? transportFor(holderId) : null;
      const stops = holder ? [holder.watchThread(threadId, onChange)] : [];
      for (const standby of standbys()) {
        stops.push(
          standby.transport.subscribe((event) => {
            observe(event);
            if (chatEventTouchesThread(event, threadId)) onChange();
          }),
        );
      }
      return () => stops.forEach((stop) => stop());
    },
    route: currentRoute,
    onRouteChange(onChange) {
      listeners.add(onChange);
      return () => {
        listeners.delete(onChange);
      };
    },
    refresh() {
      const before = snapshot;
      snapshot = null;
      const after = currentRoute();
      const same =
        before !== null &&
        before.holder?.machineId === after.holder?.machineId &&
        before.holder?.label === after.holder?.label &&
        before.queueMachine?.label === after.queueMachine?.label;
      if (same) snapshot = before;
      else changed();
    },
  };
}

export type PhoneChatRouting = PhoneChatRoute & { readonly client: SupervisorChatClient };

/** The routed chat client for the phone panel and the route the passive pill names. */
export function usePhoneChatTransport(chat: PhoneChatInputs): PhoneChatRouting {
  const inputs = useRef(chat);
  inputs.current = chat;
  // One transport per panel: the route it learned (an unreachable holder, the queue) survives a
  // new machines list; a new holder or tunnel only refreshes it.
  const [transport] = useState(() => createRoutedChatTransport(() => inputs.current));
  const client = useMemo(() => createSupervisorChatClient(transport), [transport]);
  const [route, setRoute] = useState(() => transport.route());
  useEffect(() => transport.onRouteChange(() => setRoute(transport.route())), [transport]);
  useEffect(() => {
    transport.refresh();
    // New machines may bring the holder back: one read finds out, and the chat reloads on its answer.
    if (!transport.route().holderReachable) void transport.run({ op: "listHarnesses" });
    // Hears every source machine's events (outbox counts stay live) until the machines change.
    return transport.subscribe(() => {});
  }, [transport, chat.machines, chat.holderMachineId, chat.fetchFor, chat.bus]);
  return { ...route, client };
}
