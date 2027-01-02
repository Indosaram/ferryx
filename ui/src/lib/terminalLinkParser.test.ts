import { describe, expect, it } from "vitest";

import { resolveTokenAtCol as resolveDesktopTokenAtCol } from "./linkRouting";
import {
  charRangeAtCells,
  fileLinkAtCell,
  joinWrappedRow,
  parseFileLinkToken,
  resolveTokenAtCol,
  tokenAtCell,
  type GridRunLike,
} from "./terminalLinkParser";

const run = (text: string, cells?: number): GridRunLike =>
  cells === undefined ? { text } : { text, cells };

describe("shared terminalLinkParser", () => {
  it.each([
    ["README.md", { path: "README.md" }],
    ["src/main.rs:42:7", { path: "src/main.rs", line: 42, col: 7 }],
    ["./ui/src/App.tsx:3", { path: "./ui/src/App.tsx", line: 3 }],
    ["/Users/me/repo/Cargo.toml", { path: "/Users/me/repo/Cargo.toml" }],
    ["docs/guide.md.", { path: "docs/guide.md" }],
    ["src/lib:", { path: "src/lib" }],
    ["C:\\repo\\a.ts:9", { path: "C:\\repo\\a.ts", line: 9 }],
    ["Cargo.toml", { path: "Cargo.toml" }],
    ["src/index.js", { path: "src/index.js" }],
    ["./build.js", { path: "./build.js" }],
    ["~/notes.md", { path: "~/notes.md" }],
    ["~/src/app.ts(12,3)", { path: "~/src/app.ts", line: 12, col: 3 }],
    ["src/app.ts(12, 3)", { path: "src/app.ts", line: 12, col: 3 }],
    ["src/main.rs#L42", { path: "src/main.rs", line: 42 }],
    ["Dockerfile", { path: "Dockerfile" }],
    ["Makefile:12", { path: "Makefile", line: 12 }],
    ["node_modules/@types/node/index.d.ts", { path: "node_modules/@types/node/index.d.ts" }],
    ["src/main.rs#L42-L55", { path: "src/main.rs", line: 42 }],
    ["src/main.rs#l12", { path: "src/main.rs", line: 12 }],
    ["file:///Users/me/repo/src/main.rs:42:3", { path: "/Users/me/repo/src/main.rs", line: 42, col: 3 }],
    ["file:///C:/repo/a.ts:9", { path: "C:/repo/a.ts", line: 9 }],
    ["file:///C%3A/repo/a.ts#L12", { path: "C:/repo/a.ts", line: 12 }],
    ["file:///Users/me/repo/a.ts#L42.", { path: "/Users/me/repo/a.ts", line: 42 }],
    ["file:///repo/a%2312.ts", { path: "/repo/a#12.ts" }],
    ["file://localhost/repo/a.ts", { path: "/repo/a.ts" }],
    ["vite.config.mts", { path: "vite.config.mts" }],
    ["src/main.rs:99999999999", { path: "src/main.rs" }],
  ])("parses %s consistently", (token, expected) => {
    expect(parseFileLinkToken(token)).toEqual(expected);
  });

  it.each([
    "https://example.com/a.md",
    "file://other.host/repo/a.ts",
    "1.2",
    "v1.2.3",
    "v1.2.3/",
    "error",
    "host:path/a.md",
    "...",
    "github.com",
    "github.com/Indosaram/ferryx",
    "www.example.org/a.md",
    "e.g.",
    "i.e.",
    "node.js",
    "next.js",
    "example.io",
    "me@example.com",
    "git@github.com:org/repo.git",
    "foo.bar",
    "org/repo#123",
    "Makefile#2",
    "file:///repo/a.ts?raw=1",
    "file:///repo/a%00.ts",
    "C:\\repo\\a.ts:foo",
    "src/app.ts?raw=1",
    "/api/v1/users?limit=20",
    "file:////evil.example/share/a.ts",
    "\\\\evil.example\\share\\a.ts",
    "//evil.example/share/a.ts",
  ])("rejects non-file %s", (token) => {
    expect(parseFileLinkToken(token)).toBeNull();
  });

  it.each([
    ["open https://example.com/docs?q=1 now", 8, { type: "url", target: "https://example.com/docs?q=1" }],
    ["'my folder/file.ts:10'", 4, { type: "file", path: "my folder/file.ts", line: 10, raw: "my folder/file.ts:10" }],
    ["~/src/app.ts(12,3)", 2, { type: "file", path: "~/src/app.ts", line: 12, col: 3, raw: "~/src/app.ts(12,3)" }],
    ["한글 README.md", 6, { type: "file", path: "README.md", raw: "README.md" }],
  ] as const)("resolves %s identically on desktop and phone callers", (line, col, expected) => {
    expect(resolveTokenAtCol(line, col)).toEqual(expected);
    expect(resolveDesktopTokenAtCol(line, col)).toEqual(expected);
    expect(tokenAtCell([run(line)], col)).toEqual(expected);
  });

  it("finds the path under a column across runs and stops at quotes and brackets", () => {
    const runs = [run("see ("), run("src/"), run("a.ts"), run(") now")];
    expect(fileLinkAtCell(runs, 6)).toEqual({ path: "src/a.ts" });
    expect(fileLinkAtCell(runs, 10)).toEqual({ path: "src/a.ts" });
    expect(fileLinkAtCell(runs, 4)).toBeNull();
    expect(fileLinkAtCell(runs, 1)).toBeNull();
    expect(fileLinkAtCell(runs, 40)).toBeNull();
  });

  it("joins soft-wrapped rows and moves the column into the logical line", () => {
    const lines = [
      { runs: [run("see")], wrapped: true },
      { runs: [run("docs/gui")], wrapped: true },
      { runs: [run("de.md")] },
    ];
    const joined = joinWrappedRow(lines, 2, 8, 1);
    expect(joined.col).toBe(17);
    expect(fileLinkAtCell(joined.runs, joined.col)).toEqual({ path: "docs/guide.md" });
    expect(fileLinkAtCell(joinWrappedRow(lines, 0, 8, 1).runs, 1)).toBeNull();
  });

  it("maps inclusive cell columns to a text range across wide characters", () => {
    expect(charRangeAtCells([run("\ud55c\uae00 ", 5), run("abc")], 2, 6)).toEqual({ startChar: 1, endChar: 5 });
    expect(charRangeAtCells([run("abc")], 7, 9)).toBeNull();
  });

  it("maps columns past wide Hangul cells", () => {
    const runs = [run("\ud55c\uae00 ", 5), run("README.md")];
    expect(fileLinkAtCell(runs, 0)).toBeNull();
    expect(fileLinkAtCell(runs, 5)).toEqual({ path: "README.md" });
    expect(fileLinkAtCell(runs, 13)).toEqual({ path: "README.md" });
  });

  it("strips backticks and unmatched ]/} delimiters while preserving balanced IPv6 brackets", () => {
    expect(resolveTokenAtCol("open `http://localhost:5173/app` now", 10)).toEqual({
      type: "url",
      target: "http://localhost:5173/app",
    });
    expect(resolveTokenAtCol("url [http://localhost:5173]", 10)).toEqual({
      type: "url",
      target: "http://localhost:5173",
    });
    expect(resolveTokenAtCol("url {http://localhost:3000/a}", 10)).toEqual({
      type: "url",
      target: "http://localhost:3000/a",
    });
    expect(resolveTokenAtCol("listen http://[::1]:8080/health", 12)).toEqual({
      type: "url",
      target: "http://[::1]:8080/health",
    });
    expect(resolveTokenAtCol("wrapped [http://[::1]:8080/health]", 14)).toEqual({
      type: "url",
      target: "http://[::1]:8080/health",
    });
  });
});
