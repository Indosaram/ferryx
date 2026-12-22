import { mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { NotificationCoordinator } from "./notificationCoordinator";
import { shouldNotifyForSession } from "./notificationLeader";
import { DEFAULT_NOTIFICATION_SETTINGS } from "./notificationSettings";
import type { DispatchNotificationArgs, DispatchNotificationResult, NotificationTarget } from "./types";

// Emits NDJSON traces of two real coordinators (windows w1 = primary, w2) for
// specs/NotificationDeliveryTrace.tla. Every input is recorded before it is applied and every
// effect by the fake binding the coordinator calls, so the trace is the call order itself.

vi.mock("./tauri", () => ({
  dispatchNotification: vi.fn(),
  playNotificationSound: vi.fn(),
  requestNotificationPermission: vi.fn(() => Promise.resolve({ granted: true })),
  getNotificationPermissionStatus: vi.fn(() => Promise.resolve({ authorization: "authorized" })),
  withdrawNotification: vi.fn(() => Promise.resolve()),
}));

const { dispatchNotification, playNotificationSound } = await import("./tauri");
const dispatchMock = vi.mocked(dispatchNotification);
const soundMock = vi.mocked(playNotificationSound);

type WindowLabel = "w1" | "w2";
type Pane = "p1" | "p2";
type Group = "needsYou" | "unread" | "working" | "seen";

const WINDOWS: readonly WindowLabel[] = ["w1", "w2"];
const PRIMARY: WindowLabel = "w1";
// Must match Owner in NotificationDeliveryTrace.tla: p1 lives in w2's store, p2 in no window's.
const OWNER: Record<Pane, WindowLabel | "none"> = { p1: "w2", p2: "none" };
const STATE_WORD: Record<Group, string> = { needsYou: "waiting", unread: "done", working: "working", seen: "done" };
const BASE_MS = 1_000_000;

type TraceEvent = Record<string, string | number | boolean>;

/** Drains the microtask queue: every coordinator chain step is promise-chained, never timer-driven. */
async function flush(): Promise<void> {
  for (let i = 0; i < 64; i += 1) await Promise.resolve();
}

function traceOutDir(): string {
  const dir = process.env.FERRYX_TRACE_OUT_DIR ?? join(tmpdir(), "ferryx-notification-traces");
  mkdirSync(dir, { recursive: true });
  return dir;
}

function writeNdjson(name: string, events: readonly TraceEvent[]): string {
  const path = join(traceOutDir(), name);
  const body = events.map((event, index) => JSON.stringify({ step: index + 1, ...event })).join("\n");
  writeFileSync(path, `${body}\n`);
  return path;
}

function attribution(target: NotificationTarget | undefined): { window: WindowLabel; pane: Pane } {
  if (!target) throw new Error("every traced notification carries a target");
  return { window: target.workspaceId.replace(/^ws-/, "") as WindowLabel, pane: target.sessionId as Pane };
}

class Harness {
  readonly events: TraceEvent[] = [];
  readonly focused: Record<WindowLabel, boolean> = { w1: false, w2: false };
  readonly coordinators: Record<WindowLabel, NotificationCoordinator>;
  private unpairedSounds = 0;
  private holdNextDispatch = false;
  private readonly sentBy = new Map<string, number>();
  private readonly held = new Map<string, () => void>();

  constructor() {
    dispatchMock.mockImplementation((args: DispatchNotificationArgs) => this.recordDispatch(args));
    soundMock.mockImplementation(() => {
      // The sound is attributed to the dispatch notify() raises right after it.
      this.unpairedSounds += 1;
      return Promise.resolve({ played: true });
    });
    const make = (label: WindowLabel) =>
      new NotificationCoordinator({
        isWindowFocused: () => this.focused[label],
        isNotificationLeader: (event) => {
          const owner = OWNER[event.backendSessionId as Pane];
          return shouldNotifyForSession({
            ownsSession: owner === label,
            isPrimary: label === PRIMARY,
            claimedByOtherWindow: owner !== "none" && owner !== label,
          });
        },
        getSettings: () => ({ ...DEFAULT_NOTIFICATION_SETTINGS, terminalBell: true }),
        withdrawNotification: (target) => {
          this.events.push({ event: "withdraw", ...attribution(target) });
          return Promise.resolve();
        },
      });
    this.coordinators = { w1: make("w1"), w2: make("w2") };
  }

  get pendingSounds(): number {
    return this.unpairedSounds;
  }

  private recordDispatch(args: DispatchNotificationArgs): Promise<DispatchNotificationResult> {
    const { window, pane } = attribution(args.target);
    if (this.unpairedSounds > 0) {
      this.unpairedSounds -= 1;
      this.events.push({ event: "sound", window, pane });
    }
    const key = `${window}:${pane}`;
    const n = (this.sentBy.get(key) ?? 0) + 1;
    this.sentBy.set(key, n);
    const held = this.holdNextDispatch;
    this.holdNextDispatch = false;
    this.events.push({
      event: "dispatch",
      window,
      pane,
      source: args.source === "terminal-bell" ? "bell" : "agent",
      held,
    });
    if (!held) return Promise.resolve({ submitted: true });
    return new Promise((resolve) => {
      this.held.set(`${key}:${n}`, () => resolve({ submitted: true }));
    });
  }

  holdNext(): void {
    this.holdNextDispatch = true;
  }

  async advance(ms: number): Promise<void> {
    this.events.push({ event: "advance", now: Date.now() + ms - BASE_MS });
    await vi.advanceTimersByTimeAsync(ms);
    await flush();
  }

  async focus(window: WindowLabel, focused: boolean): Promise<void> {
    this.events.push({ event: "focus", window, focused });
    this.focused[window] = focused;
    await flush();
  }

  async frame(pane: Pane, group: Group, suppressed = false): Promise<void> {
    this.events.push({ event: "frame", pane, group, suppressed });
    for (const window of WINDOWS) {
      this.coordinators[window].handleAgentStateChange({
        workspaceId: `ws-${window}`,
        sessionId: pane,
        backendSessionId: pane,
        group,
        nextState: STATE_WORD[group],
        notificationSuppressed: suppressed,
      });
    }
    await flush();
  }

  async bell(pane: Pane): Promise<void> {
    this.events.push({ event: "bell", pane });
    for (const window of WINDOWS) {
      this.coordinators[window].handleTerminalBell({
        workspaceId: `ws-${window}`,
        sessionId: pane,
        backendSessionId: pane,
      });
    }
    await flush();
  }

  async ack(window: WindowLabel, pane: Pane): Promise<void> {
    this.events.push({ event: "ack", window, pane });
    this.coordinators[window].withdrawForSession(`ws-${window}`, pane);
    await flush();
  }

  async resolve(window: WindowLabel, pane: Pane, n: number): Promise<void> {
    const release = this.held.get(`${window}:${pane}:${n}`);
    if (!release) throw new Error(`no held dispatch ${window}:${pane}:${n}`);
    this.held.delete(`${window}:${pane}:${n}`);
    this.events.push({ event: "resolve", window, pane, n });
    release();
    await flush();
  }

  dispose(): void {
    for (const window of WINDOWS) this.coordinators[window].dispose();
  }
}

function count(events: readonly TraceEvent[], match: TraceEvent): number {
  return events.filter((event) => Object.entries(match).every(([key, value]) => event[key] === value)).length;
}

function withDuplicatedFirst(events: readonly TraceEvent[], kind: string): TraceEvent[] {
  const index = events.findIndex((event) => event.event === kind);
  if (index < 0) throw new Error(`no ${kind} event to duplicate`);
  return [...events.slice(0, index + 1), { ...events[index] }, ...events.slice(index + 1)];
}

function withoutFirst(events: readonly TraceEvent[], kind: string): TraceEvent[] {
  const index = events.findIndex((event) => event.event === kind);
  if (index < 0) throw new Error(`no ${kind} event to drop`);
  return [...events.slice(0, index), ...events.slice(index + 1)];
}

describe("notification delivery trace export", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(BASE_MS));
    dispatchMock.mockReset();
    soundMock.mockReset();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("drives two windows through edges, settles, bells and withdraw chains", async () => {
    const h = new Harness();
    await h.advance(0);

    // p1 belongs to w2: only w2 notifies, both windows recall when it leaves attention.
    await h.frame("p1", "needsYou");
    await h.advance(0);
    await h.frame("p1", "working");

    // p2 is unclaimed: the primary window notifies. A bell 500 ms before the agent's done is the
    // same completion, so the done edge stays silent.
    await h.bell("p2");
    await h.advance(500);
    await h.frame("p2", "unread");
    await h.advance(2000);
    await h.frame("p2", "seen");

    // A done edge waits out the settle window; a bell inside it is suppressed.
    await h.frame("p2", "unread");
    await h.advance(500);
    await h.bell("p2");
    await h.advance(1500);
    // The same group again never notifies.
    await h.frame("p2", "unread");

    // A focused window raises nothing; acknowledging recalls the banner.
    await h.focus("w1", true);
    await h.frame("p2", "needsYou");
    await h.ack("w1", "p2");
    await h.focus("w1", false);

    // A recall queued behind an in-flight dispatch is dropped once a newer dispatch is counted.
    h.holdNext();
    await h.frame("p1", "needsYou");
    await h.frame("p1", "working");
    await h.frame("p1", "needsYou");
    await h.resolve("w2", "p1", 2);

    // A restored, suppressed episode raises nothing.
    await h.frame("p1", "working");
    await h.frame("p1", "unread", true);
    await h.frame("p1", "seen");

    // Leaving attention inside the settle window cancels the pending banner.
    await h.frame("p1", "unread");
    await h.advance(1000);
    await h.frame("p1", "working");
    await h.advance(2000);

    // Focus at fire time suppresses the settled banner.
    await h.frame("p1", "unread");
    await h.focus("w2", true);
    await h.advance(2000);
    await h.focus("w2", false);

    await h.frame("p1", "working");
    await h.frame("p1", "unread");
    await h.advance(500);
    await h.frame("p1", "needsYou");

    // Bell throttle, then a bell 1000 ms later notifies again, then a done edge right after a
    // bell stays silent.
    await h.frame("p2", "working");
    await h.bell("p2");
    await h.advance(500);
    await h.bell("p2");
    await h.advance(1000);
    await h.bell("p2");
    await h.frame("p2", "unread");
    h.dispose();

    const events = h.events;
    expect(h.pendingSounds).toBe(0);
    expect(count(events, { event: "dispatch" })).toBe(8);
    expect(count(events, { event: "sound" })).toBe(8);
    // SingleNotifier: the owner notifies for p1, the primary for the unclaimed p2.
    expect(count(events, { event: "dispatch", window: "w1", pane: "p1" })).toBe(0);
    expect(count(events, { event: "dispatch", window: "w2", pane: "p2" })).toBe(0);
    expect(count(events, { event: "dispatch", window: "w2", pane: "p1" })).toBe(4);
    expect(count(events, { event: "dispatch", window: "w1", pane: "p2", source: "bell" })).toBe(3);
    expect(count(events, { event: "dispatch", window: "w1", pane: "p2", source: "agent" })).toBe(1);
    // Every recall reaches the binding at request time, a held dispatch notwithstanding.
    expect(count(events, { event: "withdraw", window: "w2", pane: "p1" })).toBe(6);
    expect(count(events, { event: "withdraw", window: "w1", pane: "p1" })).toBe(6);
    expect(count(events, { event: "withdraw" })).toBe(17);

    const valid = writeNdjson("notification_coordinator.valid.ndjson", events);
    // Mutations TLC must reject: a second banner for one edge, and a recall that never left.
    const doubled = writeNdjson(
      "notification_coordinator.negative_double_dispatch.ndjson",
      withDuplicatedFirst(events, "dispatch"),
    );
    const dropped = writeNdjson(
      "notification_coordinator.negative_dropped_withdraw.ndjson",
      withoutFirst(events, "withdraw"),
    );
    expect([valid, doubled, dropped].every((path) => path.endsWith(".ndjson"))).toBe(true);
  });
});
