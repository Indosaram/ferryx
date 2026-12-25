import { afterEach, expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const tempDirs = [];
afterEach(() => {
  while (tempDirs.length) rmSync(tempDirs.pop(), { recursive: true, force: true });
});

// Runs the script over a source tree of its own: it reads src-tauri/src next to its directory.
function between(alpha) {
  const root = mkdtempSync(join(tmpdir(), "module-graph-"));
  tempDirs.push(root);
  const files = { "alpha.rs": alpha, "beta.rs": "pub struct B;\n", "lib.rs": "mod alpha;\nmod beta;\n" };
  for (const [name, text] of Object.entries(files)) {
    const path = join(root, "src-tauri/src", name);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, text);
  }
  mkdirSync(join(root, "scripts"));
  const script = join(root, "scripts/module-graph.mjs");
  copyFileSync(join(import.meta.dir, "module-graph.mjs"), script);
  const run = Bun.spawnSync([process.execPath, script, "--between", "alpha", "beta"], { stdout: "pipe", stderr: "pipe" });
  return { code: run.exitCode, out: run.stdout.toString() };
}

for (const [name, item] of [
  ["a function's return type", "pub(crate) async fn probe() -> Result<u8, crate::beta::B> {\n    crate::beta::run()\n}"],
  ["a where clause", 'unsafe extern "C" fn probe<T>()\nwhere\n    T: Copy,\n    crate::beta::B: From<T>,\n{\n}'],
  ["an impl", "#[allow(dead_code)]\nimpl From<Pair<u8, crate::beta::B>> for A {}"],
  ["a constant", "const PROBE: Option<Pair<u8, crate::beta::B>> = None;"],
  ["a type alias", "type Probe = Pair<u8, crate::beta::B>;"],
]) {
  test(`a comma inside ${name} does not end a test item`, () => {
    const { code, out } = between(`pub struct A;\n#[cfg(test)]\n${item}\n`);
    expect(out).toContain("alpha -> beta: 0 reference(s)");
    expect(code).toBe(0);
  });
}

test("production code after a test field or item is still counted", () => {
  const { code, out } = between(
    "pub struct A {\n    #[cfg(test)]\n    probe: u8,\n    b: crate::beta::B,\n}\n" +
      "#[cfg(test)]\nfn probe() -> Pair<u8, u8> {}\npub fn run(_: crate::beta::B) {}\n",
  );
  expect(out).toContain("  src-tauri/src/alpha.rs:4\n  src-tauri/src/alpha.rs:8\n");
  expect(code).toBe(1);
});

for (const [name, field] of [
  ["a map", "probe: Map<u8, Vec<crate::beta::B>>,"],
  ["a map over several lines", "probe: Map<\n        u8,\n        crate::beta::B,\n    >,"],
  ["a function returning a pair", "probe: Box<dyn Fn(u8) -> Pair<u8, crate::beta::B>>,"],
  ["a comparison", "probe: 1 < 2,"],
  ["a shift", "probe: 1 << 2,"],
]) {
  test(`a test field holding ${name} ends at its own comma`, () => {
    const { out } = between(`pub struct A {\n    #[cfg(test)]\n    ${field}\n    b: crate::beta::B,\n}\n`);
    expect(out).toContain(`alpha -> beta: 1 reference(s)\n  src-tauri/src/alpha.rs:${3 + field.split("\n").length}\n`);
  });
}
