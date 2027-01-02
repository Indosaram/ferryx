import { createRowStore } from "./rowStore";
import type { Row } from "./rows";

const row = (key: string): Row => ({ key }) as unknown as Row;

describe("createRowStore", () => {
  it("notifies row listeners when a subscribed row is removed", () => {
    const store = createRowStore();
    store.set([row("a"), row("b")]);

    let calls = 0;
    const unsubscribe = store.subscribeRow("a", () => {
      calls += 1;
    });

    store.set([row("b")]);
    expect(calls).toBe(1);
    expect(store.row("a")).toBeUndefined();

    store.set([row("b")]);
    expect(calls).toBe(1);
    unsubscribe();
  });
});
