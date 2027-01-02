import { type ReactNode, StrictMode } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";

import { type MailDevice, PhoneMailProvider, type PhoneMailNow, usePhoneMail } from "./PhoneMailProvider";

type Tracked = { disposed: boolean; dispose: () => void };
const createdPhones: Tracked[] = [];
const createdLocals: Tracked[] = [];
const createdDues: Tracked[] = [];
const createdRequests: Tracked[] = [];

const makeTracked = (bucket: Tracked[]) => {
  const item: Tracked = {
    disposed: false,
    dispose() {
      item.disposed = true;
    },
  };
  bucket.push(item);
  return item;
};

const stableEngine = { app: {}, network: {} };
const stableData = { session: () => null, subscribe: () => () => {} };
const stableMachines = { machines: [] };

jest.mock("../../../connection/ConnectionProvider", () => ({
  useEngine: () => stableEngine,
  useConnection: () => null,
}));

jest.mock("../../account/AccountProvider", () => ({
  phoneClock: { now: () => 0 },
  useAccount: () => ({ data: stableData }),
}));

jest.mock("../../machines/MachinesProvider", () => ({
  useRosterState: () => stableMachines,
}));

jest.mock("./native", () => ({
  phoneMailNative: () => ({}),
}));

jest.mock("./phone", () => ({
  createPhoneMail: () => Object.assign(makeTracked(createdPhones), { kind: "phone" }),
}));

jest.mock("./localMail", () => ({
  createLocalMail: () =>
    Object.assign(makeTracked(createdLocals), {
      get: () => ({ state: "ready", unread: 0 }),
      subscribe: () => () => {},
    }),
}));

jest.mock("./dueMail", () => ({
  createDueMail: () =>
    Object.assign(makeTracked(createdDues), {
      get: () => [],
      subscribe: () => () => {},
    }),
}));

jest.mock("./requests", () => ({
  createMailRequests: () =>
    Object.assign(makeTracked(createdRequests), {
      setReady: jest.fn(),
      handle: () => () => {},
    }),
}));

jest.mock("./store", () => ({
  createMailStore: (source: unknown) => ({ source, dispose: jest.fn() }),
}));

jest.mock("./behavior", () => ({
  soundForNewMail: () => () => {},
}));

jest.mock("./MailProvider", () => ({
  MailStoreProvider: ({ children }: { children: ReactNode }) => children,
}));

describe("PhoneMailProvider", () => {
  beforeEach(() => {
    createdPhones.length = 0;
    createdLocals.length = 0;
    createdDues.length = 0;
    createdRequests.length = 0;
  });

  it("recreates live mail services after StrictMode effect cleanup", () => {
    let seen: PhoneMailNow | undefined;
    const device: MailDevice = {
      handOffBytes: async () => true,
      playNewMailSound: () => {},
    };
    function Probe() {
      seen = usePhoneMail();
      return null;
    }

    let tree: ReactTestRenderer | undefined;
    act(() => {
      tree = create(
        <StrictMode>
          <PhoneMailProvider device={device}>
            <Probe />
          </PhoneMailProvider>
        </StrictMode>,
      );
    });

    expect(seen).toBeDefined();
    expect(createdPhones.length).toBeGreaterThanOrEqual(2);
    expect(createdPhones[0]?.disposed).toBe(true);
    expect((seen!.phone as unknown as Tracked).disposed).toBe(false);
    expect((seen!.local as unknown as Tracked).disposed).toBe(false);
    expect((seen!.due as unknown as Tracked).disposed).toBe(false);
    expect((seen!.requests as unknown as Tracked).disposed).toBe(false);

    act(() => {
      tree?.unmount();
    });
    expect((seen!.phone as unknown as Tracked).disposed).toBe(true);
    expect((seen!.local as unknown as Tracked).disposed).toBe(true);
    expect((seen!.due as unknown as Tracked).disposed).toBe(true);
    expect((seen!.requests as unknown as Tracked).disposed).toBe(true);
  });
});
