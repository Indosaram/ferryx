import { createSessions } from "../sessions";

type Inventory = NonNullable<Parameters<typeof createSessions>[0]>;

describe("createSessions ended", () => {
  it("clears buffered heard observations so an in-flight list does not resurrect them", () => {
    let latest: Inventory | null = null;
    const sessions = createSessions(null, () => 1_000, (next) => {
      latest = next;
    });

    sessions.observe([{ sessionId: "s1", state: "waiting", source: "context_tabs", observedAt: 1_000 }]);
    sessions.ended("s1");

    const staleList = {
      machineId: "m1",
      completeness: "complete",
      entries: [{ sessionId: "s1" }],
    } as unknown as Inventory;

    sessions.listed(staleList);

    expect(latest).not.toBeNull();
    expect(JSON.stringify(latest)).not.toContain('"waiting"');
  });
});
