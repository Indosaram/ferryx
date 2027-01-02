import { createLink } from "../../connection/link";
import type { SocketState } from "../../connection/sockets";
import { createTerminalSocket, type TerminalSocket, type TerminalTarget } from "../../connection/terminal";
import { fakeAccess, fakeApp, fakeConnection, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import { createTerminalSession } from "./session";

jest.mock("../../connection/terminal", () => ({ createTerminalSocket: jest.fn() }));

const ACCOUNT: TerminalTarget = { kind: "account", sessionId: "s1", daemonEpoch: "7" };

type Controlled = {
  readonly link: Parameters<typeof createTerminalSocket>[0];
  readonly onFrame: (data: string) => void;
  readonly onState: (state: SocketState) => void;
};

async function openControlled() {
  const [clock, network, app] = [manualClock(), fakeNetwork(), fakeApp()];
  const live = fakeConnection();
  const ports = { clock, network: network.port, app: app.port, random: () => 0 };
  const link = createLink(async () => live.connection, true, { ...ports, access: fakeAccess().port, warn: () => {} });
  link.want();
  await settle();
  const sockets: Controlled[] = [];
  jest.mocked(createTerminalSocket).mockImplementation((tappedLink, _target, handlers) => {
    let state: SocketState = { name: "opening" };
    sockets.push({
      link: tappedLink,
      onFrame: (data) => handlers.onFrame(data),
      onState: (next) => {
        state = next;
        handlers.onState(next);
      },
    });
    return {
      state: () => state,
      control: () => true,
      send: () => undefined,
      restart: () => undefined,
      takeOver: () => undefined,
      close: () => undefined,
    } as unknown as TerminalSocket;
  });
  const session = createTerminalSession(
    link,
    ACCOUNT,
    { onGrid() {}, onSearch() {}, onReady() {} },
    { ...ports, clientInstanceId: "phone", sha256Hex: async (text) => `hash(${text})` },
  );
  return { session, live, sockets };
}

afterEach(() => jest.resetAllMocks());

test("a closed socket's state change cannot overwrite an ended outcome", async () => {
  const { session, sockets } = await openControlled();
  sockets[0]?.onState({ name: "ready" });
  sockets[0]?.onFrame(JSON.stringify({ type: "terminalOutcome", state: "blocked", blockedReason: "permission_denied", target: { sessionId: "s1", daemonEpoch: "7" } }));
  sockets[0]?.onState({ name: "retrying", attempt: 1 });
  expect(session.view()).toMatchObject({ status: "ended", outcome: { kind: "blocked", reason: "permission_denied", holder: null, canTakeOver: false } });
});

test("an earlier refusal does not leak into a later stopped outcome", async () => {
  const { session, live, sockets } = await openControlled();
  live.refuseSockets(Object.assign(new Error("held"), { code: "CONTROL_CONFLICT", status: 409, detail: "Mac Studio", takeoverSupported: true }));
  await expect(sockets[0]?.link.connection()!.openSocket("/api/v1/terminal/s1")).rejects.toThrow("held");
  sockets[0]?.onState({ name: "stopped", code: "CONTROL_CONFLICT" });
  expect(session.view().outcome).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT", holder: "Mac Studio", canTakeOver: true });
  sockets[0]?.onState({ name: "ready" });
  sockets[0]?.onState({ name: "stopped", code: "CONTROL_CONFLICT" });
  expect(session.view().outcome).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT", holder: null, canTakeOver: false });
});
