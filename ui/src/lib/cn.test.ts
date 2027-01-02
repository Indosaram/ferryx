import { describe, expect, it } from "vitest";
import tailwindConfig from "../../tailwind.config.js";
import { cn } from "./cn";

describe("cn", () => {
  it.each(Object.keys(tailwindConfig.theme.extend.fontSize))("keeps the %s font size next to a text colour", (size) => {
    expect(cn(`text-${size}`, "text-chat-foreground")).toBe(`text-${size} text-chat-foreground`);
    expect(cn("text-sm", `text-${size}`)).toBe(`text-${size}`);
  });
});
