import { expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// A gh whose first status and log requests are refused by a rate limit that has already reset.
const GH = `#!/usr/bin/env bash
echo "$*" >>"$FAKE_DIR/calls"
refuse() { [ -e "$FAKE_DIR/$1" ] && return 1; : >"$FAKE_DIR/$1"; echo "HTTP 403: API rate limit exceeded" >&2; return 0; }
case "$*" in
  "api -i"*) printf 'x-ratelimit-remaining: 0\\r\\nx-ratelimit-reset: 1\\r\\n' ;;
  *"--json status"*) refuse status && exit 1; echo completed ;;
  *"--json conclusion"*) echo success ;;
  *--log*) refuse log && exit 1; echo "== farm-test ok" ;;
esac
`;

test("farm-test waits out a rate limit instead of failing", async () => {
  const dir = mkdtempSync(join(tmpdir(), "farm-retry-"));
  writeFileSync(join(dir, "gh"), GH);
  chmodSync(join(dir, "gh"), 0o755);
  const p = Bun.spawn(["bash", join(import.meta.dir, "farm-test.sh"), "--attach", "7", "--logdir", dir], {
    env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, FAKE_DIR: dir, FERRYX_FARM_POLL_INTERVAL: "0" },
    stdout: "pipe", stderr: "pipe", timeout: 30_000,
  });
  const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
  expect(await p.exited).toBe(0);
  expect(out).toContain("STATUS: success");
  expect(err).toContain("GitHub unavailable");
  expect(readFileSync(join(dir, "run-7.log"), "utf8")).toContain("== farm-test ok");
});
