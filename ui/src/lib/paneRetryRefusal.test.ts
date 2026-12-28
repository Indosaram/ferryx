import { describe, expect, it } from "vitest";
import { paneRetryRefusal } from "./paneContinuity";

describe("a refused pane Retry", () => {
  it("names the surviving agent", () => {
    const text = paneRetryRefusal("PANE_NOT_RESTORABLE", { survivorPid: 4242, survivorCommand: "codex" }, "raw");

    expect(text).toContain("codex, pid 4242");
  });

  it("never shows the code when the owner names nothing", () => {
    expect(paneRetryRefusal("PANE_NOT_RESTORABLE", undefined, "PANE_NOT_RESTORABLE")).not.toContain("PANE_");
  });

  it("leaves other failures as they are", () => {
    expect(paneRetryRefusal("SPAWN_FAILED", {}, "no shell")).toBe("no shell");
  });
});
