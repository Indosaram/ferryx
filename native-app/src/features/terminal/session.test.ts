import { createLink } from "../../connection/link";
import type { TerminalTarget } from "../../connection/terminal";
import { type FakeSocket, fakeAccess, fakeApp, fakeConnection, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import { createTerminalSession, DOUBT_MS, MAX_HELD, NOTICE_MS } from "./session";

const ACCOUNT: TerminalTarget = { kind: "account", sessionId: "s1", daemonEpoch: "7" };
const PAIRED: TerminalTarget = { kind: "paired", sessionId: "s1", size: { cols: 50, rows: 30 } };
const GRID = '{"type":"grid","cols":50,"rows":30}';
const attached = (more = {}) => ({ type: "attached", generation: 1, endSequence: "41", target: { sessionId: "s1", daemonEpoch: "7" }, ...more });
const status = (more = {}) => ({ type: "remoteStatus", generation: "g1", capabilities: ["inputAckV1"], ptyIncarnation: "p1", inputEpoch: 1, ...more });
const refusal = (code: string, status: number, more = {}) => Object.assign(new Error(code), { code, status }, more);

async function terminal(target: TerminalTarget, { refuse, followsHost }: { refuse?: unknown; followsHost?: boolean } = {}) {
  const [clock, network, app] = [manualClock(), fakeNetwork(), fakeApp()];
  const connections = [fakeConnection()];
  const live = () => connections.at(-1)!;
  if (refuse) live().refuseSockets(refuse);
  const ports = { clock, network: network.port, app: app.port, random: () => 0 };
  const link = createLink(async () => live().connection, true, { ...ports, access: fakeAccess().port, warn: () => {} });
  link.want();
  await settle();
  const shown: string[] = [];
  const ready = jest.fn();
  const searched = jest.fn();
  const session = createTerminalSession(
    link, target, { onGrid: (message) => shown.push(message), onSearch: searched, onReady: ready },
    { ...ports, clientInstanceId: "phone", sha256Hex: async (text) => `hash(${text})` }, { followsHost },
  );
  await settle();
  const socket = () => live().sockets.at(-1)!;
  const sent = (type?: string, from: FakeSocket = socket()) => from.sent.map((text) => (text.startsWith("{") ? JSON.parse(text) : { type: "write", data: text })).filter((message) => type === undefined || message.type === type);
  return {
    session, clock, shown, ready, searched, live, socket, sent,
    say: (...messages: (object | string)[]) => messages.forEach((message) => socket().say(message)),
    async attach(more = {}) {
      socket().say(target.kind === "account" ? attached(more) : status(more));
      socket().say(GRID);
      await settle();
    },
    /** The computer goes away and comes back. */
    async reconnect() {
      socket().end();
      clock.advance(1_000);
      await settle();
    },
  };
}

describe("the size of the terminal", () => {
  test("a size known before the connection is told once it is open", async () => {
    const t = await terminal(ACCOUNT);
    t.session.fit({ cols: 48, rows: 32 }, false);
    expect(t.sent("resize")).toEqual([]);
    await t.attach();
    expect(t.sent("resize")).toEqual([{ type: "resize", cols: 48, rows: 32, generation: 1 }]);
  });

  test("the same size is told once, and again to the next socket", async () => {
    const t = await terminal(ACCOUNT);
    t.session.fit({ cols: 48, rows: 32 }, false);
    await t.attach();
    t.session.fit({ cols: 48, rows: 32 }, false);
    expect(t.sent("resize")).toHaveLength(1);
    await t.reconnect();
    await t.attach({ generation: 2 });
    expect(t.sent("resize")).toEqual([{ type: "resize", cols: 48, rows: 32, generation: 2 }]);
  });

  test("a repeated size is marked where the computer knows how to leave the desktop's alone", async () => {
    const t = await terminal(ACCOUNT);
    t.session.fit({ cols: 48, rows: 32 }, false);
    await t.attach({ reattachResize: true });
    expect(t.sent("resize")).toEqual([{ type: "resize", cols: 48, rows: 32, generation: 1 }]);
    await t.reconnect();
    await t.attach({ reattachResize: true });
    expect(t.sent("resize")).toEqual([{ type: "resize", cols: 48, rows: 32, reattach: true, generation: 1 }]);
    t.session.fit({ cols: 90, rows: 20 }, false);
    expect(t.sent("resize").at(-1)).toEqual({ type: "resize", cols: 90, rows: 20, generation: 1 });
  });

  test("a paired computer is told with its own generation, again when that changes", async () => {
    const t = await terminal(PAIRED);
    t.session.fit({ cols: 50, rows: 30 }, false);
    await t.attach();
    expect(t.sent("remoteResize")).toEqual([{ type: "remoteResize", generation: "g1", cols: 50, rows: 30 }]);
    t.say(status({ generation: "g2" }));
    expect(t.sent("remoteResize").at(-1)).toEqual({ type: "remoteResize", generation: "g2", cols: 50, rows: 30 });
  });

  test("a keyboard borrows rows without a resize; other columns are one", async () => {
    const t = await terminal(ACCOUNT);
    t.session.fit({ cols: 48, rows: 32 }, false);
    await t.attach();
    t.session.fit({ cols: 48, rows: 12 }, true);
    expect(t.sent("resize")).toHaveLength(1);
    t.session.fit({ cols: 90, rows: 10 }, true);
    expect(t.sent("resize").at(-1)).toMatchObject({ cols: 90, rows: 10 });
  });

  test("a phone that only watches keeps the size of the computer", async () => {
    const t = await terminal(ACCOUNT, { followsHost: true });
    t.session.fit({ cols: 48, rows: 32 }, false);
    await t.attach();
    expect(t.sent("resize")).toEqual([]);
  });
});

describe("what is on the screen", () => {
  test("screens arrive as the computer wrote them, and a lost stretch of output is said for a while", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    expect(t.shown).toEqual([GRID]);
    t.say({ type: "replayGap" }, GRID);
    expect(t.session.view().skipped).toBe(true);
    expect(t.shown).toEqual([GRID, GRID]);
    t.clock.advance(NOTICE_MS);
    expect(t.session.view().skipped).toBe(false);
  });

  test("a second gap starts the time anew", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.say({ type: "replayGap" });
    t.clock.advance(NOTICE_MS - 1);
    t.say({ type: "replayGap" });
    t.clock.advance(NOTICE_MS - 1);
    expect(t.session.view().skipped).toBe(true);
  });

  test("a break shows that it reconnects, and the last screen stays", async () => {
    const t = await terminal(ACCOUNT);
    expect(t.session.view().status).toBe("connecting");
    await t.attach();
    expect(t.session.view().status).toBe("live");
    t.socket().end();
    expect(t.session.view().status).toBe("reconnecting");
    t.clock.advance(1_000);
    await settle();
    await t.attach();
    expect(t.session.view().status).toBe("live");
    expect(t.ready).toHaveBeenCalledTimes(2);
  });

  test("scrolling waits for the socket, within bounds, and is sent at once otherwise", async () => {
    const t = await terminal(ACCOUNT);
    t.session.scroll(-500);
    await t.attach();
    expect(t.sent("scroll")).toEqual([{ type: "scroll", rows: -120, generation: 1 }]);
    t.session.scroll(3);
    expect(t.sent("scroll").at(-1)).toMatchObject({ rows: 3 });
  });

  test("keys and scrolling keep their order", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.session.send("a");
    t.session.scroll(-1);
    t.session.send("b");
    await settle();
    expect(t.sent().filter(({ type }) => type !== "acknowledgeAgentOutcome").map(({ type }) => type)).toEqual(["write", "scroll", "write"]);
  });

  test("searches go out with the words and come back to the screen", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.session.search(4, "error");
    t.session.jump({ row: 12, text: "an error" });
    t.session.jump(null);
    expect(t.sent().slice(-3)).toEqual([
      { type: "search", id: 4, query: "error", caseSensitive: false, generation: 1 },
      { type: "searchJump", row: 12, text: "an error", generation: 1 },
      { type: "searchJump", row: null, text: "", generation: 1 },
    ]);
    t.say({ type: "searchView", row: 12, viewportRow: 3 });
    expect(t.searched).toHaveBeenCalledWith({ type: "searchView", row: 12, viewportRow: 3 });
    expect(t.shown).toEqual([GRID]);
  });
});

describe("what was typed", () => {
  test("text typed while the computer is away is kept for the person, and sent only when asked", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.socket().end();
    t.session.send("rm ");
    t.session.send("x");
    expect(t.session.view().held).toBe("rm x");
    t.clock.advance(1_000);
    await settle();
    await t.attach();
    expect(t.sent("write")).toEqual([]);
    t.session.sendHeld();
    await settle();
    expect(t.sent("write")).toEqual([expect.objectContaining({ data: "rm x" })]);
    expect(t.session.view().held).toBe("");
  });

  test("more than is kept is said to be dropped, and forgetting clears both", async () => {
    const t = await terminal(ACCOUNT);
    t.session.send("x".repeat(MAX_HELD + 1));
    expect(t.session.view()).toMatchObject({ held: "x".repeat(MAX_HELD), dropped: true });
    t.session.forgetHeld();
    expect(t.session.view()).toMatchObject({ held: "", dropped: false });
  });

  test("it is on its way until the computer has committed it", async () => {
    const t = await terminal(PAIRED);
    await t.attach();
    t.session.send("a");
    t.session.send("b");
    await settle();
    expect(t.session.view().sending).toBe(true);
    const ack = (committedSeq: number) => ({ type: "inputAck", clientInstanceId: "phone", ptyIncarnation: "p1", inputEpoch: 1, acceptedSeq: 2, committedSeq });
    t.say(ack(1));
    expect(t.session.view().sending).toBe(true);
    t.say(ack(2));
    expect(t.session.view().sending).toBe(false);
  });

  test("after the computer starts its numbering over, it is done when the new text is", async () => {
    const t = await terminal(PAIRED);
    await t.attach();
    t.session.send("a");
    await settle();
    t.session.send("b");
    await settle();
    t.say({ type: "inputAck", clientInstanceId: "phone", ptyIncarnation: "p1", inputEpoch: 1, acceptedSeq: 2, committedSeq: 2 });
    t.say({ type: "inputReset", ptyIncarnation: "p1", nextEpoch: 2, reason: "restart" });
    t.session.send("c");
    await settle();
    const { inputSeq } = t.sent("remoteWrite").at(-1)!;
    expect(inputSeq).toBe(1);
    t.say({ type: "inputAck", clientInstanceId: "phone", ptyIncarnation: "p1", inputEpoch: 2, acceptedSeq: 1, committedSeq: 1 });
    expect(t.session.view().sending).toBe(false);
  });

  test("a reconnect clears the old sending count", async () => {
    const t = await terminal(PAIRED);
    await t.attach();
    t.session.send("a");
    await settle();
    t.session.send("b");
    await settle();
    await t.reconnect();
    t.say({ type: "inputAck", clientInstanceId: "phone", ptyIncarnation: "p1", inputEpoch: 2, acceptedSeq: 1, committedSeq: 1 });
    expect(t.session.view().sending).toBe(false);
  });

  test("what may have reached the program is shown, never sent again", async () => {
    const t = await terminal(PAIRED);
    await t.attach();
    t.session.send("rm x");
    await settle();
    await t.reconnect();
    await t.attach({ ptyIncarnation: "p2" });
    expect(t.sent("remoteWrite")).toEqual([]);
    expect(t.session.view().unknown).toBe("rm x");
    t.session.forgetUnknown();
    expect(t.session.view().unknown).toBe("");
  });

  test("Enter that nothing answered before the connection ended is doubted for a while", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.session.send("ls\r");
    t.say(GRID);
    await t.reconnect();
    expect(t.session.view().doubted).toBe(false);
    await t.attach();
    t.session.send("make\r");
    t.socket().end();
    expect(t.session.view().doubted).toBe(true);
    t.clock.advance(DOUBT_MS);
    expect(t.session.view().doubted).toBe(false);
  });

  test("a large paste goes to an account computer in parts that it takes", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.session.send("x".repeat(150_000));
    expect(t.sent("write").map(({ data }) => data.length)).toEqual([65_536, 65_536, 18_928]);
  });

  test("an interrupt is a signal, or a key in its place among numbered input", async () => {
    const account = await terminal(ACCOUNT);
    await account.attach();
    account.session.interrupt();
    expect(account.sent("signal")).toEqual([{ type: "signal", signal: "interrupt", generation: 1 }]);
    const paired = await terminal(PAIRED);
    await paired.attach();
    paired.session.send("a");
    paired.session.interrupt();
    await settle();
    expect(paired.sent("remoteWrite").map(({ data }) => data)).toEqual(["a", "\u0003"]);
  });
});

describe("the end", () => {
  test("a program that exits ends the terminal with its code, and it is not opened again", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.say({ type: "exit", target: { sessionId: "other", daemonEpoch: "7" }, exit: { code: 1 } });
    expect(t.session.view().status).toBe("live");
    t.say({ type: "exit", target: { sessionId: "s1", daemonEpoch: "7" }, exit: { code: 3 } });
    expect(t.session.view()).toMatchObject({ status: "ended", outcome: { kind: "exited", code: 3 } });
    t.clock.advance(60_000);
    await settle();
    expect(t.live().sockets).toHaveLength(1);
  });

  test("a refusal says who holds the terminal; taking over is for a person and where the computer can", async () => {
    const t = await terminal(ACCOUNT, { refuse: refusal("CONTROL_CONFLICT", 409, { detail: "Mac Studio", takeoverSupported: true }) });
    expect(t.session.view().outcome).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT", holder: "Mac Studio", canTakeOver: true });
    t.live().refuseSockets(null);
    t.session.takeOver();
    await settle();
    expect(t.socket().path).toContain("&takeover=1");
    await t.attach();
    expect(t.session.view()).toMatchObject({ status: "live", outcome: null });
    const older = await terminal(ACCOUNT, { refuse: refusal("CONTROL_CONFLICT", 409) });
    expect(older.session.view().outcome).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT", holder: null, canTakeOver: false });
  });

  test("a blocked terminal can be tried again", async () => {
    const t = await terminal(PAIRED);
    t.session.fit({ cols: 50, rows: 30 }, false);
    await t.attach();
    expect(t.sent("remoteResize")).toEqual([{ type: "remoteResize", generation: "g1", cols: 50, rows: 30 }]);
    t.say({ type: "terminalOutcome", state: "blocked", blockedReason: "permission_denied", target: { sessionId: "s1" } });
    expect(t.session.view().outcome).toMatchObject({ kind: "blocked", reason: "permission_denied" });
    t.session.retry();
    await settle();
    await t.attach();
    expect(t.session.view().status).toBe("live");
    expect(t.sent("remoteResize")).toEqual([{ type: "remoteResize", generation: "g1", cols: 50, rows: 30 }]);
  });

  test("a terminal that lost its place asks again instead of saying that it moved", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.say({ type: "terminalOutcome", state: "blocked", blockedReason: "SESSION_OWNERSHIP_CHANGED", target: { sessionId: "s1", daemonEpoch: "7" } });
    await settle();
    expect(t.live().sockets).toHaveLength(2);
    expect(t.session.view().outcome).toBeNull();
  });

  test("a stale generation is asked for anew", async () => {
    const t = await terminal(ACCOUNT);
    await t.attach();
    t.say({ type: "error", code: "STALE_GENERATION" });
    await settle();
    expect(t.live().sockets).toHaveLength(2);
  });

  test("what an agent ended with is seen when the terminal is in view", async () => {
    const t = await terminal(ACCOUNT);
    t.session.setVisible(false);
    await t.attach();
    expect(t.sent("acknowledgeAgentOutcome")).toEqual([]);
    t.session.setVisible(true);
    expect(t.sent("acknowledgeAgentOutcome")).toHaveLength(1);
    t.say({ type: "agent_state", sessionId: "s1", daemonEpoch: "7", outcome: "done" });
    expect(t.sent("acknowledgeAgentOutcome")).toHaveLength(2);
  });

  test("a closed terminal says nothing more", async () => {
    const t = await terminal(ACCOUNT);
    const changed = jest.fn();
    t.session.subscribe(changed);
    t.session.close();
    expect(changed).not.toHaveBeenCalled();
    expect(t.socket().readyState).toBe(3);
  });
});
