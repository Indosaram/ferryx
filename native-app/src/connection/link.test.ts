import { ConnectionError, faultOf } from "./faults";
import { createLink } from "./link";
import { retryDelayMs } from "./machine";
import { deferred, fakeAccess, fakeApp, fakeConnection, fakeNetwork, manualClock, SESSION, settle } from "./testing/fakes";
import type { LiveConnection } from "./types";

function setup({ usesAccount = true, identity = "ready" as "ready" | "importing" } = {}) {
  const clock = manualClock();
  const network = fakeNetwork();
  const app = fakeApp();
  const access = fakeAccess({ identity });
  const attempts: (ReturnType<typeof deferred<LiveConnection>> & { signal: AbortSignal })[] = [];
  const link = createLink(
    (signal) => {
      const attempt = { ...deferred<LiveConnection>(), signal };
      attempts.push(attempt);
      return attempt.promise;
    },
    usesAccount,
    { clock, network: network.port, app: app.port, access: access.port, random: () => 0, warn: () => {} },
  );
  const phase = () => link.state().phase;
  /** Answers the newest attempt with a connection. */
  const connect = async () => {
    const fake = fakeConnection();
    attempts.at(-1)!.resolve(fake.connection);
    await settle();
    return fake;
  };
  const fail = async (code: string, status?: number, retryAfter?: number) => {
    attempts.at(-1)!.reject(new ConnectionError(code, "x", status, retryAfter));
    await settle();
  };
  return { clock, network, app, access, attempts, link, phase, connect, fail };
}

describe("opening", () => {
  test("nothing is dialed until someone wants the computer and the phone's identity is there", async () => {
    const t = setup({ identity: "importing" });
    expect(t.phase().name).toBe("idle");
    t.link.want();
    expect(t.phase()).toEqual({ name: "paused", reason: "identity" });
    expect(t.attempts).toHaveLength(0);
    t.access.identityReady();
    expect(t.attempts).toHaveLength(1);
    await t.connect();
    expect(t.phase().name).toBe("connected");
  });

  test("two reconnects at once are one attempt", async () => {
    const t = setup();
    t.link.want();
    t.link.restart();
    t.link.restart();
    t.network.change(true);
    t.app.show(true);
    expect(t.attempts).toHaveLength(1);
  });

  test("a released computer is closed, and a late connection of it too", async () => {
    const t = setup();
    t.link.want();
    t.link.release();
    expect(t.attempts[0]!.signal.aborted).toBe(true);
    const late = await t.connect();
    expect(late.connection.closes).toBe(1);
    expect(t.phase().name).toBe("idle");
  });
});

describe("failing and recovering", () => {
  test("a computer that does not answer is tried again after 3, 6, 12, 24 and then 30 seconds", async () => {
    const t = setup();
    t.link.want();
    for (const [index, wait] of [3_000, 6_000, 12_000, 24_000, 30_000, 30_000].entries()) {
      await t.fail("MACHINE_OFFLINE", 409);
      expect(t.phase()).toMatchObject({ name: "retrying", fault: { code: "MACHINE_OFFLINE" } });
      t.clock.advance(wait - 1);
      expect(t.attempts).toHaveLength(index + 1);
      t.clock.advance(1);
      expect(t.attempts).toHaveLength(index + 2);
    }
    await t.connect();
    expect(t.phase().name).toBe("connected");
  });

  test("the server's Retry-After is kept, up to five minutes", () => {
    expect(retryDelayMs(0, { retryAfterSeconds: 42 })).toBe(42_000);
    expect(retryDelayMs(4, { retryAfterSeconds: 1 })).toBe(30_000);
    expect(retryDelayMs(0, { retryAfterSeconds: 90_000 })).toBe(300_000);
  });

  test.each([
    ["MACHINE_KEY_CHANGED", undefined, "MACHINE_KEY_CHANGED"],
    ["MACHINE_NOT_FOUND", 404, "MISSING_MACHINE"],
    ["PLAN_LIMIT_REACHED", 402, "PLAN_LIMIT"],
    ["REMOTE_SUSPENDED", 403, "PLAN_LIMIT"],
    ["SOMETHING_NEW", 403, "ACCOUNT_MISMATCH"],
    ["UNAUTHENTICATED", undefined, "REPAIR_REQUIRED"],
    ["E2E_UNSUPPORTED", 404, "UPDATE_REQUIRED"],
    ["DIRECT_ROUTE_UNAVAILABLE", undefined, "DIRECT_ROUTE_UNAVAILABLE"],
  ])("%s (%s) stops and waits for the person", async (code, status, fault) => {
    const t = setup();
    t.link.want();
    await t.fail(code, status);
    expect(t.phase()).toMatchObject({ name: "stopped", fault: { code: fault } });
    t.network.change(true, true);
    t.app.show(false);
    t.app.show(true);
    t.clock.advance(3_600_000);
    expect(t.attempts).toHaveLength(1);
    t.link.restart();
    expect(t.attempts).toHaveLength(2);
  });

  test("a server that is overloaded says when to come back", async () => {
    const t = setup();
    t.link.want();
    await t.fail("ALLOCATE_SESSION_FAILED", 503, 120);
    expect(t.phase()).toEqual({ name: "retrying", fault: { code: "TRANSPORT_ERROR", retryAfterSeconds: 120 } });
    t.app.show(false);
    t.app.show(true);
    t.clock.advance(119_999);
    expect(t.attempts).toHaveLength(1);
    t.clock.advance(1);
    expect(t.attempts).toHaveLength(2);
  });

  test("a phone whose key cannot be read right now goes on trying, and keeps its pairing", async () => {
    const t = setup();
    t.link.want();
    for (let attempt = 1; attempt <= 5; attempt += 1) {
      await t.fail("ATTACH_STORE_FAILED");
      expect(t.phase()).toEqual({ name: "retrying", fault: { code: "ATTACH_STORE_FAILED" } });
      t.clock.advance(60_000);
      expect(t.phase()).toEqual({ name: "connecting", after: { code: "ATTACH_STORE_FAILED" } });
    }
  });

  test("a handshake that fails three times in a row is not retried without end", async () => {
    const t = setup();
    const next = async (code: string) => {
      await t.fail(code);
      t.clock.advance(30_000);
    };
    t.link.want();
    // Another failure in between starts the count again.
    for (const code of ["HANDSHAKE_FAILED", "HANDSHAKE_FAILED", "UNREACHABLE", "HANDSHAKE_FAILED", "HANDSHAKE_FAILED"]) await next(code);
    expect(t.phase().name).toBe("connecting");
    await next("HANDSHAKE_FAILED");
    expect(t.phase()).toEqual({ name: "stopped", fault: { code: "UPDATE_REQUIRED" } });
    t.link.restart();
    await next("HANDSHAKE_FAILED");
    expect(t.phase().name).toBe("connecting");
  });

  test("a good connection that drops is opened again at once, a flapping one waits", async () => {
    const t = setup();
    t.link.want();
    const first = await t.connect();
    t.clock.advance(10_000);
    first.drop();
    await settle();
    expect(t.attempts).toHaveLength(2);
    const second = await t.connect();
    second.drop();
    await settle();
    expect(t.phase().name).toBe("retrying");
  });

  test("offline, nothing is tried; the network starts the next attempt", async () => {
    const t = setup();
    t.link.want();
    t.network.change(false);
    expect(t.attempts[0]!.signal.aborted).toBe(true);
    expect(t.phase()).toEqual({ name: "paused", reason: "network" });
    t.clock.advance(3_600_000);
    expect(t.attempts).toHaveLength(1);
    t.network.change(true);
    expect(t.attempts).toHaveLength(2);
  });
});

test("a route chosen during an attempt ends that attempt and starts another", async () => {
  const t = setup();
  t.link.want();
  t.link.reroute();
  expect(t.attempts[0]!.signal.aborted).toBe(true);
  expect(t.attempts).toHaveLength(2);
  const late = fakeConnection();
  t.attempts[0]!.resolve(late.connection);
  await settle();
  expect(late.connection.closes).toBe(1);
  expect(t.phase().name).toBe("connecting");
});

test("coming back to the app does not shorten a Retry-After; the person may", async () => {
  const t = setup();
  t.link.want();
  await t.fail("RATE_LIMITED", 429, 60);
  t.app.show(false);
  t.clock.advance(20_000);
  t.app.show(true);
  t.network.change(true);
  expect(t.attempts).toHaveLength(1);
  t.clock.advance(40_000);
  expect(t.attempts).toHaveLength(2);
  await t.fail("RATE_LIMITED", 429, 60);
  t.link.restart();
  expect(t.attempts).toHaveLength(3);
});

describe("the background", () => {
  test("20 seconds away keep the connection when it still answers", async () => {
    const t = setup();
    t.link.want();
    const fake = await t.connect();
    t.app.show(false);
    t.clock.advance(20_000);
    t.app.show(true);
    expect(t.phase().name).toBe("checking");
    expect(t.link.connection()).toBe(fake.connection);
    fake.probes[0]!("alive");
    await settle();
    expect(t.phase().name).toBe("connected");
    expect(t.attempts).toHaveLength(1);
  });

  test("30 minutes away replace a dead connection without anyone asking", async () => {
    const t = setup();
    t.link.want();
    const fake = await t.connect();
    t.app.show(false);
    t.clock.advance(1_800_000);
    t.app.show(true);
    fake.probes[0]!("dead");
    await settle();
    expect(fake.connection.closes).toBe(1);
    expect(t.attempts).toHaveLength(2);
    await t.connect();
    expect(t.phase().name).toBe("connected");
  });

  test("a retry waits until the app is back", async () => {
    const t = setup();
    t.link.want();
    await t.fail("UNREACHABLE");
    t.app.show(false);
    t.clock.advance(3_600_000);
    expect(t.attempts).toHaveLength(1);
    t.app.show(true);
    expect(t.attempts).toHaveLength(2);
  });

  test("returning and regaining the network at the same time check once", async () => {
    const t = setup();
    t.link.want();
    const fake = await t.connect();
    t.app.show(false);
    t.app.show(true);
    t.network.change(true);
    expect(fake.probes).toHaveLength(1);
  });
});

describe("another network", () => {
  test("a move replaces the connection, and its late answers change nothing", async () => {
    const t = setup();
    t.link.want();
    const wifi = await t.connect();
    t.app.show(false);
    t.app.show(true);
    t.network.change(true, true);
    expect(wifi.connection.closes).toBe(1);
    expect(t.attempts).toHaveLength(2);
    const mobile = await t.connect();
    wifi.probes[0]!("dead");
    wifi.drop();
    t.link.suspect(wifi.connection);
    t.link.refuse(wifi.connection, { code: "REPAIR_REQUIRED" });
    await settle();
    expect(t.phase().name).toBe("connected");
    expect(t.link.connection()).toBe(mobile.connection);
  });

  test("a move while an attempt runs starts that attempt over, and the old one is closed", async () => {
    const t = setup();
    t.link.want();
    t.network.change(true, true);
    expect(t.attempts).toHaveLength(2);
    const old = fakeConnection();
    t.attempts[0]!.resolve(old.connection);
    await settle();
    expect(old.connection.closes).toBe(1);
    expect(t.phase().name).toBe("connecting");
    t.attempts[1]!.reject(new ConnectionError("UNREACHABLE", "x"));
    await settle();
    expect(t.phase().name).toBe("retrying");
  });
});

describe("the account", () => {
  test("an expired session ends once and says so", async () => {
    const t = setup();
    t.link.want();
    await t.fail("UNAUTHORIZED", 401);
    expect(t.access.ended).toEqual([SESSION]);
    expect(t.phase()).toEqual({ name: "stopped", fault: { code: "UNAUTHORIZED" } });
  });

  test("the word UNAUTHORIZED without HTTP 401 signs nobody out", async () => {
    const t = setup();
    t.link.want();
    await t.fail("UNAUTHORIZED", 502);
    expect(t.access.ended).toEqual([]);
    expect(t.phase().name).toBe("retrying");
    expect(faultOf({ code: "UNAUTHORIZED" })).toEqual({ code: "TRANSPORT_ERROR" });
  });

  test("another account never inherits an open connection", async () => {
    const t = setup();
    t.link.want();
    const fake = await t.connect();
    t.access.signIn({ ...SESSION, token: "account-2" });
    expect(fake.connection.closes).toBe(1);
    expect(t.link.connection()).toBeNull();
    expect(t.attempts).toHaveLength(2);
  });

  test("a stored pairing that the computer refuses stops; an account computer is paired again", async () => {
    const paired = setup({ usesAccount: false });
    paired.link.want();
    const one = await paired.connect();
    paired.link.suspect(one.connection);
    one.probes[0]!("refused");
    await settle();
    expect(paired.phase()).toEqual({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } });

    const account = setup();
    account.link.want();
    const two = await account.connect();
    account.clock.advance(10_000);
    account.link.suspect(two.connection);
    two.probes[0]!("refused");
    await settle();
    expect(account.attempts).toHaveLength(2);
  });
});
