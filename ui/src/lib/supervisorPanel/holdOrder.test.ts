// @vitest-environment node
import { describe, expect, it } from "vitest";

import {
  commitReorder,
  freezeListMembership,
  orderedKeys,
  reconcileHoldOrder,
  type HoldItem,
} from "./holdOrder";

const item = (key: string, band: HoldItem["band"]): HoldItem => ({ key, band });

describe("holdOrder", () => {
  it("commits the natural order band by band, blocking first", () => {
    const order = commitReorder([item("w1", "working"), item("b1", "blocking"), item("u1", "unread"), item("f1", "failed")]);
    expect(orderedKeys(order)).toEqual(["b1", "f1", "u1", "w1"]);
  });

  it("keeps every row in place inside its band when activity reorders the natural order", () => {
    const committed = commitReorder([item("a", "working"), item("b", "working"), item("c", "working")]);
    // The newest activity moved c to the front of the natural order: the committed order holds.
    const next = reconcileHoldOrder(committed, [item("c", "working"), item("a", "working"), item("b", "working")]);
    expect(next).toBe(committed);
    expect(orderedKeys(next)).toEqual(["a", "b", "c"]);
  });

  it("appends a new arrival to the tail of its band and moves a band change to the new band's tail", () => {
    const committed = commitReorder([item("b1", "blocking"), item("w1", "working"), item("w2", "working")]);
    const next = reconcileHoldOrder(committed, [
      item("b2", "blocking"),
      item("b1", "blocking"),
      item("w2", "blocking"),
      item("w1", "working"),
      item("w3", "working"),
    ]);
    expect(next.blocking).toEqual(["b1", "b2", "w2"]);
    expect(next.working).toEqual(["w1", "w3"]);
  });

  it("drops rows that left, and a deliberate commit resets to the natural order", () => {
    const committed = commitReorder([item("a", "seen"), item("b", "seen")]);
    expect(orderedKeys(reconcileHoldOrder(committed, [item("b", "seen")]))).toEqual(["b"]);
    expect(orderedKeys(commitReorder([item("b", "seen"), item("a", "seen")]))).toEqual(["b", "a"]);
  });

  it("freezes order and membership while held and counts new blocking arrivals", () => {
    const frozen = ["a", "b"];
    const live = [item("c", "blocking"), item("b", "working"), item("d", "working")];
    const held = freezeListMembership({ frozen, live }, true);
    // a left the data and c, d arrived: nothing moves or vanishes under the pointer.
    expect(held.keys).toEqual(["a", "b"]);
    expect(held.pendingUrgentCount).toBe(1);

    const released = freezeListMembership({ frozen, live }, false);
    expect(released.keys).toEqual(["c", "b", "d"]);
    expect(released.pendingUrgentCount).toBe(0);
  });

  it("lets a deep-link target bypass the hold without shifting the frozen rows", () => {
    const live = [item("alert", "blocking"), item("a", "working")];
    const held = freezeListMembership({ frozen: ["a"], live, revealKey: "alert" }, true);
    expect(held.keys).toEqual(["a", "alert"]);
    expect(held.revealKey).toBe("alert");
    expect(held.pendingUrgentCount).toBe(0);
    expect(freezeListMembership({ frozen: ["a"], live, revealKey: "gone" }, true).revealKey).toBeNull();
  });
});
