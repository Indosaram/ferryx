import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { checkParity, gitRepo, readParity, type Evidence, type ParityInput, type Repo, type Row } from "./check";

const HEAD = "a".repeat(40);
const FILES: Record<string, string[]> = {
  "ui/src/App.tsx": ["", "", "", "", "", "", "  if (desktop) return;"],
  "ui/src/remote/RemoteApp.tsx": ["", "", ""],
};
const repo: Repo = {
  linesOf: (path) => FILES[path] ?? null,
  isCurrentCommit: (commit) => commit === HEAD,
};

const pass = (platform: string, change: Partial<Evidence> = {}): Evidence => ({
  platform,
  commit: HEAD,
  build: "release",
  result: "pass",
  artifact: `runs/${platform}.json`,
  ...change,
});

const row = (id: string, change: Partial<Row> = {}): Row => ({
  id,
  area: "shell",
  screen: "Home",
  behavior: `behavior of ${id}`,
  source: "ui/src/remote/RemoteApp.tsx:1",
  reachability: "reachable",
  disposition: "port",
  platforms: ["ios", "android"],
  todo: 13,
  testId: `test-${id}`,
  evidence: [pass("ios"), pass("android")],
  status: "passed",
  ...change,
});

const dropped = (id: string, change: Partial<Row> = {}): Row =>
  row(id, {
    disposition: "drop",
    reachability: "desktop-only",
    platforms: [],
    todo: null,
    testId: null,
    evidence: [],
    status: "dropped",
    gate: { kind: "desktop-only", path: "ui/src/App.tsx", line: 7, text: "if (desktop) return;", reason: "Desktop only" },
    ...change,
  });

/** Sources that match the given rows, unless a source reachability is given. */
const input = (ledger: Row[], sourceReach: Record<string, string> = {}): ParityInput => ({
  manifest: { inventoryCommit: HEAD, reviewedCommit: HEAD, rows: { "rows.md": ledger.length } },
  sources: {
    "rows.md": ledger
      .map((item) => `| ${item.id} | ${item.screen} | ${item.behavior} | ${sourceReach[item.id] ?? item.reachability} |`)
      .join("\n"),
  },
  ledger,
});

const problems = (ledger: Row[], release = false) => checkParity(input(ledger), repo, release);

describe("the committed ledger", () => {
  const committed = readParity(__dirname);
  const committedRepo = gitRepo(resolve(__dirname, "..", ".."));

  test("passes in planning mode", () => {
    expect(checkParity(committed, committedRepo)).toEqual([]);
  });

  test("a deleted row is named", () => {
    const [first, ...rest] = committed.ledger;
    expect(checkParity({ ...committed, ledger: rest }, committedRepo)).toEqual([
      `${first?.id}: source row is missing from the ledger`,
    ]);
  });
});

describe("planning mode", () => {
  test("accepts ported, fixed, unverified and dropped rows", () => {
    const open: Partial<Row> = { testId: null, evidence: [], status: "open" };
    expect(
      problems([
        row("SH-1", open),
        row("SH-2", { ...open, disposition: "fix" }),
        row("SH-3", { ...open, reachability: "UNVERIFIED", status: "unverified" }),
        dropped("SH-4"),
      ]),
    ).toEqual([]);
  });

  test("a row removed from both sources and ledger is noticed", () => {
    const rows = input([row("SH-1")]);
    rows.manifest.rows["rows.md"] = 2;
    expect(checkParity(rows, repo)).toEqual(["rows.md: has 1 rows, expected 2"]);
  });

  test.each([
    ["a duplicate id", [row("SH-1"), row("SH-1")], /SH-1: listed more than once in the ledger/],
    ["a port row without a todo", [row("SH-1", { todo: null })], /SH-1: port row has no owning todo/],
    ["a fix row without a todo", [row("SH-1", { disposition: "fix", todo: null })], /SH-1: fix row has no owning todo/],
    ["a row without a platform", [row("SH-1", { platforms: [] })], /SH-1: names no platform/],
    ["a drop without a gate", [dropped("SH-1", { gate: undefined })], /SH-1: dropped without a gating path:line/],
    ["a dropped reachable row", [dropped("SH-1", { reachability: "reachable" })], /SH-1: only unmounted/],
    ["a dropped UNVERIFIED row", [dropped("SH-1", { reachability: "UNVERIFIED" })], /SH-1: only unmounted/],
    [
      "a gate whose line says something else",
      [dropped("SH-1", { gate: { kind: "desktop-only", path: "ui/src/App.tsx", line: 7, text: "else", reason: "x" } })],
      /SH-1: gate ui\/src\/App.tsx:7 does not hold the recorded text, which is no longer in the file/,
    ],
    [
      "a gate whose file is gone",
      [dropped("SH-1", { gate: { kind: "desktop-only", path: "ui/src/Gone.tsx", line: 7, text: "x", reason: "x" } })],
      /SH-1: gate file ui\/src\/Gone.tsx does not exist/,
    ],
    [
      "a source whose file is gone",
      [row("SH-1", { source: "ui/src/remote/RemoteApp.tsx:1; ui/src/Gone.tsx:2" })],
      /SH-1: source file ui\/src\/Gone.tsx does not exist/,
    ],
    [
      "a source whose last line is past the end of the file",
      [row("SH-1", { source: "ui/src/remote/RemoteApp.tsx:1-2,4" })],
      /SH-1: source ui\/src\/remote\/RemoteApp.tsx:1-2,4 is past the end of the file, which has 3 lines/,
    ],
    ["a missing parent", [row("SH-1", { parent: "SH-9" })], /SH-1: parent SH-9 is not in the ledger/],
  ])("rejects %s", (_name, ledger, message) => {
    expect(problems(ledger)).toEqual(expect.arrayContaining([expect.stringMatching(message)]));
  });

  test("an UNVERIFIED source row cannot lose that state", () => {
    expect(checkParity(input([row("SH-1")], { "SH-1": "UNVERIFIED (needs a device)" }), repo)).toEqual([
      "SH-1: source says UNVERIFIED but the ledger does not",
    ]);
  });

  test("a test id is reused only under one parent row", () => {
    const shared: Partial<Row> = { testId: "shared" };
    expect(problems([row("SH-1", shared), row("SH-2", { ...shared, parent: "SH-1" })])).toEqual([]);
    expect(problems([row("SH-1", shared), row("SH-2", shared)])).toEqual([
      "SH-2: test id shared is already used by SH-1 and they share no parent row",
    ]);
  });
});

describe("release mode", () => {
  test("accepts release evidence on every platform, also through a parent row", () => {
    expect(
      problems([row("SH-1"), row("SH-2", { parent: "SH-1", testId: null, evidence: [] }), dropped("SH-3")], true),
    ).toEqual([]);
  });

  test.each([
    ["no test id", { testId: null }, "SH-1: missing a passing test id"],
    ["no evidence", { evidence: [] }, "SH-1: missing evidence"],
    ["an open row", { status: "open" as const }, "SH-1: status is open, not passed"],
    [
      "evidence from another commit",
      { evidence: [pass("ios", { commit: "b".repeat(40) }), pass("android")] },
      `SH-1: ios evidence is from another commit (${"b".repeat(40)})`,
    ],
    [
      "a debug build",
      { evidence: [pass("ios"), pass("android", { build: "debug" })] },
      "SH-1: android evidence is from a debug build",
    ],
    ["a failed run", { evidence: [pass("ios", { result: "fail" }), pass("android")] }, "SH-1: ios evidence has result fail"],
    ["a missing platform", { evidence: [pass("ios")] }, "SH-1: missing evidence on android"],
  ])("rejects %s", (_name, change, message) => {
    expect(problems([row("SH-1", change)], true)).toEqual([message]);
  });

  test("a merged row needs its own platforms in the parent's evidence", () => {
    const child = row("SH-2", { parent: "SH-1", testId: null, evidence: [], platforms: ["ipad"] });
    expect(problems([row("SH-1"), child], true)).toEqual(["SH-2: missing evidence on ipad"]);
  });
});

describe("git checkout", () => {
  let dir = "";
  const git = (...args: string[]) =>
    execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", ...args], {
      cwd: dir,
      encoding: "utf8",
    }).trim();
  const commit = (path: string, text: string) => {
    mkdirSync(join(dir, path, ".."), { recursive: true });
    writeFileSync(join(dir, path), text);
    git("add", ".");
    git("commit", "-qm", path);
    return git("rev-parse", "HEAD");
  };

  beforeAll(() => {
    dir = mkdtempSync(join(tmpdir(), "parity-"));
    git("init", "-q");
  });
  afterAll(() => rmSync(dir, { recursive: true, force: true }));

  test("a gate whose line moved in a later commit names the row and the new line", () => {
    commit("ui/src/remote/RemoteApp.tsx", "\n");
    commit("ui/src/App.tsx", `${"\n".repeat(6)}  if (desktop) return;\n`);
    expect(checkParity(input([dropped("SH-1")]), gitRepo(dir))).toEqual([]);

    commit("ui/src/App.tsx", `${"\n".repeat(8)}  if (desktop) return;\n`);
    expect(checkParity(input([dropped("SH-1")]), gitRepo(dir))).toEqual([
      "SH-1: gate ui/src/App.tsx:7 does not hold the recorded text, which is now at line 9",
    ]);
  });

  test("evidence stays valid after ledger commits and expires with any other commit", () => {
    const product = commit("native-app/app.ts", "1");
    commit("native-app/parity/ledger.jsonl", "{}");
    expect(gitRepo(dir).isCurrentCommit(product)).toBe(true);

    const changed = commit("native-app/app.ts", "2");
    expect(gitRepo(dir).isCurrentCommit(product)).toBe(false);
    expect(gitRepo(dir).isCurrentCommit(changed)).toBe(true);

    commit("native-app/app.ts", "1");
    expect(gitRepo(dir).isCurrentCommit(product)).toBe(false);
    expect(gitRepo(dir).isCurrentCommit("HEAD")).toBe(false);
  });
});
