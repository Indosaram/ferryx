import { describe, expect, it } from "vitest";
import { openMailtoCompose, takePendingMailtoDraft } from "../shellTransport";

describe("mailto draft queue", () => {
  it("holds each link until a surface takes it, oldest first and once", () => {
    expect(openMailtoCompose("mailto:a@example.com")).toBe(true);
    expect(openMailtoCompose("mailto:b@example.com")).toBe(true);
    expect(openMailtoCompose("mailto:c@example.com?subject=%")).toBe(false);
    expect(takePendingMailtoDraft()?.to).toEqual(["a@example.com"]);
    expect(takePendingMailtoDraft()?.to).toEqual(["b@example.com"]);
    expect(takePendingMailtoDraft()).toBeNull();
  });
});
