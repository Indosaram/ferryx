// Checks that ledger.jsonl covers every row in sources/.
//   bun native-app/parity/check.ts            planning: coverage, owners, drop gates, evidence shape
//   bun native-app/parity/check.ts --release  also: every kept row has passing release evidence for this commit
//   bun native-app/parity/check.ts --drift [ref]  commits to the old app since the last inventory review
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";

const REACHABILITY = ["reachable", "UNVERIFIED", "phone-hidden", "desktop-only", "unmounted", "build-only"];
const DROP_KINDS = ["phone-hidden", "desktop-only", "unmounted"];
const PLATFORMS = ["ios", "ipad", "android", "android-tablet", "carplay", "android-auto"];
/** `path:line`, with more lines or ranges after it: `a/b.ts:3-9,14`. */
const CITATION = /([^\s:;(]+\.\w+):(\d+(?:[,-]\d+)*)/;
const LAST_TODO = 32;
const OLD_APP = ["ui/src/remote", "ui/src/mail", "mobile"];
const PRODUCT_PATHS = [":/", ":(top,exclude)native-app/parity"];

export interface Evidence {
  platform: string;
  commit: string;
  build: string;
  result: string;
  artifact: string;
}

export interface Gate {
  kind: string;
  path: string;
  line: number;
  text: string;
  reason: string;
}

export interface Row {
  id: string;
  area: string;
  screen: string;
  behavior: string;
  source: string;
  reachability: string;
  disposition: "port" | "fix" | "drop";
  platforms: string[];
  todo: number | null;
  testId: string | null;
  evidence: Evidence[];
  status: "open" | "unverified" | "dropped" | "passed";
  parent?: string;
  gate?: Gate;
  note?: string;
}

export interface Manifest {
  inventoryCommit: string;
  reviewedCommit: string;
  rows: Record<string, number>;
}

export interface Repo {
  /** The lines of a checked-out file, or null when it does not exist. */
  linesOf(path: string): string[] | null;
  /** True when nothing outside native-app/parity changed between the commit and HEAD. */
  isCurrentCommit(commit: string): boolean;
}

export interface ParityInput {
  manifest: Manifest;
  sources: Record<string, string>;
  ledger: Row[];
}

interface SourceRow {
  id: string;
  behavior: string;
  unverified: boolean;
}

/** The rows of one inventory table: `| XX-1 | screen | behavior | ... | reachability |`. */
export function parseSourceRows(markdown: string): SourceRow[] {
  const rows: SourceRow[] = [];
  for (const line of markdown.split("\n")) {
    if (!/^\| *[A-Z]{2}-\d+ *\|/.test(line)) continue;
    const cells = line
      .trim()
      .slice(1, -1)
      .split(/(?<!\\)\|/)
      .map((cell) => cell.trim().replace(/\\\|/g, "|"));
    rows.push({
      id: cells[0] ?? "",
      behavior: cells[2] ?? "",
      unverified: (cells[cells.length - 1] ?? "").includes("UNVERIFIED"),
    });
  }
  return rows;
}

export function parseLedger(jsonl: string): Row[] {
  return jsonl
    .split("\n")
    .filter((line) => line.trim() !== "")
    .map((line) => JSON.parse(line) as Row);
}

export function checkParity(input: ParityInput, repo: Repo, release = false): string[] {
  const problems: string[] = [];
  const byId = new Map<string, Row>();
  for (const row of input.ledger) {
    if (byId.has(row.id)) problems.push(`${row.id}: listed more than once in the ledger`);
    byId.set(row.id, row);
  }

  const sources = new Map<string, SourceRow>();
  for (const [file, expected] of Object.entries(input.manifest.rows)) {
    const rows = parseSourceRows(input.sources[file] ?? "");
    if (rows.length !== expected) problems.push(`${file}: has ${rows.length} rows, expected ${expected}`);
    for (const row of rows) {
      if (sources.has(row.id)) problems.push(`${row.id}: listed more than once in sources/`);
      sources.set(row.id, row);
      if (!byId.has(row.id)) problems.push(`${row.id}: source row is missing from the ledger`);
    }
  }

  for (const row of input.ledger) problems.push(...checkRow(row, byId, sources.get(row.id), repo));
  problems.push(...checkTestIdReuse(input.ledger));
  if (release) for (const row of input.ledger) problems.push(...checkRelease(row, byId, repo));
  return problems;
}

function checkRow(row: Row, byId: Map<string, Row>, source: SourceRow | undefined, repo: Repo): string[] {
  const problems: string[] = [];
  const fail = (message: string) => problems.push(`${row.id}: ${message}`);

  if (!source) fail("is not in any file in sources/");
  else {
    if (row.behavior !== source.behavior) fail("behavior differs from its source row");
    if (source.unverified !== (row.reachability === "UNVERIFIED")) {
      fail(source.unverified ? "source says UNVERIFIED but the ledger does not" : "UNVERIFIED without the source saying so");
    }
  }
  if (!CITATION.test(row.source)) fail("source has no path:line");
  for (const [, path = "", lines = ""] of row.source.matchAll(new RegExp(CITATION, "g"))) {
    const length = repo.linesOf(path)?.length;
    const last = Math.max(...lines.split(/[,-]/).map(Number));
    if (length === undefined) fail(`source file ${path} does not exist`);
    else if (last > length) fail(`source ${path}:${lines} is past the end of the file, which has ${length} lines`);
  }
  if (!REACHABILITY.includes(row.reachability)) fail(`unknown reachability ${row.reachability}`);

  if (row.disposition === "drop") {
    if (row.status !== "dropped") fail(`dropped row has status ${row.status}`);
    problems.push(...checkGate(row, repo));
  } else if (row.disposition === "port" || row.disposition === "fix") {
    if (row.todo === null || !Number.isInteger(row.todo) || row.todo < 1 || row.todo > LAST_TODO) {
      fail(`${row.disposition} row has no owning todo`);
    }
    if (row.platforms.length === 0) fail("names no platform");
    for (const platform of row.platforms) if (!PLATFORMS.includes(platform)) fail(`unknown platform ${platform}`);
    if (row.status === "dropped") fail(`${row.disposition} row has status dropped`);
    if (row.status === "open" && row.reachability === "UNVERIFIED") fail("UNVERIFIED row has status open");
    if (row.gate) fail("only a dropped row may carry a gate");
  } else {
    fail(`unknown disposition ${String(row.disposition)}`);
  }

  if (row.parent !== undefined) {
    const parent = byId.get(row.parent);
    if (!parent) fail(`parent ${row.parent} is not in the ledger`);
    else {
      if (parent.parent !== undefined) fail(`parent ${row.parent} is itself merged into ${parent.parent}`);
      if (parent.disposition === "drop" || row.disposition === "drop") fail("a dropped row cannot be merged");
      if (parent.todo !== row.todo) fail(`parent ${row.parent} belongs to another todo`);
    }
  }
  return problems;
}

function checkGate(row: Row, repo: Repo): string[] {
  const { gate } = row;
  if (!gate) return [`${row.id}: dropped without a gating path:line`];
  if (!DROP_KINDS.includes(gate.kind) || gate.kind !== row.reachability) {
    return [`${row.id}: only unmounted, desktop-only or phone-hidden rows can be dropped`];
  }
  if (!gate.reason) return [`${row.id}: dropped without a reason`];
  if (!gate.text) return [`${row.id}: gate ${gate.path}:${gate.line} records no text`];
  const lines = repo.linesOf(gate.path);
  if (!lines) return [`${row.id}: gate file ${gate.path} does not exist`];
  const found = lines.flatMap((line, index) => (line.trim() === gate.text ? [index + 1] : []));
  if (found.includes(gate.line)) return [];
  const now = found.length === 0 ? "is no longer in the file" : `is now at line ${found.join(", ")}`;
  return [`${row.id}: gate ${gate.path}:${gate.line} does not hold the recorded text, which ${now}`];
}

/** A test may cover several rows only when they are merged under one parent. */
function checkTestIdReuse(ledger: Row[]): string[] {
  const problems: string[] = [];
  const owners = new Map<string, Row>();
  for (const row of ledger) {
    if (row.testId === null) continue;
    const first = owners.get(row.testId);
    if (!first) owners.set(row.testId, row);
    else if ((first.parent ?? first.id) !== (row.parent ?? row.id)) {
      problems.push(`${row.id}: test id ${row.testId} is already used by ${first.id} and they share no parent row`);
    }
  }
  return problems;
}

function checkRelease(row: Row, byId: Map<string, Row>, repo: Repo): string[] {
  if (row.disposition === "drop") return [];
  const problems: string[] = [];
  // A merged row without a test of its own is proven by its parent.
  const proof = row.testId === null && row.parent !== undefined ? (byId.get(row.parent) ?? row) : row;
  if (row.status !== "passed") problems.push(`${row.id}: status is ${row.status}, not passed`);
  if (!proof.testId) problems.push(`${row.id}: missing a passing test id`);
  if (proof.evidence.length === 0) {
    problems.push(`${row.id}: missing evidence`);
    return problems;
  }
  for (const item of proof.evidence) {
    const label = `${row.id}: ${item.platform} evidence`;
    if (item.result !== "pass") problems.push(`${label} has result ${item.result}`);
    if (item.build !== "release") problems.push(`${label} is from a ${item.build} build`);
    if (!repo.isCurrentCommit(item.commit)) problems.push(`${label} is from another commit (${item.commit})`);
    if (!item.artifact) problems.push(`${label} names no artifact`);
  }
  for (const platform of row.platforms) {
    if (!proof.evidence.some((item) => item.platform === platform)) {
      problems.push(`${row.id}: missing evidence on ${platform}`);
    }
  }
  return problems;
}

export function gitRepo(root: string): Repo {
  const files = new Map<string, string[] | null>();
  const commits = new Map<string, boolean>();
  return {
    linesOf(path) {
      let lines = files.get(path);
      if (lines === undefined) {
        const file = join(root, path);
        lines = existsSync(file) ? readFileSync(file, "utf8").split("\n") : null;
        files.set(path, lines);
      }
      return lines;
    },
    isCurrentCommit(commit) {
      let current = commits.get(commit);
      if (current === undefined) {
        current =
          /^[0-9a-f]{40}$/.test(commit) &&
          tryGit(root, ["merge-base", "--is-ancestor", commit, "HEAD"]) !== null &&
          tryGit(root, ["rev-list", "--full-history", `${commit}..HEAD`, "--", ...PRODUCT_PATHS]) === "" &&
          tryGit(root, ["diff", "--quiet", commit, "HEAD", "--", ...PRODUCT_PATHS]) !== null;
        commits.set(commit, current);
      }
      return current;
    },
  };
}

function git(root: string, args: string[]): string {
  return execFileSync("git", args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "pipe"],
  });
}

/** Null when git reports a failure, which the checks above turn into a problem. */
function tryGit(root: string, args: string[]): string | null {
  try {
    return git(root, args);
  } catch {
    return null;
  }
}

export function readParity(dir: string): ParityInput {
  const manifest = JSON.parse(readFileSync(join(dir, "sources", "manifest.json"), "utf8")) as Manifest;
  const sources: Record<string, string> = {};
  for (const file of Object.keys(manifest.rows)) sources[file] = readFileSync(join(dir, "sources", file), "utf8");
  return { manifest, sources, ledger: parseLedger(readFileSync(join(dir, "ledger.jsonl"), "utf8")) };
}

function printDrift(root: string, manifest: Manifest, ref: string): number {
  const range = `${manifest.reviewedCommit}..${ref}`;
  const commits = git(root, ["log", "--oneline", range, "--", ...OLD_APP]).trim();
  if (commits === "") {
    console.log(`No commits to ${OLD_APP.join(", ")} in ${range}.`);
    return 0;
  }
  console.log(`Add rows for new behavior in these commits, then set reviewedCommit in sources/manifest.json:\n${commits}`);
  return 1;
}

function main(args: string[]): number {
  const root = resolve(__dirname, "..", "..");
  const input = readParity(__dirname);
  if (args[0] === "--drift") return printDrift(root, input.manifest, args[1] ?? "origin/main");
  const unknown = args.filter((arg) => arg !== "--release");
  if (unknown.length > 0) {
    console.error(`Unknown argument: ${unknown.join(" ")}. Use --release or --drift [ref].`);
    return 2;
  }
  const release = args.includes("--release");
  const problems = checkParity(input, gitRepo(root), release);
  for (const problem of problems) console.error(problem);
  const count = (disposition: string) => input.ledger.filter((row) => row.disposition === disposition).length;
  const summary = `${input.ledger.length} rows: ${count("port")} port, ${count("fix")} fix, ${count("drop")} drop`;
  console.log(`${release ? "release" : "planning"}: ${problems.length === 0 ? "OK" : `${problems.length} problems`} (${summary})`);
  return problems.length === 0 ? 0 : 1;
}

if (require.main === module) process.exitCode = main(process.argv.slice(2));
