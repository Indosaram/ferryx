import { createFleet } from "../fleet";

type FleetPorts = Parameters<typeof createFleet>[0];

describe("createFleet dispose during refresh", () => {
  it("cancels the refresh timer on dispose and ignores post-dispose refreshes", async () => {
    const timers: Array<{ ms: number; cancelled: boolean; run: () => void }> = [];
    let rosterRefreshes = 0;

    const ports = {
      engine: {
        take: () => {
          throw new Error("unexpected engine.take");
        },
      },
      roster: {
        state: () => ({ machines: [] }),
        subscribe: () => () => {},
        refresh: async () => {
          rosterRefreshes += 1;
        },
      },
      clock: {
        now: () => 0,
        every: () => () => {},
        after: (ms: number, fn: () => void) => {
          const entry = { ms, cancelled: false, run: fn };
          timers.push(entry);
          return () => {
            entry.cancelled = true;
          };
        },
      },
      app: {
        visible: () => true,
        subscribe: () => () => {},
      },
      onRefused: () => {},
    } as unknown as FleetPorts;

    const fleet = createFleet(ports);
    const beforeRefresh = timers.length;

    const pendingRefresh = fleet.refresh();
    const refreshTimer = timers[beforeRefresh];
    expect(refreshTimer).toBeDefined();
    expect(refreshTimer?.cancelled).toBe(false);

    await fleet.dispose();
    await pendingRefresh;

    expect(refreshTimer?.cancelled).toBe(true);

    const countAfterDispose = timers.length;
    await fleet.refresh();
    expect(timers.length).toBe(countAfterDispose);
    expect(rosterRefreshes).toBe(1);
  });
});
