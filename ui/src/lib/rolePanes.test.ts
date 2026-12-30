import { describe, expect, it } from "vitest";

import { isHubPane } from "./rolePanes";

describe("isHubPane", () => {
  it("is true for any saved role, one this client does not know included", () => {
    expect(isHubPane({ role: "supervisor" })).toBe(true);
    expect(isHubPane({ role: "worker", name: "fix login" })).toBe(true);
    expect(isHubPane({ role: "webhook", name: "deploy" })).toBe(true);
  });

  it("is false for a pane saved without one or a malformed value", () => {
    expect(isHubPane(undefined)).toBe(false);
    expect(isHubPane(null)).toBe(false);
    expect(isHubPane([{ role: "worker" }])).toBe(false);
    expect(isHubPane({ name: "x" })).toBe(false);
    expect(isHubPane("worker")).toBe(false);
  });
});
