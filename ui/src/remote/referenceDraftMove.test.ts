import { describe, expect, it } from "vitest";
import { referenceDrafts } from "./chat/referenceDraft";

const pane = (backendSessionId: string) => ({ target: { hostId: "local", ownerId: "owner-move", epoch: "1", backendSessionId } });

describe("moving a draft to the replacement pane", () => {
  it("keeps the older text first when the new pane already holds text", () => {
    referenceDrafts.set(pane("move-old"), "older");
    referenceDrafts.set(pane("move-new"), "newer");

    referenceDrafts.move(pane("move-old"), pane("move-new"));

    expect(referenceDrafts.read(pane("move-new")).text).toBe("older\n\nnewer");
    expect(referenceDrafts.read(pane("move-old")).text).toBe("");
  });
});
