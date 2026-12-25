import { afterAll, beforeAll, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join, resolve } from "node:path";

const SCRIPT = resolve(import.meta.dir, "../../scripts/verify-rejected-traces.sh");
let binDir;

// Stands in for `bun scripts/run-tlc.mjs --trace SPEC TRACE`: the trace name selects TLC's verdict.
const FAKE_BUN = `#!/bin/sh
case "$4" in
  */invariant.ndjson) echo "Error: Invariant Foo is violated."; exit 12 ;;
  */temporal.ndjson) echo "Error: Temporal property Done was violated."; exit 13 ;;
  */silent.ndjson) exit 12 ;;
esac
echo "Model checking completed. No error has been found."
`;

beforeAll(() => {
  binDir = mkdtempSync(join(tmpdir(), "ferryx-rejected-traces-"));
  writeFileSync(join(binDir, "bun"), FAKE_BUN, { mode: 0o755 });
});

afterAll(() => {
  rmSync(binDir, { recursive: true, force: true });
});

function verify(rows) {
  const proc = Bun.spawnSync(["bash", SCRIPT, "/traces"], {
    env: { ...process.env, PATH: `${binDir}${delimiter}${process.env.PATH}` },
    stdin: Buffer.from(`${rows.join("\n")}\n`),
    stdout: "pipe",
    stderr: "pipe",
  });
  const checked = proc.stdout.toString().split("\n").filter((line) => line.startsWith("Expecting rejection:"));
  return { exitCode: proc.exitCode, checked: checked.length };
}

test("expected rejections pass and every row is checked", () => {
  const rows = ["Spec temporal.ndjson ~Done", "Spec invariant.ndjson Foo", "Spec invariant.ndjson -"];
  expect(verify(rows)).toEqual({ exitCode: 0, checked: 3 });
});

test("an accepted trace or a wrong reason fails without hiding the later rows", () => {
  for (const wrong of [
    "Spec accepted.ndjson Foo",
    "Spec invariant.ndjson Bar",
    "Spec silent.ndjson Foo",
    "Spec invariant.ndjson ~Foo",
  ]) {
    expect(verify([wrong, "Spec invariant.ndjson Foo"])).toEqual({ exitCode: 1, checked: 2 });
  }
});
