import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { forbiddenEdges, testedCrates } from "./crate-policy.mjs";

const tree = crates => {
  const root = mkdtempSync(join(tmpdir(), "crate-policy-"));
  for (const [dir, toml] of Object.entries(crates)) {
    mkdirSync(join(root, dir), { recursive: true });
    writeFileSync(join(root, dir, "Cargo.toml"), toml);
  }
  return root;
};

test("a forbidden edge through a path dependency fails", () => {
  const root = tree({
    "crates/a": '[dependencies]\nb = { path = "../b" }\n',
    "crates/b": "[target.'cfg(unix)'.dependencies]\nwgpu = \"1\"\n",
  });
  expect(forbiddenEdges(root, [["crates/a", ["wgpu"], "no GPU"]])).toEqual(["crates/a must not depend on wgpu: no GPU"]);
  expect(forbiddenEdges(root, [["crates/a", ["tauri"], "no window"]])).toEqual([]);
});

test("the repository has no forbidden edge", () => {
  expect(forbiddenEdges(join(import.meta.dir, ".."))).toEqual([]);
});

test("a crate with a test is listed, one without is not", () => {
  const files = ["crates/a/Cargo.toml", "crates/a/src/lib.rs", "crates/b/Cargo.toml", "crates/b/src/lib.rs"];
  expect(testedCrates(files, f => (f.startsWith("crates/a") ? "#[tokio::test]" : ""))).toEqual(["crates/a/Cargo.toml"]);
});
