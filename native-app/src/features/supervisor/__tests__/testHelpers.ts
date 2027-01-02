import {
  Clock,
  JsonObject,
  SupervisorApiExternalDeps,
  SupervisorEventFrame,
  SupervisorEventStream,
  SupervisorFetch,
  SupervisorHomeExternalDeps,
  SupervisorHttpRequestInit,
  SupervisorHttpResponse,
  SupervisorSnapshot,
  SupervisorStoreExternalDeps,
  TimerHandle,
  Unsubscribe,
} from "../types";

// ---------------------------------------------------------------------------
// Deterministic FakeClock (No Real Sleeps)
// ---------------------------------------------------------------------------

interface ScheduledTimer {
  readonly id: number;
  readonly fireAt: number;
  readonly callback: () => void;
}

export class FakeClock implements Clock {
  private currentMs: number;
  private nextId = 1;
  private timers = new Map<number, ScheduledTimer>();

  constructor(initialMs = 1_700_000_000_000) {
    this.currentMs = initialMs;
  }

  now(): number {
    return this.currentMs;
  }

  setTimeout(callback: () => void, delayMs: number): TimerHandle {
    const id = this.nextId++;
    this.timers.set(id, {
      id,
      fireAt: this.currentMs + Math.max(0, delayMs),
      callback,
    });
    return { id };
  }

  clearTimeout(handle: TimerHandle): void {
    this.timers.delete(handle.id);
  }

  pendingCount(): number {
    return this.timers.size;
  }

  advanceBy(ms: number): void {
    const target = this.currentMs + ms;
    while (true) {
      let next: ScheduledTimer | null = null;
      for (const timer of this.timers.values()) {
        if (timer.fireAt <= target) {
          if (!next || timer.fireAt < next.fireAt || (timer.fireAt === next.fireAt && timer.id < next.id)) {
            next = timer;
          }
        }
      }
      if (!next) {
        break;
      }
      this.timers.delete(next.id);
      this.currentMs = next.fireAt;
      next.callback();
    }
    this.currentMs = target;
  }
}

// ---------------------------------------------------------------------------
// Fake HTTP Response & Transport
// ---------------------------------------------------------------------------

export function jsonResponse(
  status: number,
  body: unknown,
): SupervisorHttpResponse {
  return {
    status,
    ok: status >= 200 && status < 300,
    text: () => Promise.resolve(body === undefined ? "" : JSON.stringify(body)),
  };
}

export function rawTextResponse(
  status: number,
  raw: string,
): SupervisorHttpResponse {
  return {
    status,
    ok: status >= 200 && status < 300,
    text: () => Promise.resolve(raw),
  };
}

export interface RecordedRequest {
  readonly path: string;
  readonly init?: SupervisorHttpRequestInit;
}

export class FakeTransport {
  readonly requests: RecordedRequest[] = [];
  private handlers: ((
    path: string,
    init?: SupervisorHttpRequestInit,
  ) => Promise<SupervisorHttpResponse>)[] = [];

  enqueueResponse(res: SupervisorHttpResponse): void {
    this.handlers.push(() => Promise.resolve(res));
  }

  enqueueError(err: unknown): void {
    this.handlers.push(() => Promise.reject(err));
  }

  enqueueHandler(
    fn: (
      path: string,
      init?: SupervisorHttpRequestInit,
    ) => Promise<SupervisorHttpResponse>,
  ): void {
    this.handlers.push(fn);
  }

  readonly fetch: SupervisorFetch = (path, init) => {
    this.requests.push({ path, init });
    const handler = this.handlers.shift();
    if (!handler) {
      return Promise.reject(new Error(`Unexpected request to ${path}`));
    }
    return handler(path, init);
  };
}

// ---------------------------------------------------------------------------
// Fake Event Stream
// ---------------------------------------------------------------------------

interface SubRecord {
  readonly machineId: string;
  readonly connectionId: string | null;
  readonly onFrame: (frame: SupervisorEventFrame) => void;
  active: boolean;
}

export class FakeEventStream implements SupervisorEventStream {
  readonly subscriptions: SubRecord[] = [];
  readonly events: string[] = [];

  subscribe(
    machineId: string,
    connectionId: string | null,
    onFrame: (frame: SupervisorEventFrame) => void,
  ): Unsubscribe {
    this.events.push(`subscribe:${machineId}:${connectionId ?? "null"}`);
    const record: SubRecord = {
      machineId,
      connectionId,
      onFrame,
      active: true,
    };
    this.subscriptions.push(record);
    return () => {
      if (record.active) {
        record.active = false;
        this.events.push(`unsubscribe:${machineId}:${connectionId ?? "null"}`);
      }
    };
  }

  emit(machineId: string, frame: SupervisorEventFrame): void {
    for (const sub of this.subscriptions) {
      if (sub.active && sub.machineId === machineId) {
        sub.onFrame(frame);
      }
    }
  }

  activeCount(machineId?: string): number {
    return this.subscriptions.filter(
      (s) => s.active && (machineId === undefined || s.machineId === machineId),
    ).length;
  }
}

// ---------------------------------------------------------------------------
// Test External Dependency Fixtures
// ---------------------------------------------------------------------------

export interface TestSnapshot extends SupervisorSnapshot {
  readonly version: number;
  readonly glowExpiryMs?: number | null;
}

export function createTestApiDeps(): SupervisorApiExternalDeps<
  TestSnapshot,
  JsonObject,
  JsonObject
> {
  return {
    normalizeSnapshot(raw: JsonObject): TestSnapshot {
      return {
        setupRequired: raw.setupRequired === true,
        paused: raw.paused === true,
        lanes: Array.isArray(raw.lanes)
          ? (raw.lanes as TestSnapshot["lanes"])
          : [],
        sessions: Array.isArray(raw.sessions)
          ? (raw.sessions as TestSnapshot["sessions"])
          : [],
        version: typeof raw.version === "number" ? raw.version : 1,
        glowExpiryMs:
          typeof raw.glowExpiryMs === "number" ? raw.glowExpiryMs : null,
      };
    },
    userFacingError({ code }) {
      return `ERR:${code}`;
    },
    isHostUnknownError({ code, message }) {
      return (
        code === "HOST_UNKNOWN" ||
        (typeof message === "string" && message.includes("unknown host"))
      );
    },
    setupStatusResult(body) {
      return (body ?? {}) as JsonObject;
    },
    parseAdoptAll(body) {
      return (body ?? {}) as JsonObject;
    },
    inboxAnswerRequest(askId, answer, requestId) {
      return {
        endpoint: "/api/v1/inbox/answer",
        body: { askId, answer, requestId },
      };
    },
  };
}

export function createTestStoreDeps(): SupervisorStoreExternalDeps<TestSnapshot> {
  return {
    nextSupervisionExpiry(snapshot, nowMs) {
      void nowMs;
      return snapshot.glowExpiryMs ?? null;
    },
  };
}

export function createTestHomeDeps(): SupervisorHomeExternalDeps & {
  readonly moodReports: {
    readonly moodId: string;
    readonly decisions: number;
    readonly handling: number;
  }[];
} {
  const moodReports: {
    readonly moodId: string;
    readonly decisions: number;
    readonly handling: number;
  }[] = [];

  return {
    moodReports,
    secretMetaFor(decision) {
      const askId = decision.askId;
      const requestId = decision.requestId;
      if (typeof askId === "string" && typeof requestId === "string") {
        return { askId, requestId };
      }
      return null;
    },
    needsYouCount(view) {
      return view.decisions.length + view.waitingRows.length;
    },
    clockTime(epochMs) {
      return `T${epochMs}`;
    },
    undoneNotice(summary) {
      return `Undid: ${summary}`;
    },
    nextSnoozeExpiry(sessions, nowMs) {
      let earliest: number | null = null;
      for (const s of sessions) {
        if (
          typeof s.snoozeUntilMs === "number" &&
          s.snoozeUntilMs > nowMs &&
          (earliest === null || s.snoozeUntilMs < earliest)
        ) {
          earliest = s.snoozeUntilMs;
        }
      }
      return earliest;
    },
    setSupervisorDecisions(moodId, decisions, handling) {
      moodReports.push({ moodId, decisions, handling });
    },
  };
}

export function flushMicrotasks(): Promise<void> {
  return new Promise((resolve) => {
    queueMicrotask(() => {
      queueMicrotask(resolve);
    });
  });
}
