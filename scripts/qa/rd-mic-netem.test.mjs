import { afterEach, beforeEach, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { netem } from "./rd-mic-netem.mjs";

// A tc that keeps the interface's root qdisc in a file and logs every change.
const FAKE_TC = `#!/bin/sh
state="$(dirname "$0")/qdisc"
case "$2" in
  show) cat "$state" ;;
  add|change) echo "$*" >>"$state.log"; echo "qdisc netem 5d1c: root refcnt 2" >"$state" ;;
  del) echo "$*" >>"$state.log"; echo "qdisc noqueue 0: root refcnt 2" >"$state" ;;
esac
`;

let dir;
let path0;
const state = () => readFile(path.join(dir, "qdisc"), "utf8");
const changes = () => readFile(path.join(dir, "qdisc.log"), "utf8").catch(() => "");

beforeEach(async () => {
  dir = await mkdtemp(path.join(tmpdir(), "rdmic-netem-"));
  await writeFile(path.join(dir, "tc"), FAKE_TC);
  await chmod(path.join(dir, "tc"), 0o755);
  await writeFile(path.join(dir, "qdisc"), "qdisc noqueue 0: root refcnt 2\n");
  path0 = process.env.PATH;
  process.env.PATH = `${dir}:${path0}`;
});

afterEach(async () => {
  process.env.PATH = path0;
  await rm(dir, { recursive: true, force: true });
});

test("the rule is added, changed and removed", async () => {
  const link = netem("veth0", []);
  await link.apply(["loss", "5%"]);
  await link.apply(["delay", "200ms"]);
  await link.clear();

  expect(await state()).toStartWith("qdisc noqueue 0:");
  expect((await changes()).trim().split("\n").map((line) => line.split(" ")[1])).toEqual(["add", "change", "del"]);
});

test("an interface somebody else shaped is left alone", async () => {
  await writeFile(path.join(dir, "qdisc"), "qdisc netem 8001: root refcnt 2\n");
  const link = netem("veth0", []);

  await expect(link.apply(["loss", "5%"])).rejects.toThrow("did not create");
  await link.clear();
  expect(await changes()).toBe("");
});

test("a rule that replaced ours is not deleted", async () => {
  const link = netem("veth0", []);
  await link.apply(["loss", "5%"]);
  await writeFile(path.join(dir, "qdisc"), "qdisc netem 8001: root refcnt 2\n");
  await link.clear();

  expect(await state()).toStartWith("qdisc netem 8001:");
});

test("a harness killed outright leaves no rule behind", async () => {
  const module = path.join(import.meta.dir, "rd-mic-netem.mjs");
  const script = `import { netem } from ${JSON.stringify(module)}; await netem("veth0", []).apply(["loss", "5%"]); console.log("APPLIED"); setInterval(() => {}, 1000);`;
  const harness = spawn(process.execPath, ["-e", script], { stdio: ["ignore", "pipe", "inherit"] });
  await new Promise((resolve) => harness.stdout.once("data", resolve));
  expect(await state()).toStartWith("qdisc netem 5d1c:");

  // The guard holds the other end of the harness's stdout until it is done.
  const closed = new Promise((resolve) => harness.on("close", resolve));
  harness.kill("SIGKILL");
  await closed;
  const { watch } = await import("node:fs");
  let watcher;
  await new Promise((resolve) => {
    const check = () => state().then((text) => text.startsWith("qdisc noqueue") && resolve());
    watcher = watch(path.join(dir, "qdisc"), check);
    check();
  });
  watcher.close();

  expect(await changes()).toContain("qdisc del dev veth0 root");
}, 20_000);
