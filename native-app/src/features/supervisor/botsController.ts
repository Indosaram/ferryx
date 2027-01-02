import { decodeBody, parseJsonSafe } from "./parsing";
import {
  BOT_LIST_PATIENCE_MS,
  BOT_LIST_RETRY_MAX_MS,
  BOT_LIST_RETRY_MS,
  DEFAULT_BOT_ID,
  OPERATION_OUTCOME_UNKNOWN,
  type BotAction,
  type BotActionResult,
  type BotRecord,
  type BotsView,
  type Clock,
  type MachineInfo,
  type PanelState,
  type PanelSnapshot,
  type SelectedBotStorage,
  type SupervisorBotsDeps,
  type SupervisorFetch,
  type TimerHandle,
} from "./types";

const scopedCache = new WeakMap<SupervisorFetch, Map<string, SupervisorFetch>>();

export function scopeSupervisorUrl(path: string, supervisorId: string): string {
  if (!path.startsWith("/api/v1/supervisor")) {
    return path;
  }
  if (
    path === "/api/v1/supervisor/bots" ||
    path.startsWith("/api/v1/supervisor/bots/") ||
    path.startsWith("/api/v1/supervisor/bots?")
  ) {
    return path;
  }
  const sep = path.includes("?") ? "&" : "?";
  return `${path}${sep}supervisorId=${encodeURIComponent(supervisorId)}`;
}

export function botScopedFetch(
  fetchLike: SupervisorFetch,
  supervisorId: string | null,
  routed: boolean,
): SupervisorFetch {
  if (!routed || !supervisorId) {
    return fetchLike;
  }
  let perFetch = scopedCache.get(fetchLike);
  if (!perFetch) {
    perFetch = new Map<string, SupervisorFetch>();
    scopedCache.set(fetchLike, perFetch);
  }
  const cached = perFetch.get(supervisorId);
  if (cached) {
    return cached;
  }
  const wrapped: SupervisorFetch = (path, init) =>
    fetchLike(scopeSupervisorUrl(path, supervisorId), init);
  perFetch.set(supervisorId, wrapped);
  return wrapped;
}

export function isMultiBotRouted(view: BotsView | null, wasRouted: boolean): boolean {
  if (!view) {
    return wasRouted;
  }
  if (view.registryError !== undefined && view.registryError !== null) {
    return true;
  }
  // Fixed Defect #6: guard empty `view.bots` array instead of indexing `view.bots[0].id`.
  // CHECK: Confirm whether `view.bots.length === 0` should set `routed = false` or `true`.
  if (view.bots.length === 0) {
    return false;
  }
  return view.bots.length > 1 || view.bots[0]?.id !== DEFAULT_BOT_ID;
}

export function selectListingMachine(params: {
  readonly machines: readonly MachineInfo[];
  readonly connectedIds: ReadonlySet<string>;
  readonly stickyListedBy: string | null;
  readonly holderId: string | null;
  readonly failedLists: ReadonlySet<string>;
}): string | null {
  const { machines, connectedIds, stickyListedBy, holderId, failedLists } = params;

  // Fixed Defect #8: deduplicate candidate machine IDs while preserving priority order.
  const orderedCandidates: string[] = [];
  const seen = new Set<string>();
  const add = (id: string | null | undefined): void => {
    if (id && connectedIds.has(id) && !seen.has(id)) {
      seen.add(id);
      orderedCandidates.push(id);
    }
  };

  add(stickyListedBy);
  add(holderId);
  for (const m of machines) {
    if (m.state === "ok") {
      add(m.machineId);
    }
  }
  for (const m of machines) {
    if (m.state === "error" || m.state === "offline") {
      add(m.machineId);
    }
  }
  for (const m of machines) {
    add(m.machineId);
  }

  if (orderedCandidates.length === 0) {
    return null;
  }

  const nonFailed = orderedCandidates.find((id) => !failedLists.has(id));
  return nonFailed ?? orderedCandidates[0] ?? null;
}

export function selectServingMachine(params: {
  readonly bot: BotRecord | null;
  readonly listedBy: string | null;
  readonly connectedIds: ReadonlySet<string>;
}): string | null {
  const { bot, listedBy, connectedIds } = params;
  if (!bot || bot.deleted === true) {
    return null;
  }
  if (bot.holder) {
    return connectedIds.has(bot.holder.machineId) ? bot.holder.machineId : null;
  }
  if (bot.hostedHere === true && listedBy !== null && connectedIds.has(listedBy)) {
    return listedBy;
  }
  return bot.hostedBy.find((id) => connectedIds.has(id)) ?? null;
}

export function computePanelOverride(params: {
  readonly routed: boolean;
  readonly view: BotsView | null;
  readonly bot: BotRecord | null;
  readonly servingMachineId: string | null;
  readonly deps: Pick<SupervisorBotsDeps, "botPlace" | "emptyPanelSnapshot">;
}): PanelState | null {
  const { routed, view, bot, servingMachineId, deps } = params;
  if (!routed) {
    return null;
  }
  if (!view) {
    return { kind: "loading" };
  }
  const outOfReach = servingMachineId === null;
  if (!outOfReach) {
    return null;
  }
  const unhosted =
    bot !== null &&
    !bot.holder &&
    (bot.deleted === true || bot.hostedBy.length === 0);

  if (unhosted && bot) {
    return {
      kind: "unhosted",
      message: `${bot.name}: ${deps.botPlace(bot)}. Open the bot list to host it.`,
    };
  }
  if (bot?.holder) {
    return {
      kind: "ready",
      snapshot: { ...deps.emptyPanelSnapshot(), setupRequired: false },
      lost: false,
    };
  }
  return { kind: "reconnecting" };
}

export function computeUnsettled(params: {
  readonly linking: boolean;
  readonly read: boolean;
  readonly listless: boolean;
}): PanelState | null {
  if (params.read || params.listless) {
    return null;
  }
  if (params.linking) {
    return { kind: "loading" };
  }
  return { kind: "reconnecting" };
}

export function computeChatMachines(params: {
  readonly view: BotsView | null;
  readonly bot: BotRecord | null;
  readonly servingId: string | null;
  readonly allMachineIds: readonly string[];
}): readonly string[] {
  const { view, bot, servingId, allMachineIds } = params;
  if (!view || view.registryError || !bot) {
    return allMachineIds;
  }
  const allowed = new Set<string>(bot.hostedBy);
  if (servingId) {
    allowed.add(servingId);
  }
  if (bot.holder?.machineId) {
    allowed.add(bot.holder.machineId);
  }
  return allMachineIds.filter((id) => allowed.has(id));
}

export interface BotsControllerState {
  readonly view: BotsView | null;
  readonly selectedBotId: string | null;
  readonly routed: boolean;
  readonly listedBy: string | null;
  readonly servingMachineId: string | null;
  readonly read: boolean;
  readonly listless: boolean;
  readonly linking: boolean;
  readonly panelOverride: PanelState | null;
  readonly unsettled: PanelState | null;
  readonly chatMachines: readonly string[];
}

export interface BotsControllerOptions {
  readonly clock: Clock;
  readonly deps: SupervisorBotsDeps;
  readonly selectedBotStorage?: SelectedBotStorage;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly subscribeAllFrames?: (listener: (rawFrame: unknown) => void) => () => void;
}

export class SupervisorBotsController {
  private machines: readonly MachineInfo[] = [];
  private connectedIds: ReadonlySet<string> = new Set();
  private holderId: string | null = null;

  private view: BotsView | null = null;
  private wasRouted = false;
  private selectedBotId: string | null;
  private stickyListedBy: string | null = null;
  private readonly failedLists = new Set<string>();
  private read = false;
  private listless = false;
  private linking = false;
  private retryRounds = 0;
  private loadSeq = 0;

  private patienceTimer: TimerHandle | null = null;
  private retryTimer: TimerHandle | null = null;
  private unsubscribeBus: (() => void) | null = null;
  private readonly listeners = new Set<(state: BotsControllerState) => void>();

  constructor(private readonly options: BotsControllerOptions) {
    this.selectedBotId = options.selectedBotStorage?.getSelectedBotId() ?? null;
    if (options.subscribeAllFrames) {
      this.unsubscribeBus = options.subscribeAllFrames((frame) => {
        if (
          this.options.deps.isSupervisorChangedFrame(frame) ||
          this.options.deps.isResyncBoundaryFrame(frame)
        ) {
          void this.reload();
        }
      });
    }
  }

  getState(): BotsControllerState {
    const routed = isMultiBotRouted(this.view, this.wasRouted);
    const listedBy = selectListingMachine({
      machines: this.machines,
      connectedIds: this.connectedIds,
      stickyListedBy: this.stickyListedBy,
      holderId: this.holderId,
      failedLists: this.failedLists,
    });
    const bot = this.resolveSelectedBot();
    const servingMachineId = selectServingMachine({
      bot,
      listedBy,
      connectedIds: this.connectedIds,
    });
    const panelOverride = computePanelOverride({
      routed,
      view: this.view,
      bot,
      servingMachineId,
      deps: this.options.deps,
    });
    const unsettled = computeUnsettled({
      linking: this.linking,
      read: this.read,
      listless: this.listless,
    });
    const chatMachines = computeChatMachines({
      view: this.view,
      bot,
      servingId: servingMachineId,
      allMachineIds: this.machines.map((m) => m.machineId),
    });

    return {
      view: this.view,
      selectedBotId: this.selectedBotId,
      routed,
      listedBy,
      servingMachineId,
      read: this.read,
      listless: this.listless,
      linking: this.linking,
      panelOverride,
      unsettled,
      chatMachines,
    };
  }

  subscribe(listener: (state: BotsControllerState) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  updateTopology(params: {
    readonly machines: readonly MachineInfo[];
    readonly connectedIds: ReadonlySet<string>;
    readonly holderId: string | null;
  }): void {
    this.machines = params.machines;
    this.connectedIds = params.connectedIds;
    this.holderId = params.holderId;
    this.emit();
  }

  selectBot(botId: string | null): void {
    this.selectedBotId = botId;
    this.options.selectedBotStorage?.setSelectedBotId(botId);
    this.emit();
  }

  async reload(): Promise<void> {
    this.clearTimers();
    const seq = ++this.loadSeq;

    const listedBy = selectListingMachine({
      machines: this.machines,
      connectedIds: this.connectedIds,
      stickyListedBy: this.stickyListedBy,
      holderId: this.holderId,
      failedLists: this.failedLists,
    });

    if (!listedBy) {
      this.linking = false;
      this.emit();
      this.scheduleRetry();
      return;
    }

    const fetchLike = this.options.fetchFor(listedBy);
    if (!fetchLike) {
      this.failedLists.add(listedBy);
      this.linking = false;
      this.emit();
      this.scheduleRetry();
      return;
    }

    // Fixed Defect #7: state transitions happen inside controller methods, never during render.
    this.stickyListedBy = listedBy;
    this.linking = true;
    this.emit();

    // First-list failover patience: after 8s, mark listedBy failed and try another machine.
    if (!this.read) {
      this.patienceTimer = this.options.clock.setTimeout(() => {
        if (this.loadSeq !== seq || this.read) {
          return;
        }
        this.failedLists.add(listedBy);
        void this.reload();
      }, BOT_LIST_PATIENCE_MS);
    }

    try {
      const nextView = await this.list(fetchLike);
      if (this.loadSeq !== seq) {
        return;
      }
      this.clearTimers();
      this.linking = false;

      if (nextView === null) {
        // 404: computer does not support multi-bot list.
        this.listless = true;
        this.read = false;
        this.emit();
        return;
      }

      this.view = nextView;
      this.wasRouted = isMultiBotRouted(nextView, this.wasRouted);
      this.read = true;
      this.listless = false;
      this.failedLists.delete(listedBy);
      if (this.failedLists.size === 0) {
        this.retryRounds = 0;
      }
      this.emit();
    } catch {
      if (this.loadSeq !== seq) {
        return;
      }
      this.clearTimers();
      this.linking = false;
      this.failedLists.add(listedBy);
      this.emit();
      this.scheduleRetry();
    }
  }

  async list(fetchLike: SupervisorFetch): Promise<BotsView | null> {
    const res = await fetchLike("/api/v1/supervisor/bots");
    if (res.status === 404) {
      return null;
    }
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`supervisor bot list failed (${res.status})`);
    }
    const parsed = parseJsonSafe(decodeBody(res.body));
    const view = parsed.ok ? this.options.deps.parseBotsView(parsed.value) : null;
    if (!view) {
      throw new Error(`supervisor bot list failed (${res.status})`);
    }
    return view;
  }

  async executeAction(
    machineId: string,
    action: BotAction,
  ): Promise<BotActionResult> {
    const fetchLike = this.options.fetchFor(machineId);
    if (!fetchLike) {
      return {
        ok: false,
        error: {
          code: OPERATION_OUTCOME_UNKNOWN,
          message: "That isn't confirmed yet. Check the list before trying again.",
        },
      };
    }

    let path: string;
    let body: unknown;

    switch (action.kind) {
      case "create":
        path = "/api/v1/supervisor/bots";
        body = { name: action.name };
        break;
      case "unhost":
        path = "/api/v1/supervisor/bots/unhost";
        body = { supervisorId: action.supervisorId };
        break;
      case "host":
        path = `/api/v1/supervisor/bots/${encodeURIComponent(action.supervisorId)}/host`;
        body = undefined;
        break;
      case "move":
        path = `/api/v1/supervisor/bots/${encodeURIComponent(action.supervisorId)}/move`;
        body = { to: action.to };
        break;
    }

    try {
      const init =
        body !== undefined
          ? {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(body),
            }
          : { method: "POST" };

      const res = await fetchLike(path, init);
      if (res.status >= 200 && res.status < 300) {
        return { ok: true };
      }
      const parsed = parseJsonSafe(decodeBody(res.body));
      const trouble = parsed.ok ? this.options.deps.botTrouble(parsed.value) : null;
      return {
        ok: false,
        error: trouble ?? {
          code: `HTTP_${res.status}`,
          message: "That didn't go through.",
        },
      };
    } catch {
      return {
        ok: false,
        error: {
          code: OPERATION_OUTCOME_UNKNOWN,
          message: "That isn't confirmed yet. Check the list before trying again.",
        },
      };
    }
  }

  async fetchBotWork(bot: BotRecord): Promise<PanelSnapshot | null> {
    const servingId = selectServingMachine({
      bot,
      listedBy: this.stickyListedBy,
      connectedIds: this.connectedIds,
    });
    if (!servingId) {
      return null;
    }
    const fetchLike = this.options.fetchFor(servingId);
    if (!fetchLike) {
      return null;
    }
    try {
      const res = await fetchLike(
        `/api/v1/supervisor/panel?supervisorId=${encodeURIComponent(bot.id)}`,
      );
      if (res.status < 200 || res.status >= 300) {
        return null;
      }
      const parsed = parseJsonSafe(decodeBody(res.body));
      if (!parsed.ok) {
        return null;
      }
      const rec = parsed.value as Partial<PanelSnapshot>;
      if (
        !Array.isArray(rec.decisions) ||
        !Array.isArray(rec.handling) ||
        !Array.isArray(rec.sessions) ||
        !Array.isArray(rec.log)
      ) {
        return null;
      }
      return {
        decisions: rec.decisions,
        handling: rec.handling,
        sessions: rec.sessions,
        log: rec.log,
        rules: Array.isArray(rec.rules) ? rec.rules : [],
        paused: rec.paused === true,
        setupRequired: rec.setupRequired === true,
      };
    } catch {
      return null;
    }
  }

  dispose(): void {
    this.clearTimers();
    if (this.unsubscribeBus) {
      this.unsubscribeBus();
      this.unsubscribeBus = null;
    }
    this.loadSeq += 1;
    this.listeners.clear();
  }

  private resolveSelectedBot(): BotRecord | null {
    if (!this.view || this.view.bots.length === 0) {
      return null;
    }
    if (this.selectedBotId) {
      const match = this.view.bots.find((b) => b.id === this.selectedBotId);
      if (match) {
        return match;
      }
    }
    return this.view.bots[0] ?? null;
  }

  private scheduleRetry(): void {
    const delayMs = Math.min(
      BOT_LIST_RETRY_MS * 2 ** this.retryRounds,
      BOT_LIST_RETRY_MAX_MS,
    );
    this.retryRounds += 1;
    this.retryTimer = this.options.clock.setTimeout(() => {
      this.retryTimer = null;
      void this.reload();
    }, delayMs);
  }

  private clearTimers(): void {
    if (this.patienceTimer !== null) {
      this.options.clock.clearTimeout(this.patienceTimer);
      this.patienceTimer = null;
    }
    if (this.retryTimer !== null) {
      this.options.clock.clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
  }

  private emit(): void {
    const snapshot = this.getState();
    for (const listener of this.listeners) {
      listener(snapshot);
    }
  }
}
