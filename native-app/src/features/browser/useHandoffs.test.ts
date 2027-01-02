import { act, renderHook, waitFor } from "@testing-library/react-native";

import { fakeHost, MAC } from "../testing/fakes";
import type { Computer } from "../preview/computer";
import { useHandoffs } from "./useHandoffs";

const TABS = [{ browserId: "b" }];
const CAPABILITIES = ["browserHandoffV1"];
const request = (requestId: string, status = "pending") => ({ requestId, browserId: "b", status, reason: requestId });
const changed = (record: object) => ({ type: "browserHandoffChanged", payload: record });

/** A computer whose state and whose answer to "done" the test decides. */
async function setUp(first: object) {
  const now = { record: first, done: async (): Promise<object> => request("r1", "completed"), status: async (): Promise<object> => now.record };
  const host = () =>
    fakeHost({
      "GET /api/v1/browser/b/handoff-status": async () => ({ json: await now.status() }),
      "POST /api/v1/browser/b/done-handoff": async () => ({ json: await now.done() }),
    });
  let live = host();
  const computer = { target: MAC, link: null, send: (...call: Parameters<Computer["send"]>) => live.send(...call) } as unknown as Computer;
  const view = await renderHook(({ on }: { on: boolean }) => useHandoffs({ ...computer, live: on ? live.connection : null }, TABS, CAPABILITIES), { initialProps: { on: true } });
  const ids = () => view.result.current.pending.map(({ requestId }) => requestId);
  return {
    now, view, ids,
    say: (record: object) => act(async () => live.socket("/api/v1/events")!.say(changed(record))),
    socket: () => live.socket("/api/v1/events")!,
    async reconnect() {
      await view.rerender({ on: false });
      live = host();
      await view.rerender({ on: true });
    },
  };
}

test("a request that came or ended while the connection was gone is known after it is back", async () => {
  const { now, ids, reconnect } = await setUp(request("", "idle"));
  now.record = request("r1");
  await reconnect();
  await waitFor(() => expect(ids()).toEqual(["r1"]));
  now.record = request("r1", "completed");
  await reconnect();
  await waitFor(() => expect(ids()).toEqual([]));
});

test("a request is not missed when only the event socket had to open again", async () => {
  jest.useFakeTimers();
  try {
    const { now, ids, socket } = await setUp(request("", "idle"));
    now.record = request("r1");
    await act(async () => socket().end());
    await act(async () => jest.advanceTimersByTimeAsync(1_000));
    expect(ids()).toEqual(["r1"]);
  } finally {
    jest.useRealTimers();
  }
});

test("an answer that arrives late leaves a newer request of the same tab alone", async () => {
  const { now, view, ids, say } = await setUp(request("r1"));
  await waitFor(() => expect(ids()).toEqual(["r1"]));
  let finish!: (record: object) => void;
  now.done = () => new Promise((resolve) => (finish = resolve));
  await act(async () => view.result.current.answer("r1", "complete"));
  expect(view.result.current.busy).toBe("r1");
  await say(request("r2"));
  await act(async () => finish(request("r1", "completed")));
  await waitFor(() => expect(view.result.current.busy).toBeNull());
  expect(ids()).toEqual(["r2"]);
});

test("a state that was read before the last event does not undo it", async () => {
  const { now, ids, say, reconnect } = await setUp(request("", "idle"));
  let finish!: (record: object) => void;
  now.status = () => new Promise((resolve) => (finish = resolve));
  await reconnect();
  await say(request("r2"));
  await act(async () => finish(request("", "idle")));
  expect(ids()).toEqual(["r2"]);
});

test("a request that is gone is not answered, because that would end the next one", async () => {
  const { now, view, ids, say } = await setUp(request("r1"));
  await waitFor(() => expect(ids()).toEqual(["r1"]));
  await say(request("r2"));
  const done = jest.spyOn(now, "done");
  await act(async () => view.result.current.answer("r1", "complete"));
  expect(done).not.toHaveBeenCalled();
});
