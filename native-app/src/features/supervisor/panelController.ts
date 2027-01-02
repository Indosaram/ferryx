import {
  decodeBody,
  extractErrorCodes,
  isPrLane,
  normalizeSnapshot,
  parseJsonSafe,
  parsePanelFrame,
} from "./parsing";
import {
  DEFAULT_RECONNECT_RETRY_MS,
  HANDOVER_BACKOFF_STEP_MS,
  HANDOVER_RETRY_ATTEMPTS,
  HANDOVER_RETRY_CODES,
  MHC_NOT_RUNNING,
  SUPERVISOR_NOT_HOSTED,
  SUPERVISOR_OFFLINE,
  type Clock,
  type PanelActionResult,
  type PanelDecision,
  type PanelFrame,
  type PanelSnapshot,
  type PanelView,
  type SupervisorFetch,
  type SupervisorPanelDeps,
  type TimerHandle,
  type TranscriptPage,
  type UuidGenerator,
} from "./types";

export interface PanelScope {
  readonly enabled: boolean;
  readonly hostId: string | null;
  readonly fetchLike: SupervisorFetch | null;
  readonly decisionReply?: boolean;
}

export interface PanelControllerOptions {
  readonly clock: Clock;
  readonly uuid: UuidGenerator;
  readonly deps: SupervisorPanelDeps;
  readonly subscribeFrames?: (
    hostId: string,
    listener: (rawFrame: unknown) => void,
  ) => () => void;
  readonly reconnectIntervalMs?: number;
}

type PostOutcome =
  | { readonly kind: "ok"; readonly result: PanelActionResult }
  | { readonly kind: "handover"; readonly stored: boolean; readonly result: PanelActionResult }
  | { readonly kind: "starting"; readonly result: PanelActionResult }
  | { readonly kind: "unreachable"; readonly result: PanelActionResult }
  | { readonly kind: "terminal"; readonly result: PanelActionResult };

export class SupervisorPanelController {
  private scope: PanelScope = {
    enabled: false,
    hostId: null,
    fetchLike: null,
    decisionReply: false,
  };
  private view: PanelView = { state: { kind: "loading" }, prLane: null };
  private seq = 0;
  private prFrameSeq = 0;
  private inFlightFetch = false;
  private journal: PanelFrame[] = [];
  private unsubscribeBus: (() => void) | null = null;
  private reconnectTimer: TimerHandle | null = null;
  private readonly listeners = new Set<(view: PanelView) => void>();

  // Fixed Defect #5: prevent duplicate sends on double-tap.
  private readonly inFlightActions = new Set<string>();
  private inFlightConverse: Promise<PanelActionResult> | null = null;

  constructor(private readonly options: PanelControllerOptions) {}

  getView(): PanelView {
    return this.view;
  }

  subscribe(listener: (view: PanelView) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  dispose(): void {
    this.clearReconnectTimer();
    if (this.unsubscribeBus) {
      this.unsubscribeBus();
      this.unsubscribeBus = null;
    }
    this.seq += 1;
    this.listeners.clear();
  }

  setScope(nextScope: PanelScope): Promise<void> {
    const scopeChanged =
      this.scope.enabled !== nextScope.enabled ||
      this.scope.hostId !== nextScope.hostId ||
      this.scope.fetchLike !== nextScope.fetchLike;

    this.scope = nextScope;

    if (!scopeChanged) {
      return Promise.resolve();
    }

    this.clearReconnectTimer();
    if (this.unsubscribeBus) {
      this.unsubscribeBus();
      this.unsubscribeBus = null;
    }

    this.seq += 1;
    this.journal = [];
    this.inFlightFetch = false;

    if (!nextScope.enabled || !nextScope.hostId || !nextScope.fetchLike) {
      this.setView({ state: { kind: "loading" }, prLane: null });
      return Promise.resolve();
    }

    // Subscribe-before-fetch so frames arriving during initial read are journaled.
    if (this.options.subscribeFrames) {
      const boundHostId = nextScope.hostId;
      this.unsubscribeBus = this.options.subscribeFrames(boundHostId, (rawFrame) => {
        this.onRawFrame(rawFrame);
      });
    }

    this.setView({ state: { kind: "loading" }, prLane: null });
    return this.refresh();
  }

  async refresh(): Promise<void> {
    const { enabled, hostId, fetchLike } = this.scope;
    if (!enabled || !hostId || !fetchLike) {
      return;
    }

    const seq = ++this.seq;
    this.journal = [];
    this.inFlightFetch = true;

    const next = await this.fetchPanel(fetchLike);

    if (this.seq !== seq) {
      return;
    }

    this.inFlightFetch = false;
    const missed = this.journal;
    this.journal = [];

    if (next.kind === "ready") {
      const folded = missed.reduce<PanelSnapshot>(
        (acc, frame) => {
          if (frame.type === "panel.lanes" || frame.type === "panel.prs") {
            return acc;
          }
          return this.options.deps.applyPanelEvent(acc, frame);
        },
        next.snapshot,
      );

      let prLaneFromJournal = this.view.prLane;
      for (const frame of missed) {
        if (frame.type === "panel.prs") {
          prLaneFromJournal = frame.lane;
          this.prFrameSeq += 1;
        }
      }

      this.clearReconnectTimer();
      this.setView({
        state: { kind: "ready", snapshot: folded, lost: false },
        prLane: prLaneFromJournal,
      });

      const prSeqBeforeFetch = this.prFrameSeq;
      const lane = await this.fetchPrLane(fetchLike);
      // Fixed Defect #2: do not overwrite prLane if a newer refresh or live panel.prs frame arrived.
      if (this.seq !== seq || this.prFrameSeq !== prSeqBeforeFetch) {
        return;
      }
      this.setView({ state: this.view.state, prLane: lane });
      return;
    }

    if (next.kind === "unsupported") {
      // Fixed Defect #3: do not fetch PR lane on 404 unsupported panel.
      this.clearReconnectTimer();
      this.setView({ state: { kind: "unsupported" }, prLane: null });
      return;
    }

    // next.kind === "reconnecting"
    if (next.gone) {
      // Fixed Defect #4: clear stale prLane when bot is gone (409 SUPERVISOR_NOT_HOSTED).
      this.clearReconnectTimer();
      this.setView({ state: next, prLane: null });
      return;
    }

    if (this.view.state.kind === "ready") {
      this.setView({
        state: { kind: "ready", snapshot: this.view.state.snapshot, lost: true },
        prLane: this.view.prLane,
      });
      this.ensureReconnectTimer();
      return;
    }

    this.setView({ state: next, prLane: this.view.prLane });
    this.ensureReconnectTimer();
  }

  async fetchTranscript(cursor?: string): Promise<TranscriptPage> {
    const fetchLike = this.scope.fetchLike;
    if (!fetchLike) {
      throw new Error("transcript read failed (offline)");
    }
    const query = cursor !== undefined ? `?cursor=${encodeURIComponent(cursor)}` : "";
    const res = await fetchLike(`/api/v1/supervisor/transcript${query}`);
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`transcript read failed (${res.status})`);
    }
    const parsed = parseJsonSafe(decodeBody(res.body));
    const page = parsed.ok ? this.options.deps.parseTranscriptPage(parsed.value) : null;
    if (!page) {
      throw new Error("the transcript reply was not a transcript page");
    }
    return page;
  }

  setPaused(paused: boolean): Promise<PanelActionResult> {
    return this.runGuardedAction(`pause:${paused}`, () =>
      this.act("/api/v1/supervisor/pause", { paused }, false),
    );
  }

  setLanePaused(laneKey: string, paused: boolean): Promise<PanelActionResult> {
    return this.runGuardedAction(`lanePause:${laneKey}:${paused}`, () =>
      this.act("/api/v1/supervisor/pause", { laneKey, paused }, false),
    );
  }

  stop(sessionRef: string): Promise<PanelActionResult> {
    return this.runGuardedAction(`stop:${sessionRef}`, () =>
      this.act(`/api/v1/sessions/${encodeURIComponent(sessionRef)}/stop`, undefined, false),
    );
  }

  undo(actionId: string): Promise<PanelActionResult> {
    // Fixed Defect #1: encode actionId in URL path.
    return this.runGuardedAction(`undo:${actionId}`, () =>
      this.act(
        `/api/v1/supervisor/actions/${encodeURIComponent(actionId)}/undo`,
        undefined,
        false,
      ),
    );
  }

  turnOn(): Promise<PanelActionResult> {
    return this.runGuardedAction("turnOn", () =>
      this.act("/api/v1/supervisor/start", undefined, false),
    );
  }

  answer(decision: PanelDecision, optionIndex: number): Promise<PanelActionResult> {
    const key = `answer:${decision.sessionRef}:${decision.promptId}:${decision.screenRevision}`;
    return this.runGuardedAction(key, () =>
      this.act(
        `/api/v1/supervisor/decisions/${encodeURIComponent(decision.sessionRef)}/answer`,
        {
          promptId: decision.promptId,
          screenRevision: decision.screenRevision,
          optionIndex,
        },
        false,
      ),
    );
  }

  reply(decision: PanelDecision, customText: string): Promise<PanelActionResult> {
    if (this.scope.decisionReply !== true) {
      return Promise.resolve({
        ok: false,
        stale: false,
        message: "This computer doesn't support that yet. Update Ferryx on it.",
      });
    }
    const key = `reply:${decision.sessionRef}:${decision.promptId}:${decision.screenRevision}`;
    return this.runGuardedAction(key, () =>
      this.act(
        `/api/v1/supervisor/decisions/${encodeURIComponent(decision.sessionRef)}/answer`,
        {
          promptId: decision.promptId,
          screenRevision: decision.screenRevision,
          customText,
        },
        false,
      ),
    );
  }

  converse(
    text: string,
    mentions: readonly string[],
    explicitRequestId?: string,
  ): Promise<PanelActionResult> {
    // Fixed Defect #5: coalesce double-taps while a converse send is in flight.
    if (this.inFlightConverse) {
      return this.inFlightConverse;
    }
    const requestId = explicitRequestId ?? this.options.uuid.next();
    const pending = this.act(
      "/api/v1/supervisor/converse",
      { text, mentions: [...mentions], requestId },
      true,
    ).finally(() => {
      if (this.inFlightConverse === pending) {
        this.inFlightConverse = null;
      }
    });
    this.inFlightConverse = pending;
    return pending;
  }

  private async runGuardedAction(
    key: string,
    fn: () => Promise<PanelActionResult>,
  ): Promise<PanelActionResult> {
    if (this.inFlightActions.has(key)) {
      return {
        ok: false,
        stale: false,
        message: "Action already in progress.",
        code: "IN_FLIGHT",
      };
    }
    this.inFlightActions.add(key);
    try {
      return await fn();
    } finally {
      this.inFlightActions.delete(key);
    }
  }

  private async act(
    path: string,
    body: unknown,
    sameRequest: boolean,
  ): Promise<PanelActionResult> {
    const fetchLike = this.scope.fetchLike;
    if (!fetchLike) {
      return {
        ok: false,
        stale: false,
        message: this.options.deps.reconnectingText(),
        code: SUPERVISOR_OFFLINE,
      };
    }

    const result = await this.postThroughHandover(fetchLike, path, body, sameRequest);
    if (result.ok || result.stale) {
      await this.refresh();
    }
    return result;
  }

  private async postThroughHandover(
    fetchLike: SupervisorFetch,
    path: string,
    body: unknown,
    sameRequest: boolean,
  ): Promise<PanelActionResult> {
    let sawHandover = false;
    let sawStored = false;
    let lastResult: PanelActionResult = {
      ok: false,
      stale: false,
      message: "That didn't go through.",
    };

    for (let attempt = 1; attempt <= HANDOVER_RETRY_ATTEMPTS; attempt += 1) {
      const outcome = await this.postOnce(fetchLike, path, body);
      lastResult = outcome.result;

      if (outcome.kind === "ok" || outcome.kind === "terminal") {
        return outcome.result;
      }

      if (outcome.kind === "handover") {
        sawHandover = true;
        if (outcome.stored) {
          sawStored = true;
        }
      } else if (outcome.kind === "starting" || outcome.kind === "unreachable") {
        if (!sameRequest || !sawHandover) {
          return outcome.result;
        }
      }

      if (attempt < HANDOVER_RETRY_ATTEMPTS) {
        await this.delay(HANDOVER_BACKOFF_STEP_MS * attempt);
      }
    }

    if (sameRequest && sawStored) {
      return { ok: true };
    }
    return lastResult;
  }

  private async postOnce(
    fetchLike: SupervisorFetch,
    path: string,
    body: unknown,
  ): Promise<PostOutcome> {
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
      const text = decodeBody(res.body);

      if (res.status >= 200 && res.status < 300) {
        const reply = this.options.deps.parseConverseReply(text);
        return {
          kind: "ok",
          result: reply !== null ? { ok: true, reply } : { ok: true },
        };
      }

      if (res.status === 403) {
        return {
          kind: "terminal",
          result: {
            ok: false,
            stale: false,
            message: "This phone can only view the panel.",
          },
        };
      }

      if (res.status === 404) {
        return {
          kind: "terminal",
          result: {
            ok: false,
            stale: false,
            message: "This computer doesn't support that yet. Update Ferryx on it.",
          },
        };
      }

      if (res.status === 409) {
        return {
          kind: "terminal",
          result: {
            ok: false,
            stale: true,
            message: "That didn't go through.",
          },
        };
      }

      if (res.status === 503) {
        const parsed = parseJsonSafe(text);
        const codes = parsed.ok ? extractErrorCodes(parsed.value) : [];
        const matchedHandover = codes.find((c) => HANDOVER_RETRY_CODES.has(c));
        if (matchedHandover !== undefined) {
          return {
            kind: "handover",
            stored: matchedHandover === "SUPERVISOR_REPLY_HANDED_OVER",
            result: {
              ok: false,
              stale: false,
              message: "That didn't go through.",
              code: matchedHandover,
            },
          };
        }
        if (codes.includes(MHC_NOT_RUNNING)) {
          return {
            kind: "starting",
            result: {
              ok: false,
              stale: false,
              message: "That didn't go through.",
              code: MHC_NOT_RUNNING,
            },
          };
        }
      }

      if (res.status >= 500) {
        return {
          kind: "terminal",
          result: {
            ok: false,
            stale: false,
            message: "That didn't go through.",
            code: `HTTP_${res.status}`,
          },
        };
      }

      return {
        kind: "terminal",
        result: {
          ok: false,
          stale: false,
          message: "That didn't go through.",
        },
      };
    } catch {
      return {
        kind: "unreachable",
        result: {
          ok: false,
          stale: false,
          message: this.options.deps.reconnectingText(),
          code: SUPERVISOR_OFFLINE,
        },
      };
    }
  }

  private async fetchPanel(
    fetchLike: SupervisorFetch,
  ): Promise<
    | { readonly kind: "ready"; readonly snapshot: PanelSnapshot }
    | { readonly kind: "unsupported" }
    | { readonly kind: "reconnecting"; readonly gone?: boolean; readonly error?: unknown }
  > {
    try {
      const res = await fetchLike("/api/v1/supervisor/panel");
      const text = decodeBody(res.body);
      const parsed = parseJsonSafe(text);

      if (res.status === 404) {
        return { kind: "unsupported" };
      }

      if (res.status < 200 || res.status >= 300) {
        const rawError = parsed.ok ? parsed.value : undefined;
        if (
          res.status === 409 &&
          this.options.deps.botTrouble(rawError)?.code === SUPERVISOR_NOT_HOSTED
        ) {
          return { kind: "reconnecting", gone: true, error: rawError };
        }
        return {
          kind: "reconnecting",
          error: rawError ?? { code: `HTTP_${res.status}` },
        };
      }

      if (!parsed.ok) {
        return { kind: "reconnecting" };
      }

      const snapshot = normalizeSnapshot(parsed.value);
      if (!snapshot) {
        return { kind: "reconnecting" };
      }

      return { kind: "ready", snapshot };
    } catch {
      return { kind: "reconnecting" };
    }
  }

  private async fetchPrLane(fetchLike: SupervisorFetch): Promise<PrLane | null> {
    try {
      const res = await fetchLike("/api/v1/supervisor/prs");
      if (res.status < 200 || res.status >= 300) {
        return null;
      }
      const parsed = parseJsonSafe(decodeBody(res.body));
      if (!parsed.ok || !isPrLane(parsed.value)) {
        return null;
      }
      return parsed.value;
    } catch {
      return null;
    }
  }

  private onRawFrame(rawFrame: unknown): void {
    // Resync boundary triggers full refresh.
    if (
      typeof rawFrame === "object" &&
      rawFrame !== null &&
      "type" in rawFrame &&
      (rawFrame as { readonly type: unknown }).type === "inventoryInvalidated"
    ) {
      void this.refresh();
      return;
    }

    const frame = parsePanelFrame(rawFrame, this.options.deps.isLaneLifecycleModel);
    if (!frame || frame.type === "panel.lanes") {
      return;
    }

    if (this.inFlightFetch) {
      this.journal.push(frame);
      return;
    }

    if (frame.type === "panel.prs") {
      this.prFrameSeq += 1;
      this.setView({ state: this.view.state, prLane: frame.lane });
      return;
    }

    if (this.view.state.kind === "ready") {
      const nextSnapshot = this.options.deps.applyPanelEvent(this.view.state.snapshot, frame);
      this.setView({
        state: {
          kind: "ready",
          snapshot: nextSnapshot,
          lost: this.view.state.lost,
        },
        prLane: this.view.prLane,
      });
    }
  }

  private ensureReconnectTimer(): void {
    if (this.reconnectTimer !== null) {
      return;
    }
    const intervalMs = this.options.reconnectIntervalMs ?? DEFAULT_RECONNECT_RETRY_MS;
    this.reconnectTimer = this.options.clock.setInterval(() => {
      void this.refresh();
    }, intervalMs);
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) {
      this.options.clock.clearInterval(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private delay(ms: number): Promise<void> {
    return new Promise((resolve) => {
      this.options.clock.setTimeout(resolve, ms);
    });
  }

  private setView(next: PanelView): void {
    this.view = next;
    for (const listener of this.listeners) {
      listener(next);
    }
  }
}
