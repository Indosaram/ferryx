import { describe, expect, it } from "vitest";

import { fileLinkAtCell, parseFileLinkToken } from "./terminalFileLinks";
import type { GridRun } from "./terminalGridProtocol";

const run = (text: string, cells?: number): GridRun => (cells === undefined
  ? { text, fg: null, bg: null, attrs: 0 }
  : { text, fg: null, bg: null, attrs: 0, cells });

describe("terminal file links", () => {
  it.each([
    ["README.md", { path: "README.md" }],
    ["src/main.rs:42:7", { path: "src/main.rs", line: 42 }],
    ["./ui/src/App.tsx:3", { path: "./ui/src/App.tsx", line: 3 }],
    ["/Users/me/repo/Cargo.toml", { path: "/Users/me/repo/Cargo.toml" }],
    ["docs/guide.md.", { path: "docs/guide.md" }],
    ["src/lib:", { path: "src/lib" }],
    ["C:\\repo\\a.ts:9", { path: "C:\\repo\\a.ts", line: 9 }],
    ["Cargo.toml", { path: "Cargo.toml" }],
    ["src/index.js", { path: "src/index.js" }],
    ["./build.js", { path: "./build.js" }],
    ["node_modules/@types/node/index.d.ts", { path: "node_modules/@types/node/index.d.ts" }],
  ])("reads %s as a file", (token, expected) => {
    expect(parseFileLinkToken(token)).toEqual(expected);
  });

  it.each([
    "https://example.com/a.md", "~/notes.md", "1.2", "v1.2.3", "v1.2.3/", "error", "host:path/a.md", "...",
    "github.com", "github.com/Indosaram/ferryx", "www.example.org/a.md", "e.g.", "i.e.", "node.js", "next.js",
    "example.io", "me@example.com", "git@github.com:org/repo.git", "foo.bar",
  ])(
    "does not read %s as a file",
    (token) => {
      expect(parseFileLinkToken(token)).toBeNull();
    },
  );

  it("finds the path under a column across runs and stops at quotes and brackets", () => {
    const runs = [run("see ("), run("src/"), run("a.ts"), run(") now")];
    expect(fileLinkAtCell(runs, 6)).toEqual({ path: "src/a.ts" });
    expect(fileLinkAtCell(runs, 10)).toEqual({ path: "src/a.ts" });
    expect(fileLinkAtCell(runs, 4)).toBeNull();
    expect(fileLinkAtCell(runs, 1)).toBeNull();
    expect(fileLinkAtCell(runs, 40)).toBeNull();
  });

  it("maps columns past wide Hangul cells to the right characters", () => {
    const runs = [run("\ud55c\uae00 ", 5), run("README.md")];
    expect(fileLinkAtCell(runs, 0)).toBeNull();
    expect(fileLinkAtCell(runs, 5)).toEqual({ path: "README.md" });
    expect(fileLinkAtCell(runs, 13)).toEqual({ path: "README.md" });
  });
});
