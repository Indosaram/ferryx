import { ConnectionError } from "./faults";
import type { Link } from "./link";
import { initialState } from "./machine";
import { createEventsSocket, type SocketState } from "./sockets";
import { createTerminalSocket, type TerminalTarget } from "./terminal";
import { type FakeSocket, fakeApp, fakeConnection, fakeNetwork, manualClock, settle } from "./testing/fakes";

function setup() {
  const clock = manualClock();
  const network = fakeNetwork();
  const app = fakeApp();
  const listeners = new Set<() => void>();
  let live = fakeConnection();
  let open = true;
  const suspects: unknown[] = [];
  const link = {
    state: () => initialState({ identity: true, online: true, visible: true }),
    connection: () => (open ? live.connection : null),
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    suspect: (connection: unknown) => void suspects.push(connection),
  } as unknown as Link;
  const tell = () => {
    for (const listener of [...listeners]) listener();
  };
  return {
    clock,
    network,
    app,
    link,
    suspects,
    get live() {
      return live;
    },
    last: () => live.sockets.at(-1) as FakeSocket,
    async reconnect() {
      open = false;
      tell();
      live = fakeConnection();
      open = true;
      tell();
      await settle();
    },
    ports: { clock, network: network.port, app: app.port, random: () => 0 },
  };
}

async function events(t: ReturnType<typeof setup>) {
  const log: string[] = [];
  const states: SocketState[] = [];
  const socket = createEventsSocket(
    t.link,
    { onEvent: (data) => log.push(data), onMissed: () => log.push("refresh"), onState: (state) => states.push(state) },
    t.ports,
  );
  await settle();
  return { log, states, socket };
}

describe("events", () => {
  test("each opening refreshes the lists, and the backoff grows to ten seconds", async () => {
    const t = setup();
    const { log } = await events(t);
    t.last().say("one");
    expect(log).toEqual(["refresh", "one"]);
    t.last().end();
    expect(t.suspects).toEqual([t.live.connection]);
    t.live.refuseSockets(new ConnectionError("WEBSOCKET_ERROR", "x"));
    const { connection } = t.live;
    const open = jest.spyOn(connection, "openSocket");
    for (const wait of [1_000, 2_000, 4_000, 8_000, 10_000, 10_000]) {
      const before = open.mock.calls.length;
      t.clock.advance(wait - 1);
      await settle();
      expect(open).toHaveBeenCalledTimes(before);
      t.clock.advance(1);
      await settle();
      expect(open).toHaveBeenCalledTimes(before + 1);
    }
  });

  test("a short absence keeps the socket, 30 seconds close it until the return", async () => {
    const t = setup();
    await events(t);
    const first = t.last();
    t.app.show(false);
    t.clock.advance(29_999);
    t.app.show(true);
    await settle();
    expect(t.last()).toBe(first);
    t.app.show(false);
    t.clock.advance(30_000);
    expect(first.readyState).toBe(3);
    await settle();
    expect(t.live.sockets).toHaveLength(1);
    t.app.show(true);
    await settle();
    expect(t.live.sockets).toHaveLength(2);
  });

  test("what an old socket still says is not heard", async () => {
    const t = setup();
    const { log } = await events(t);
    const old = t.last();
    const heard = old.onmessage!;
    t.network.change(true);
    await settle();
    heard({ data: "late" });
    old.end();
    expect(log).toEqual(["refresh", "refresh"]);
    expect(t.live.sockets).toHaveLength(2);
  });

  test.each(["DEVICE_REVOKED", "PLAN_LIMIT_REACHED", "REMOTE_SUSPENDED", "SCHEMA_INCOMPATIBLE", "E2E_REQUIRED"])("%s is not asked again", async (code) => {
    const t = setup();
    t.live.refuseSockets(new ConnectionError(code, "x", 403));
    const { socket } = await events(t);
    expect(socket.state().name).toBe("stopped");
    t.clock.advance(3_600_000);
    t.network.change(true);
    await settle();
    expect(socket.state().name).toBe("stopped");
  });
});

test("a Retry-After is kept over the background and a change of network", async () => {
  const t = setup();
  t.live.refuseSockets(new ConnectionError("RATE_LIMITED", "x", 429, 60));
  const { socket } = await events(t);
  t.live.refuseSockets(null);
  const open = jest.spyOn(t.live.connection, "openSocket");
  t.app.show(false);
  t.clock.advance(20_000);
  t.app.show(true);
  t.network.change(true);
  await settle();
  t.clock.advance(39_999);
  await settle();
  expect(open).not.toHaveBeenCalled();
  t.clock.advance(1);
  await settle();
  expect(socket.state().name).toBe("ready");
});

test("a refused socket is opened again on the connection of a new pairing", async () => {
  const t = setup();
  t.live.refuseSockets(new ConnectionError("WEBSOCKET_UPGRADE_FAILED", "x", 401));
  const { socket } = await events(t);
  expect(socket.state().name).toBe("stopped");
  await t.reconnect();
  expect(socket.state().name).toBe("ready");
});

const ACCOUNT: TerminalTarget = { kind: "account", sessionId: "s/1", daemonEpoch: "7" };
const attached = (endSequence: string, generation = 1, over = {}) => ({
  type: "attached",
  generation,
  endSequence,
  target: { sessionId: "s/1", daemonEpoch: "7" },
  ...over,
});

async function terminal(t: ReturnType<typeof setup>, target: TerminalTarget = ACCOUNT, sha256Hex = async (text: string) => `hash(${text})`) {
  const frames: unknown[] = [];
  const held: string[] = [];
  const unknown: string[] = [];
  const gaps: number[] = [];
  const socket = createTerminalSocket(
    t.link,
    target,
    {
      onFrame: (data) => frames.push(data),
      onGap: () => gaps.push(t.live.sockets.length),
      onHeld: (text) => held.push(text),
      onUnknown: (text) => unknown.push(text),
      onState: () => {},
    },
    { ...t.ports, clientInstanceId: "client", sha256Hex },
  );
  await settle();
  return { socket, frames, held, unknown, gaps };
}

describe("a terminal of an account computer", () => {
  test("continues after the last output it was attached to, without sizes", async () => {
    const t = setup();
    const { socket, frames } = await terminal(t);
    expect(t.last().path).toBe("/api/v1/terminal/s%2F1?daemonEpoch=7&render=grid");
    t.last().say(attached("41"));
    t.last().say({ type: "gridDiff", n: 1 });
    expect(socket.state().name).toBe("ready");
    expect(frames).toHaveLength(1);
    await t.reconnect();
    expect(t.last().path).toBe("/api/v1/terminal/s%2F1?daemonEpoch=7&render=grid&afterSequence=41");
  });

  test("moves to another path at once and continues there", async () => {
    const t = setup();
    await terminal(t);
    t.last().say(attached("41"));
    t.last().end(1012, "ROUTE_SWITCH");
    await settle();
    expect(t.live.sockets).toHaveLength(2);
    expect(t.last().path).toContain("afterSequence=41");
  });

  test("an answer about another terminal does not make it ready, and ten silent seconds end the wait", async () => {
    const t = setup();
    const { socket } = await terminal(t);
    t.last().say(attached("41", 1, { target: { sessionId: "s/2", daemonEpoch: "7" } }));
    t.last().say(attached("41", 1, { target: { sessionId: "s/1", daemonEpoch: "8" } }));
    expect(socket.state().name).toBe("opening");
    t.clock.advance(10_000);
    expect(socket.state().name).toBe("retrying");
  });

  test("is taken over only when asked, and only once", async () => {
    const t = setup();
    t.live.refuseSockets(new ConnectionError("CONTROL_CONFLICT", "x", 409));
    const { socket } = await terminal(t);
    expect(socket.state()).toEqual({ name: "stopped", code: "CONTROL_CONFLICT" });
    t.live.refuseSockets(null);
    socket.takeOver();
    await settle();
    expect(t.last().path).toContain("&takeover=1");
    t.last().end();
    t.clock.advance(1_000);
    await settle();
    expect(t.last().path).not.toContain("takeover");
  });

  test.each([
    [{ code: "WEBSOCKET_UPGRADE_FAILED", status: 401 }, "UNAUTHORIZED"],
    [{ code: "STALE_EPOCH", status: 409 }, "STALE_EPOCH"],
    [{ code: "SESSION_OWNERSHIP_CHANGED", status: 409 }, "SESSION_OWNERSHIP_CHANGED"],
    [{ code: "WEBSOCKET_UPGRADE_FAILED", status: 409 }, "CONTROL_CONFLICT"],
    [{ code: "SESSION_EXPIRED", status: 410 }, "SESSION_EXPIRED"],
  ])("%j stops it", async ({ code, status }, stop) => {
    const t = setup();
    t.live.refuseSockets(new ConnectionError(code, "x", status));
    const { socket } = await terminal(t);
    expect(socket.state()).toEqual({ name: "stopped", code: stop });
  });

  test("a socket pushed out of an open terminal asks again, without taking over", async () => {
    const t = setup();
    const { socket } = await terminal(t);
    t.last().say(attached("41"));
    t.last().end(1008, "SESSION_OWNERSHIP_CHANGED");
    expect(socket.state().name).toBe("retrying");
    t.clock.advance(1_000);
    await settle();
    expect(t.last().path).not.toContain("takeover");
  });

  test("a session that was shown and is gone has exited", async () => {
    const t = setup();
    const { socket } = await terminal(t);
    t.last().say(attached("41"));
    t.last().end(1008, "SESSION_EXPIRED");
    expect(socket.state()).toEqual({ name: "stopped", code: "EXITED" });
  });

  test("a restarting daemon is asked again for as long as it takes", async () => {
    const t = setup();
    t.live.refuseSockets(new ConnectionError("MACHINE_SERVICE_UNAVAILABLE", "x", 409));
    const { socket } = await terminal(t);
    for (const wait of [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 10_000, 10_000]) {
      expect(socket.state().name).toBe("retrying");
      t.clock.advance(wait);
      await settle();
    }
    t.live.refuseSockets(null);
    t.clock.advance(10_000);
    await settle();
    t.last().say(attached("1"));
    expect(socket.state().name).toBe("ready");
  });

  test("a gap in the output is reported", async () => {
    const t = setup();
    const { gaps } = await terminal(t);
    t.last().say(attached("41", 1, { replayGap: true }));
    t.last().say({ type: "replayGap" });
    expect(gaps).toEqual([1, 1]);
  });
});

describe("typing", () => {
  const PAIRED: TerminalTarget = { kind: "paired", sessionId: "s", size: { cols: 80, rows: 24 } };
  const status = (change = {}) => ({ type: "remoteStatus", generation: "g1", capabilities: ["inputAckV1"], ptyIncarnation: "p1", inputEpoch: 1, ...change });
  const ack = (committedSeq: number) => ({ type: "inputAck", clientInstanceId: "client", ptyIncarnation: "p1", inputEpoch: 1, acceptedSeq: 9, committedSeq });
  const sent = (socket: FakeSocket) => socket.sent.map((text) => JSON.parse(text));

  async function ready(t: ReturnType<typeof setup>, change = {}) {
    t.last().say(status(change));
    t.last().say({ type: "grid" });
    await settle();
  }

  test("before the terminal is shown it is held for the person, not sent later", async () => {
    const t = setup();
    const { socket, held } = await terminal(t, PAIRED);
    expect(t.last().path).toBe("/api/v1/terminal/s?render=grid&cols=80&rows=24&inputAck=1");
    socket.send("rm");
    await ready(t);
    expect(held).toEqual(["rm"]);
    expect(t.last().sent).toEqual([]);
  });

  test("frames the computer has not committed are sent again exactly, the others never", async () => {
    const t = setup();
    const { socket, unknown } = await terminal(t, PAIRED);
    await ready(t);
    for (const key of ["a", "b", "c"]) socket.send(key);
    await settle();
    const before = sent(t.last());
    expect(before.map((frame) => [frame.inputSeq, frame.data, frame.payloadSha256])).toEqual([[1, "a", "hash(a)"], [2, "b", "hash(b)"], [3, "c", "hash(c)"]]);
    t.last().say(ack(1));
    await t.reconnect();
    await ready(t, { generation: "g2" });
    expect(sent(t.last())).toEqual(before.slice(1).map((frame) => ({ ...frame, generation: "g2" })));
    expect(unknown).toEqual([]);
  });

  test("another PTY gets none of them; the person is told that their fate is unknown", async () => {
    const t = setup();
    const { socket, unknown } = await terminal(t, PAIRED);
    await ready(t);
    socket.send("rm x");
    await settle();
    await t.reconnect();
    await ready(t, { ptyIncarnation: "p2" });
    expect(t.last().sent).toEqual([]);
    expect(unknown).toEqual(["rm x"]);
  });

  test.each([
    ["write_outcome_unknown", [], ["x"]],
    ["queue_full", ["x"], []],
  ])("a reset for %s", async (reason, wantHeld, wantUnknown) => {
    const t = setup();
    const { socket, held, unknown } = await terminal(t, PAIRED);
    await ready(t);
    socket.send("x");
    await settle();
    t.last().say({ type: "inputReset", ptyIncarnation: "p1", nextEpoch: 2, reason });
    expect([held, unknown]).toEqual([wantHeld, wantUnknown]);
    socket.send("y");
    await settle();
    expect(sent(t.last()).at(-1)).toMatchObject({ inputEpoch: 2, inputSeq: 1, data: "y" });
  });

  test("a computer without numbered input gets each text once", async () => {
    const t = setup();
    const { socket } = await terminal(t, PAIRED);
    await ready(t, { capabilities: [] });
    socket.send("a");
    expect(sent(t.last())).toEqual([{ type: "remoteWrite", generation: "g1", data: "a" }]);
    await t.reconnect();
    await ready(t, { capabilities: [], generation: "g2" });
    expect(t.last().sent).toEqual([]);
  });

  test("a hash that fails gives back that text and all behind it, and typing goes on with the same number", async () => {
    const t = setup();
    let broken = true;
    const { socket, held, unknown } = await terminal(t, PAIRED, async (text) => {
      if (text === "b" && broken) throw new Error("no digest");
      return `hash(${text})`;
    });
    await ready(t);
    for (const key of ["a", "b", "c"]) socket.send(key);
    await settle();
    expect(held).toEqual(["bc"]);
    broken = false;
    socket.send("d");
    await settle();
    expect(sent(t.last()).map(({ inputSeq, data }) => [inputSeq, data])).toEqual([[1, "a"], [2, "d"]]);
    expect(unknown).toEqual([]);
  });

  test("a send that fails keeps the text and its order for the next socket", async () => {
    const t = setup();
    const { socket, held, unknown } = await terminal(t, PAIRED);
    await ready(t);
    t.last().send = () => {
      throw new Error("the socket is closing");
    };
    socket.send("a");
    socket.send("b");
    await settle();
    await t.reconnect();
    await ready(t, { generation: "g2" });
    expect(sent(t.last()).map(({ inputSeq, data }) => [inputSeq, data])).toEqual([[1, "a"], [2, "b"]]);
    expect([held, unknown]).toEqual([[], []]);
  });

  test("a socket that is closing takes no text", async () => {
    const t = setup();
    const { socket, held } = await terminal(t, PAIRED);
    await ready(t, { capabilities: [] });
    t.last().readyState = 2;
    socket.send("a");
    expect([held, t.last().sent]).toEqual([["a"], []]);
    expect(socket.control({ type: "resize" })).toBe(false);
  });

  test("text without an answer is reported when the terminal stops for good", async () => {
    const t = setup();
    const { socket, unknown } = await terminal(t, PAIRED);
    await ready(t);
    socket.send("rm x");
    await settle();
    t.last().end(1008, "SESSION_EXPIRED");
    expect(unknown).toEqual(["rm x"]);
  });

  test("more than the computer may leave unanswered is held", async () => {
    const t = setup();
    const { socket, held } = await terminal(t, PAIRED);
    await ready(t);
    socket.send("x".repeat(256 * 1024));
    socket.send("y");
    expect(held).toEqual(["y"]);
  });
});
