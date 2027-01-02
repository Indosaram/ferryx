import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FORBIDDEN, forbiddenEdges, outsideSources, testedCrates, treeFiles, workStateSqlViolations } from "./crate-policy.mjs";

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

test("only SQL that writes work state is refused", () => {
  const check = source => workStateSqlViolations(["crates/a/src/lib.rs"], () => source, {});
  for (const write of [
    'q("UPDATE supervisor_goals SET phase = ?")',
    'q("UPDATE lanes SET status = ?")',
    'q("INSERT INTO lanes(key,status) VALUES(?,?)")',
    'q("UPDATE {table} SET host_id = ?")',
    'q("{verb} {table} SET host_id = ?")',
    'q("INSERT OR IGNORE INTO {table} (a) VALUES (?)")',
  ]) {
    expect(check(write)).toHaveLength(1);
  }
  expect(check('q("UPDATE lanes SET updated_at = ? WHERE status = ?")')).toEqual([]);
  expect(check("Event::Update { id }; format!(\"turned into {other}\")")).toEqual([]);
});

test("an exempt file may write only its listed columns", () => {
  const file = "crates/a/src/lib.rs";
  const exceptions = { [file]: { reason: "text", columns: ["supervisor_goals.state_detail"] } };
  const check = source => workStateSqlViolations([file], () => source, exceptions);
  expect(check('q("UPDATE supervisor_goals SET state_detail = ? WHERE goal_id = ?")')).toEqual([]);
  for (const write of [
    'q("UPDATE supervisor_goals SET state_detail = ?, phase = ? WHERE goal_id = ?")',
    'q("UPDATE work_blocks SET state_detail = ?")',
    'q("DELETE FROM supervisor_goals")',
  ]) {
    const problems = check(`q("UPDATE supervisor_goals SET state_detail = ?"); ${write}`);
    expect(problems).toEqual([expect.stringContaining("forbidden work-state SQL")]);
  }
  expect(check("")).toEqual([expect.stringContaining("stale work-state SQL exception")]);
});
