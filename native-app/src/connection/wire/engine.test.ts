import { fakeAccess, fakeApp, fakeHosts, settle } from "../testing/fakes";
import type { PairedComputer, Target } from "../types";
import { createEngine, networkOf } from "./index";
import { fakeMachine } from "./testing/machine";

const mockMachine = fakeMachine();
jest.mock("./native", () => ({
  loadNative: () => ({
    core: mockMachine.core,
    crypto: { randomBytes: (length: number) => new Uint8Array(length), sha1: async () => new Uint8Array(20) },
    createPeerConnection: () => {
      throw new Error("no WebRTC here");
    },
  }),
}));

const LAN = "http://192.168.0.5:7777";
let hostNumber = 0;

function setup(change: Partial<PairedComputer> = {}) {
  const hosts = fakeHosts();
  const engine = createEngine({ access: fakeAccess().port, hosts: hosts.port, network: networkOf(null), app: fakeApp().port, clientBuild: "test" });
  const id = `h${(hostNumber += 1)}`;
  const target = (over: Partial<PairedComputer> = {}): Target => ({
    kind: "paired",
    name: "Mac",
    computer: { hostId: id, machineId: id, deviceToken: "old", attachPublicKey: "key", enrollmentEpoch: "1", hints: [{ type: "lan", url: LAN, priority: 30 }], ...change, ...over },
  });
  return { engine, hosts, target, id };
}

beforeEach(() => {
  mockMachine.probes(() => 5);
  mockMachine.refuse(() => null);
  mockMachine.answer(() => ({ status: 200, body: {} }));
});

test("a computer that was paired again is connected with the new pairing while its screen stays open", async () => {
  const { engine, target } = setup();
  mockMachine.answer(({ headers }) => ({ status: headers.authorization === "Bearer new" ? 200 : 401 }));
  const held = engine.take(target());
  await settle();
  expect(held.link.state().phase).toEqual({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } });
  held.update(target({ deviceToken: "new" }));
  await settle();
  expect(held.link.state().phase.name).toBe("connected");
  engine.dispose();
});

test("a token this phone replaced itself, or a new address, is no new pairing", async () => {
  const { engine, target, hosts } = setup();
  mockMachine.answer(({ headers }) => ({ status: 200, headers: headers.authorization === "Bearer old" ? { "x-ferryx-rotated-token": "fresh" } : undefined }));
  const held = engine.take(target());
  await settle();
  const connection = held.link.connection();
  expect(hosts.of("token")).toHaveLength(1);
  held.update(target({ deviceToken: "fresh", lastRoute: { kind: "lan", url: LAN, rttMs: 5, at: 1 } }));
  expect(connection).not.toBeNull();
  expect(held.link.connection()).toBe(connection);
  engine.dispose();
});

test("the route is chosen for one computer, kept, and applied to a dial that runs", async () => {
  const one = setup({ relayOrigin: "https://relay.test", hints: [{ type: "tailscale", url: "http://100.100.1.2:7777", priority: 20 }] });
  let answer!: () => void;
  mockMachine.answer(() => new Promise((resolve) => void (answer = () => resolve({ status: 200 }))));
  const held = one.engine.take(one.target());
  await settle();
  const running = held.link.state().generation;
  one.engine.setPreferences(one.target(), { transport: "direct", directPath: true });
  expect(held.link.state().generation).toBe(running + 1);
  expect(one.hosts.port.transport(one.id)).toBe("direct");
  expect(one.engine.preferences(one.target())).toBe(one.engine.preferences(one.target()));
  expect(one.engine.preferences({ kind: "account", machineId: "other", name: "x" }).transport).toBe("auto");
  answer();
  one.engine.dispose();
});
