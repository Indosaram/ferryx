import { restoreSession } from "../sessionActions";

type ComputerArg = Parameters<typeof restoreSession>[0];

describe("restoreSession", () => {
  it("records the restored row via computer.started and returns the new daemonEpoch", async () => {
    const restoredRow = { target: { sessionId: "s2", daemonEpoch: "epoch-2" } };
    const startedRows: object[] = [];
    let refreshed = 0;

    const computer = {
      requests: {
        call: async () => restoredRow,
      },
      started: (row: object) => {
        startedRows.push(row);
      },
      refresh: async () => {
        refreshed += 1;
      },
    } as unknown as ComputerArg;

    const outcome = await restoreSession(computer, "Mac", { sessionId: "s1", daemonEpoch: "epoch-1" });

    expect(startedRows).toEqual([restoredRow]);
    expect(refreshed).toBe(1);
    expect(outcome).toEqual({ ok: true, value: { sessionId: "s2", daemonEpoch: "epoch-2" } });
  });
});
