// @vitest-environment node
import { describe, expect, it } from "vitest";

import { parseCliOpenRdSharePayload } from "./cliOpenRdShare";

describe("parseCliOpenRdSharePayload", () => {
  it("reads the host, its label and the share", () => {
    const payload = { hostId: "h", label: "Studio", grantId: "ab12" };
    expect(parseCliOpenRdSharePayload(payload)).toEqual(payload);
    expect(parseCliOpenRdSharePayload({ hostId: "h", label: "", grantId: "ab12" })?.label).toBe("h");
  });

  it("refuses a payload that names no host or no share", () => {
    for (const payload of [null, "ab12", {}, { hostId: "h" }, { grantId: "ab12" }, { hostId: "h", grantId: "" }]) {
      expect(parseCliOpenRdSharePayload(payload)).toBeNull();
    }
  });
});
