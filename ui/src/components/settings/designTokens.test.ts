import { readdirSync, readFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { describe, expect, it } from "vitest";

import * as primitives from "./primitives";

function collectSettingsSectionFiles(dir: string): string[] {
  const results: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const fullPath = join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...collectSettingsSectionFiles(fullPath));
    } else if (entry.name.endsWith(".tsx") && !entry.name.endsWith(".test.tsx")) {
      results.push(relative(__dirname, fullPath));
    }
  }
  return results.sort();
}

const SECTION_FILES = collectSettingsSectionFiles(__dirname);

describe("settings design tokens and primitives", () => {
  it("does not contain sub-12px font sizes in any settings section", () => {
    for (const filename of SECTION_FILES) {
      const filePath = resolve(__dirname, filename);
      const content = readFileSync(filePath, "utf-8");
      expect(
        content,
        `Expected ${filename} not to contain sub-12px font sizes`,
      ).not.toMatch(/text-\[(?:[0-9]|10|11(?:\.\d+)?)px\]/);
    }
  });

  it("does not contain fractional pixel font sizes in any settings section", () => {
    for (const filename of SECTION_FILES) {
      const filePath = resolve(__dirname, filename);
      const content = readFileSync(filePath, "utf-8");
      expect(
        content,
        `Expected ${filename} not to contain fractional pixel font sizes`,
      ).not.toMatch(/text-\[\d+\.\d+px\]/);
    }
  });

  it("does not contain bare text-xs class in any settings section", () => {
    for (const filename of SECTION_FILES) {
      const filePath = resolve(__dirname, filename);
      const content = readFileSync(filePath, "utf-8");
      expect(
        content,
        `Expected ${filename} not to contain bare text-xs class`,
      ).not.toMatch(/\btext-xs\b/);
    }
  });

  it("exports SettingsGroup from primitives", () => {
    expect((primitives as Record<string, unknown>).SettingsGroup).toBeDefined();
    expect(typeof (primitives as Record<string, unknown>).SettingsGroup).toBe("function");
  });
});
