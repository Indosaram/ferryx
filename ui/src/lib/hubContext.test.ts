import { describe, expect, it } from "vitest";

import { withoutHubContext } from "./hubContext";

const key = "0123456789abcdef0123456789abcdef";
const block = (close: string) => `<ferryx-hub-context v="2" key="${key}">\nmemory\n</ferryx-hub-context key="${close}">\n\nhello`;

describe("hub context block", () => {
  it("hides the block with its own key at the very start", () => {
    expect(withoutHubContext(block(key))).toBe("hello");
  });

  it("keeps a block that does not close with its key or does not start the message", () => {
    const other = block("f".repeat(32));
    expect(withoutHubContext(other)).toBe(other);
    const quoted = `see ${block(key)}`;
    expect(withoutHubContext(quoted)).toBe(quoted);
  });
});
