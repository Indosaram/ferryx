import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FORBIDDEN, forbiddenEdges, outsideSources, testedCrates, treeFiles, unvendored } from "./crate-policy.mjs";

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

test("a crate naming another repository as its source fails", () => {
  const root = tree({
    "crates/a": '[package]\nname = "a"\nrepository = "https://github.com/Indosaram/keyferryx"\n',
    "crates/b": '[package]\nname = "b"\nrepository = "https://github.com/Indosaram/ferryx"\n',
    "crates/c": '[package]\nname = "c"\n',
  });
  const files = ["crates/a/Cargo.toml", "crates/b/Cargo.toml", "crates/c/Cargo.toml"];
  expect(outsideSources(root, files)).toEqual(["crates/a/Cargo.toml names https://github.com/Indosaram/keyferryx as its source"]);
});

test("no crate of the repository names another repository as its source", () => {
  const root = join(import.meta.dir, "..");
  expect(outsideSources(root, treeFiles(root))).toEqual([]);
});

test("a crate with a test is listed, one without is not", () => {
  const files = ["crates/a/Cargo.toml", "crates/a/src/lib.rs", "crates/b/Cargo.toml", "crates/b/src/lib.rs"];
  expect(testedCrates(files, f => (f.startsWith("crates/a") ? "#[tokio::test]" : ""))).toEqual(["crates/a/Cargo.toml"]);
});

test("server crates forbid app, UI, daemon client, and terminal dependencies", () => {
  for (const crate of ["crates/ferryx-account", "crates/ferryx-relay"]) {
    const clean = tree({
      [crate]: '[dependencies]\nferryx-remote-core = { path = "../ferryx-remote-core" }\n',
      "crates/ferryx-remote-core": "[dependencies]\n",
    });
    expect(forbiddenEdges(clean, FORBIDDEN)).toEqual([]);

    for (const banned of ["ferryx", "tauri", "ferryx-daemon-client", "ferryx-terminal", "ferryx-native-vt"]) {
      const direct = tree({ [crate]: `[dependencies]\n${banned} = "1"\n` });
      expect(forbiddenEdges(direct, FORBIDDEN)).toEqual([
        expect.stringContaining(`${crate} must not depend on ${banned}:`),
      ]);
    }
  }
});

test("src-tauri forbids normal dependencies on server crates while allowing dev-dependencies", () => {
  const devOnly = tree({
    "src-tauri": '[dev-dependencies]\nferryx-account = { path = "../crates/ferryx-account" }\nferryx-relay = { path = "../crates/ferryx-relay" }\n',
    "crates/ferryx-account": "[dependencies]\n",
    "crates/ferryx-relay": "[dependencies]\n",
  });
  expect(forbiddenEdges(devOnly, FORBIDDEN)).toEqual([]);

  const normalDeps = tree({
    "src-tauri": '[dependencies]\nferryx-account = { path = "../crates/ferryx-account" }\n[build-dependencies]\nferryx-relay = { path = "../crates/ferryx-relay" }\n',
    "crates/ferryx-account": "[dependencies]\n",
    "crates/ferryx-relay": "[dependencies]\n",
  });
  expect(forbiddenEdges(normalDeps, FORBIDDEN)).toEqual([
    expect.stringContaining("src-tauri must not depend on ferryx-account:"),
    expect.stringContaining("src-tauri must not depend on ferryx-relay:"),
  ]);
});

test("tauri-runtime-wry must resolve to the vendored copy only", () => {
  const entry = extra => `[[package]]\nname = "tauri-runtime-wry"\nversion = "2.11.4"\n${extra}`;
  const registry = entry('source = "registry+https://github.com/rust-lang/crates.io-index"\n');
  expect(unvendored(entry(""))).toEqual([]);
  for (const lock of [registry, entry("") + registry, ""]) {
    expect(unvendored(lock)).toEqual([expect.stringContaining("src-tauri/vendor/tauri-runtime-wry only")]);
  }
});

test("the repository resolves tauri-runtime-wry to the vendored copy", () => {
  expect(unvendored(readFileSync(join(import.meta.dir, "..", "Cargo.lock"), "utf8"))).toEqual([]);
});
