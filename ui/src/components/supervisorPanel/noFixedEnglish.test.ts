import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { tr, writeMailLanguageOverride } from "../../mail/app/i18n/language";

const SRC = resolve(import.meta.dirname, "../..");
const SURFACES = ["components/supervisorPanel", "components/supervisorChat", "components/supervisor", "remote/supervisorPanel", "remote/supervisorChat", "remote/chat"];
/** Names that read the same in Korean. */
const KEEP = new Set(["Ferryx Remote", "Img"]);

function tsx(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name !== "__fixtures__" && entry.name !== "__tests__") tsx(path, out);
    } else if (entry.name.endsWith(".tsx") && !entry.name.includes(".test.") && !entry.name.includes("Showcase")) out.push(path);
  }
  return out;
}

describe("the supervisor, chat and phone surfaces", () => {
  it("draw no fixed English label or text that Korean mode cannot replace", () => {
    const found: string[] = [];
    const literal = /(?:aria-label|title|placeholder)=["']([A-Z][^"'{}]*)["']|>\s*([A-Z][a-z][A-Za-z ,.'’…?!:-]+?)\s*</g;
    for (const dir of SURFACES) {
      for (const file of tsx(join(SRC, dir))) {
        readFileSync(file, "utf8").split("\n").forEach((line, index) => {
          if (/^\s*(\/\/|\*)/.test(line)) return;
          for (const match of line.matchAll(literal)) {
            const text = match[1] ?? match[2];
            const before = line[(match.index ?? 0) - 1];
            if (match[2] && (before === "=" || before === "-")) continue;
            if (!KEEP.has(text)) found.push(`${file.slice(SRC.length + 1)}:${index + 1} ${text}`);
          }
        });
      }
    }
    expect(found).toEqual([]);
  });

  it("tr follows the language at each call", () => {
    writeMailLanguageOverride("ko");
    expect(tr("Cancel", "취소")).toBe("취소");
    writeMailLanguageOverride("en");
    expect(tr("Cancel", "취소")).toBe("Cancel");
    writeMailLanguageOverride(null);
  });
});
