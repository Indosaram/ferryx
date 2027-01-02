import { createPublisher, createPointerReader, type Inventory, type PointerState, resolveRestore } from "./continuity";
import { ConnectionError } from "./faults";
import { faultRank, noticeFor } from "./notices";
import type { Phase } from "./machine";
import { deferred, fakeNetwork, SESSION, settle } from "./testing/fakes";
import type { ContinuityPointer, FaultCode } from "./types";

const at = (phase: Phase, ms = 0, kind: "account" | "paired" = "account") => noticeFor({ phase }, ms, { kind, name: "Mac" });
const stopped = (code: FaultCode): Phase => ({ name: "stopped", fault: { code } });

describe("what a person sees", () => {
  test("a break shows nothing for 2.5 seconds, then a spinner, then that it takes long", () => {
    const phase: Phase = { name: "connecting" };
    expect(at(phase, 2_499)).toEqual({ kind: "none" });
    expect(at(phase, 2_500)).toEqual({ kind: "working", label: "Reconnecting to Mac" });
    expect(at(phase, 10_000)).toMatchObject({ kind: "working", slow: expect.stringContaining("asleep") });
  });

  test.each<[FaultCode, string[]]>([
    ["UNAUTHORIZED", ["signIn"]],
    ["ACCOUNT_MISMATCH", ["signIn"]],
    ["MACHINE_KEY_CHANGED", ["signIn"]],
    ["MISSING_MACHINE", ["signIn"]],
    ["REPAIR_REQUIRED", ["signIn"]],
    ["UPDATE_REQUIRED", ["restart"]],
    ["DIRECT_ROUTE_UNAVAILABLE", ["restart", "useRelay"]],
    ["PLAN_LIMIT", []],
  ])("%s is said at once, in words", (code, actions) => {
    const notice = at(stopped(code));
    expect(notice).toMatchObject({ kind: "fault", actions });
    expect(JSON.stringify(notice)).not.toContain(code);
  });

  test("a key of this phone that cannot be read is said at once, and stays said during the next attempt", () => {
    const fault = { code: "ATTACH_STORE_FAILED" } as const;
    const notice = at({ name: "retrying", fault });
    expect(notice).toMatchObject({ kind: "fault", actions: ["restart"], message: expect.stringContaining("on this phone") });
    expect(at({ name: "connecting", after: fault })).toEqual(notice);
    expect(at({ name: "connecting", after: { code: "TRANSPORT_ERROR" } })).toEqual({ kind: "none" });
  });

  test("an offline computer is said at once without a spinner, and stays said while the phone goes on trying", () => {
    const fault = { code: "MACHINE_OFFLINE" } as const;
    const notice = at({ name: "retrying", fault });
    expect(notice).toMatchObject({ kind: "fault", actions: ["restart"], message: expect.stringContaining("Mac is offline") });
    expect(at({ name: "connecting", after: fault }, 600_000)).toEqual(notice);
  });

  test.each<FaultCode>(["TRANSPORT_ERROR", "RATE_LIMITED"])("after 10 seconds of %s the spinner gives way to a sentence", (code) => {
    expect(at({ name: "retrying", fault: { code } }, 2_500)).toMatchObject({ kind: "working" });
    const notice = at({ name: "retrying", fault: { code } }, 10_000);
    expect(notice).toMatchObject({ kind: "fault", actions: ["restart"], message: expect.stringContaining("keeps trying") });
    expect(at({ name: "connecting", after: { code } }, 10_000)).toEqual(notice);
  });

  test("a phone without a network says so instead of turning for ever", () => {
    const phase: Phase = { name: "paused", reason: "network" };
    expect(at(phase, 2_499)).toEqual({ kind: "none" });
    expect(at(phase, 2_500)).toMatchObject({ kind: "fault", actions: [], message: expect.stringContaining("This phone is offline") });
  });

  test("only replacing a stored pairing asks for a confirmation", () => {
    expect(at(stopped("REPAIR_REQUIRED"), 0, "paired")).toHaveProperty("confirm");
    expect(at(stopped("REPAIR_REQUIRED"))).not.toHaveProperty("confirm");
  });

  test("of several faults the one that needs the person comes first", () => {
    expect((["MACHINE_OFFLINE", "PLAN_LIMIT", "UNAUTHORIZED"] as const).toSorted((a, b) => faultRank(a) - faultRank(b))[0]).toBe("UNAUTHORIZED");
  });
});

const TARGET = { machineId: "m", workspaceId: "w", worktreeSlug: null, sessionId: "s" };
const pointer = (revision: number): ContinuityPointer => ({ ...TARGET, revision });

describe("publishing the chosen session", () => {
  function setup() {
    let session = SESSION;
    const writes: { revision: number; signal: AbortSignal; done: ReturnType<typeof deferred<ContinuityPointer>> }[] = [];
    let server = 4;
    const publisher = createPublisher({
      session: () => session,
      read: async () => pointer(server),
      write(_session, revision, _target, signal) {
        const done = deferred<ContinuityPointer>();
        writes.push({ revision, signal, done });
        return done.promise;
      },
    });
    return { publisher, writes, signIn: (token: string) => void (session = { ...SESSION, token }), server: (next: number) => void (server = next) };
  }

  test("builds on the revision at the time of the pick", async () => {
    const t = setup();
    const pick = t.publisher.begin();
    await settle();
    t.server(9);
    const result = pick.publish(TARGET);
    await settle();
    expect(t.writes[0]!.revision).toBe(4);
    t.writes[0]!.done.resolve(pointer(5));
    expect(await result).toBe("published");
    expect(await pick.publish(TARGET)).toBe("superseded");
  });

  test("a second pick builds on this phone's own write, and never on another phone's", async () => {
    const t = setup();
    const first = t.publisher.begin().publish(TARGET);
    await settle();
    const second = t.publisher.begin().publish(TARGET);
    await settle();
    t.writes[0]!.done.resolve(pointer(5));
    await settle();
    expect(t.writes[1]!.revision).toBe(5);
    t.writes[1]!.done.reject(new ConnectionError("CONFLICT", "x", 409));
    expect([await first, await second]).toEqual(["superseded", "newer-elsewhere"]);
  });

  test("nothing is published for an account that was left", async () => {
    const t = setup();
    const pick = t.publisher.begin();
    t.signIn("account-2");
    expect(await pick.publish(TARGET)).toBe("superseded");
    expect(t.writes).toEqual([]);
  });
});

describe("finding the last session", () => {
  const known: PointerState = { kind: "known", pointer: pointer(1) };
  const inventory = (computer: Partial<NonNullable<ReturnType<Inventory["computer"]>>> | null, over: Partial<Inventory> = {}): Inventory => ({
    loaded: true,
    failed: false,
    computer: () => computer && { online: true, state: "ready", hasWorktree: () => true, sessions: { running: () => null, complete: true }, ...computer },
    ...over,
  });

  test.each<[string, PointerState, Inventory]>([
    ["absent", { kind: "known", pointer: null }, inventory({})],
    ["network-error", { kind: "failed" }, inventory({})],
    ["loading", known, inventory({}, { loaded: false })],
    ["machine-unknown", known, inventory(null)],
    ["machine-offline", known, inventory({ online: false })],
    ["grant-missing", known, inventory({ state: "refused" })],
    ["worktree-gone", known, inventory({ hasWorktree: () => false })],
    ["network-error", known, inventory({ sessions: undefined })],
    ["inventory-incomplete", known, inventory({ sessions: { running: () => null, complete: false } })],
    ["session-gone", known, inventory({})],
  ])("%s", (kind, state, given) => {
    expect(resolveRestore(state, given)).toEqual({ kind });
  });

  test("a running session is opened with its epoch", () => {
    const given = inventory({ sessions: { running: () => ({ daemonEpoch: "7" }), complete: false } });
    expect(resolveRestore(known, given)).toEqual({ kind: "session-alive", target: TARGET, running: { daemonEpoch: "7" } });
  });

  test("a failed read is repeated when the network returns", async () => {
    const network = fakeNetwork();
    const states: string[] = [];
    const answers: (ContinuityPointer | Error)[] = [new Error("x"), pointer(2)];
    const reader = createPointerReader(
      {
        network: network.port,
        session: () => SESSION,
        async read() {
          const answer = answers.shift();
          if (answer instanceof Error) throw answer;
          return answer ?? null;
        },
        write: async () => pointer(1),
      },
      (state) => states.push(state.kind),
    );
    await reader.read();
    network.change(true);
    await settle();
    network.change(true);
    expect(states).toEqual(["loading", "failed", "loading", "known"]);
    reader.dispose();
  });
});
