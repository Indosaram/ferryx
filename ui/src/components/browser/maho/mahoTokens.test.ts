// @vitest-environment node
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { mahoLayoutCssVars } from "./mahoTokens";

const mahoCssSource = readFileSync(new URL("./maho.css", import.meta.url), "utf8").replace(/\r\n/g, "\n");

describe("mahoTokens and maho.css lockstep", () => {
  it("keeps every layout custom property in maho.css pinned to mahoLayoutCssVars()", () => {
    const match = /\.maho-sidebar\s*\{([\s\S]*?)\}/.exec(mahoCssSource);
    expect(match).not.toBeNull();
    const block = match![1];

    const declared: Record<string, string> = {};
    for (const [, name, value] of block.matchAll(/(--maho-[a-z0-9-]+)\s*:\s*([^;]+);/g)) {
      declared[name] = value.trim();
    }

    expect(declared).toEqual(mahoLayoutCssVars());
  });

  it("declares only --maho-* custom properties (and never --maho-space-*) in maho.css", () => {
    const declaredNames = [...mahoCssSource.matchAll(/(--[a-z0-9-]+)\s*:/g)].map((match) => match[1]);
    expect(declaredNames.length).toBeGreaterThan(0);
    for (const name of declaredNames) {
      expect(name.startsWith("--maho-"), `unexpected custom property ${name}`).toBe(true);
      expect(name.startsWith("--maho-space-"), `retired browser palette token ${name}`).toBe(false);
    }
  });

  it("never declares a :root block in maho.css", () => {
    expect(mahoCssSource).not.toMatch(/(?:^|\n)\s*:root\s*\{/);
  });
});
