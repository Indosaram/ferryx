import { afterAll, beforeAll, expect, test } from "bun:test";
import { EventEmitter } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { daytona, envelope, instabox, launchCommand, parseEnvdStream, runFleet, shardProblem } from "./sandbox.mjs";

const frame = (value, flags = 0) => {
  const bytes = envelope(value);
  bytes[0] = flags;
  return bytes;
};
const b64 = text => Buffer.from(text).toString("base64");

test("an envd stream yields the output and the exit status", () => {
  const stream = Buffer.concat([
    frame({ event: { start: { pid: 7 } } }),
    frame({ event: { data: { stdout: b64("star") } } }),
    frame({ event: { data: { stderr: b64("ted") } } }),
    frame({ event: { end: { exitCode: 3 } } }),
    frame({}, 2),
  ]);
  expect(parseEnvdStream(new Uint8Array(stream))).toEqual({ code: 3, out: "started" });
});

test("an envd stream that fails or stops early is not a successful command", () => {
  expect(() => parseEnvdStream(new Uint8Array(frame({ error: { code: "unavailable", message: "gone" } }, 2)))).toThrow("envd: unavailable gone");
  expect(() => parseEnvdStream(new Uint8Array(frame({ event: { start: { pid: 7 } } })))).toThrow("without an exit status");
});

test("the launch command writes the box script with its settings after the shebang", async () => {
  const value = "https://r2/x?a=1&b='$(id)'";
  const script = '#!/usr/bin/env bash\nprintf %s "$BUNDLE_URL"\n';
  const payload = launchCommand(script, { BUNDLE_URL: value }).match(/echo (\S+) \| base64 -d/)[1];
  const sent = Buffer.from(payload, "base64").toString();
  expect(sent.startsWith("#!/usr/bin/env bash\nexport BUNDLE_URL=")).toBe(true);
  const run = Bun.spawn(["bash", "-c", sent], { stdout: "pipe" });
  expect(await new Response(run.stdout).text()).toBe(value);
});

const REV = "a".repeat(40);
const BOX = join(import.meta.dir, "box.sh");
const TIMING = { pollMs: 5, everyMs: 5, probeMs: 60_000, confirmMs: 50, deleteMs: 0, lateMs: 500, attempts: 3 };
const SHARD = { index: 0, shards: 2, commit: REV, listSha: "L", tests: ["a"], passed: 1, ignored: 0, failed: [], complete: true, seconds: 1 };
let dir, bundle;

const tar = async (archive, cwd, ...files) => {
  const code = await Bun.spawn(["tar", "-czf", archive, "-C", cwd, ...files]).exited;
  if (code) throw new Error(`tar exited ${code}`);
};

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), "sandbox-test-"));
  mkdirSync(join(dir, "fleet-out"));
  writeFileSync(join(dir, "fleet-out/bins.json"), JSON.stringify({ exe: "x", commit: REV, listSha: "L" }));
  bundle = join(dir, "fleet.tgz");
  await tar(bundle, dir, "fleet-out/bins.json");
});
afterAll(() => rmSync(dir, { recursive: true, force: true }));

// An S3 bucket in memory whose presigned URLs are served over local HTTP.
function fakeR2(seed = {}) {
  const objects = new Map(Object.entries(seed).map(([k, age]) => [k, { body: new Uint8Array(1), at: Date.now() - age }]));
  const server = Bun.serve({
    port: 0,
    async fetch(req) {
      const key = decodeURIComponent(new URL(req.url).pathname.slice(1));
      if (req.method === "PUT") return objects.set(key, { body: new Uint8Array(await req.arrayBuffer()), at: Date.now() }), new Response();
      return objects.has(key) ? new Response(objects.get(key).body) : new Response("no", { status: 404 });
    },
  });
  return {
    objects,
    put: [],
    presign(key, { method }) {
      if (method === "PUT") this.put.push(key);
      return `${server.url}${key}?X-Amz-Signature=secret`;
    },
    exists: async key => objects.has(key),
    delete: async key => void objects.delete(key),
    file: key => ({ arrayBuffer: async () => objects.get(key).body.slice().buffer }),
    list: async ({ prefix }) => ({ contents: [...objects].filter(([k]) => k.startsWith(prefix)).map(([key, o]) => ({ key, lastModified: new Date(o.at).toISOString() })) }),
  };
}

async function resultArchive(shards) {
  const out = mkdtempSync(join(dir, "result-"));
  writeFileSync(join(out, "result.json"), JSON.stringify({ rc: 0, seconds: 1, peakRssKb: 1024 }));
  writeFileSync(join(out, "box.log"), "box: R2 get ok\n");
  for (const s of shards) writeFileSync(join(out, `shard-${s.index}.json`), JSON.stringify(s));
  const archive = `${out}.tgz`;
  await tar(archive, out, ".");
  return Bun.file(archive).bytes();
}

// A provider whose boxes are entries in a map and whose job is to upload one result.
function fakeCloud({ shards = [SHARD], silent = false, hooks = {} } = {}) {
  const boxes = new Map([["foreign", "dbf4-someone-else-fake"]]);
  const files = new Map(), commands = [], destroyed = [];
  let made = 0;
  const provider = {
    quota: "fake",
    async create(name) {
      const id = `box-${++made}-${name}`;
      if (hooks.create) await hooks.create(name, () => boxes.set(id, name));
      else boxes.set(id, name);
      return id;
    },
    upload: async (id, path, content) => void files.set(path, content),
    async exec(id, command) {
      commands.push(command);
      if (!silent && command.includes("fleet-box.sh")) {
        const url = files.get("/tmp/fleet-box.env").match(/RESULT_URL='([^']*)'/)[1];
        await fetch(url, { method: "PUT", body: await resultArchive(shards) });
      }
      await hooks.launched?.();
      return { code: 0, out: "started" };
    },
    async destroy(id) {
      destroyed.push(id);
      if (hooks.destroy) await hooks.destroy(id, () => boxes.delete(id));
      else boxes.delete(id);
    },
    async list() {
      hooks.list?.(boxes);
      return [...boxes].map(([id, name]) => ({ id, name }));
    },
  };
  return { provider, boxes, commands, files, destroyed };
}

function fleet(clouds, store = fakeR2(), extra = {}) {
  const out = mkdtempSync(join(dir, "out-"));
  const signals = new EventEmitter();
  const providers = Object.fromEntries(Object.entries(clouds).map(([n, c]) => [n, () => c.provider]));
  const code = runFleet({ names: Object.keys(clouds), providers, store, bundle, rev: REV, shards: "2", index: "0", ttl: 120, out, signals, timing: TIMING, ...extra });
  const read = file => JSON.parse(readFileSync(join(out, file), "utf8"));
  return { code, store, signals, read };
}

test("a passing run exits 0 and leaves no box and no object of its own", async () => {
  const cloud = fakeCloud();
  const run = fleet({ fake: cloud });
  expect(await run.code).toBe(0);
  expect([...cloud.boxes.keys()]).toEqual(["foreign"]);
  expect([...run.store.objects.keys()]).toEqual([]);
  expect(run.store.put).toHaveLength(2);
});

test("R2 errors while the result is awaited and read do not cost a healthy box", async () => {
  const store = fakeR2(), cloud = fakeCloud();
  const { exists, file } = store;
  const left = { exists: TIMING.attempts - 1, file: TIMING.attempts - 1 };
  store.exists = async key => {
    if (left.exists-- > 0) throw new Error("503");
    return exists(key);
  };
  store.file = key => ({
    arrayBuffer: async () => {
      if (left.file-- > 0) throw new Error("503");
      return file(key).arrayBuffer();
    },
  });
  expect(await fleet({ fake: cloud }, store).code).toBe(0);
  expect(cloud.destroyed).toHaveLength(1);
});

test("leftovers older than a day go, only under the runner's own prefix", async () => {
  const day = 24 * 3600_000;
  const store = fakeR2({ "dbf-proof/old/fleet.tgz": 2 * day, "dbf-proof/new/fleet.tgz": day / 2, "sccache/old": 2 * day, "dbf-proof-other/old": 2 * day });
  expect(await fleet({ fake: fakeCloud() }, store).code).toBe(0);
  expect([...store.objects.keys()].sort()).toEqual(["dbf-proof-other/old", "dbf-proof/new/fleet.tgz", "sccache/old"]);
});

test("presigned URLs reach the box as a file and never on a command line", async () => {
  const cloud = fakeCloud();
  expect(await fleet({ fake: cloud }).code).toBe(0);
  const sent = cloud.commands.flatMap(c => [c, ...(c.match(/[A-Za-z0-9+/=]{40,}/g) ?? []).map(b => Buffer.from(b, "base64").toString())]);
  expect(sent.filter(text => text.includes("X-Amz-Signature"))).toEqual([]);
  expect(cloud.files.get("/tmp/fleet-box.env")).toContain("X-Amz-Signature");
});

test("a create that fails after the provider made the box, even late, still has it deleted", async () => {
  let lists = 0, appear;
  const late = fakeCloud({
    hooks: {
      create: async (name, add) => { appear = add; throw new Error("504"); },
      list: () => { if (++lists === 3) appear(); },
    },
  });
  const run = fleet({ fake: late });
  expect(await run.code).toBe(1);
  expect(lists).toBeGreaterThanOrEqual(3);
  expect([...late.boxes.keys()]).toEqual(["foreign"]);
  expect(late.destroyed).toHaveLength(1);
});

test("a signal does not end the run before a pending create has finished and its box is deleted", async () => {
  const launched = Promise.withResolvers(), creating = Promise.withResolvers(), release = Promise.withResolvers(), firstGone = Promise.withResolvers();
  const first = fakeCloud({
    silent: true,
    hooks: { launched: launched.resolve, destroy: async (id, drop) => { drop(); firstGone.resolve(); } },
  });
  const second = fakeCloud({ hooks: { create: async (name, add) => { creating.resolve(); await release.promise; add(); } } });
  const run = fleet({ first, second });
  let ended = false;
  run.code.then(() => { ended = true; });
  await Promise.all([launched.promise, creating.promise]);
  run.signals.emit("SIGTERM");
  await firstGone.promise;
  // Everything left of cleaning the first box is promise work, so one turn of the event loop ends it.
  await new Promise(resolve => setImmediate(resolve));
  expect(ended).toBe(false);
  release.resolve();
  expect(await run.code).toBe(130);
  expect([...first.boxes.keys()]).toEqual(["foreign"]);
  expect([...second.boxes.keys()]).toEqual(["foreign"]);
  expect([...run.store.objects.keys()]).toEqual([]);
});

test("a delete that never takes effect is retried a bounded number of times, recorded and fails the run", async () => {
  const cloud = fakeCloud({ hooks: { destroy: async () => {} } });
  const run = fleet({ fake: cloud });
  expect(await run.code).toBe(1);
  expect(cloud.destroyed).toHaveLength(TIMING.attempts);
  expect(run.read("leaks.json")).toMatchObject([{ provider: "fake", box: cloud.destroyed[0] }]);
  expect(run.read("report.json")[0].leaks).toHaveLength(1);
});

test("a delete that fails once is retried", async () => {
  let calls = 0;
  const cloud = fakeCloud({ hooks: { destroy: async (id, drop) => { if (++calls === 1) throw new Error("500"); drop(); } } });
  expect(await fleet({ fake: cloud }).code).toBe(0);
  expect([...cloud.boxes.keys()]).toEqual(["foreign"]);
});

test("a box the list does not show yet is not counted as deleted while the provider still knows it", async () => {
  const cloud = fakeCloud({ hooks: { destroy: async () => {} } });
  const { list } = cloud.provider;
  cloud.provider.list = async () => (await list()).filter(b => b.id === "foreign");
  cloud.provider.gone = async () => false;
  const run = fleet({ fake: cloud });
  expect(await run.code).toBe(1);
  expect(run.read("leaks.json")).toHaveLength(1);
});

test("a delete refused while the box is being created is repeated past the attempt count", async () => {
  let calls = 0;
  const cloud = fakeCloud({ hooks: { destroy: async (id, drop) => { if (++calls <= TIMING.attempts * 3) throw new Error("409"); drop(); } } });
  expect(await fleet({ fake: cloud }, fakeR2(), { timing: { ...TIMING, deleteMs: 60_000 } }).code).toBe(0);
  expect([...cloud.boxes.keys()]).toEqual(["foreign"]);
});

test("Daytona: a signal during create deletes the box although it first refuses and is not listed", async () => {
  const requested = Promise.withResolvers(), release = Promise.withResolvers();
  const real = globalThis.fetch, before = process.env.DAYTONA_TEST_KEY;
  process.env.DAYTONA_TEST_KEY = "k";
  let alive = false, refusals = 2;
  globalThis.fetch = async (url, init) => {
    if (!String(url).startsWith("https://app.daytona.io/")) return real(url, init);
    const path = new URL(url).pathname;
    if (init.method === "POST") {
      requested.resolve();
      await release.promise;
      alive = true;
      return Response.json({ id: "new" });
    }
    if (init.method === "DELETE") {
      if (refusals-- > 0) return Response.json({ statusCode: 409 }, { status: 409 });
      alive = false;
      return Response.json({});
    }
    if (path.endsWith("/sandbox")) return Response.json({ items: [] });
    return alive ? Response.json({ state: "creating" }) : Response.json({ statusCode: 404 }, { status: 404 });
  };
  try {
    const run = fleet({ daytona: { provider: daytona("DAYTONA_TEST_KEY") } });
    await requested.promise;
    run.signals.emit("SIGINT");
    release.resolve();
    expect(await run.code).toBe(130);
    expect(alive).toBe(false);
  } finally {
    globalThis.fetch = real;
    if (before === undefined) delete process.env.DAYTONA_TEST_KEY;
    else process.env.DAYTONA_TEST_KEY = before;
  }
});

test("only a complete, clean shard of this build counts", () => {
  const want = { indices: [0], shards: 2, commit: REV, listSha: "L" };
  expect(shardProblem([SHARD], want)).toBeUndefined();
  for (const found of [[], [{ ...SHARD, index: 1 }], [{ ...SHARD, shards: 3 }], [{ ...SHARD, commit: "b" }], [{ ...SHARD, listSha: "M" }], [{ ...SHARD, complete: false }], [{ ...SHARD, failed: ["a"] }]]) {
    expect(shardProblem(found, want)).toBeString();
  }
  expect(shardProblem([SHARD], { ...want, indices: [0, 1] })).toBeString();
});

test("a box that reports rc 0 without a shard result fails the run", async () => {
  const run = fleet({ fake: fakeCloud({ shards: [] }) });
  expect(await run.code).toBe(1);
  expect(run.read("report.json")[0].rc).toBe(1);
});

test("a bundle built from another revision is refused before any box exists", async () => {
  const cloud = fakeCloud();
  await expect(fleet({ fake: cloud }, fakeR2(), { rev: "b".repeat(40) }).code).rejects.toThrow("was built from");
  expect(cloud.boxes.size).toBe(1);
});

test("an instabox wake that times out stops the sandbox, also when it wakes afterwards", async () => {
  const before = process.env.FLEET_INSTABOX;
  process.env.FLEET_INSTABOX = "roster-box";
  try {
    for (const wakesLate of [false, true]) {
      let state = "stopped", stops = 0, listed = 0;
      const cli = async ([verb]) => {
        const json = value => ({ code: 0, out: "", stdout: JSON.stringify(value) });
        if (verb === "get") return json({ state, autoSuspendAfterSeconds: 1800 });
        if (verb === "start") return { code: 143, out: "timed out", stdout: "" };
        if (verb === "stop") stops++, state = "stopped";
        if (verb === "ls") {
          if (wakesLate && ++listed === 2) state = "running";
          return json([{ name: "roster-box", state }]);
        }
        return { code: 0, out: "", stdout: "" };
      };
      const cloud = { provider: instabox(cli) };
      expect(await fleet({ instabox: cloud }).code).toBe(1);
      expect(stops).toBe(wakesLate ? 2 : 1);
      expect(state).toBe("stopped");
    }
  } finally {
    if (before === undefined) delete process.env.FLEET_INSTABOX;
    else process.env.FLEET_INSTABOX = before;
  }
});

test("an instabox sandbox that is already running is left alone", async () => {
  const before = process.env.FLEET_INSTABOX;
  process.env.FLEET_INSTABOX = "roster-box";
  try {
    const verbs = [];
    const cli = async ([verb]) => {
      verbs.push(verb);
      return { code: 0, out: "", stdout: JSON.stringify(verb === "ls" ? [{ name: "roster-box", state: "running" }] : { state: "running" }) };
    };
    expect(await fleet({ instabox: { provider: instabox(cli) } }).code).toBe(1);
    expect(verbs.filter(v => v !== "get" && v !== "ls")).toEqual([]);
  } finally {
    if (before === undefined) delete process.env.FLEET_INSTABOX;
    else process.env.FLEET_INSTABOX = before;
  }
});

// Runs one function of box.sh with this machine standing in for the box.
async function boxSh(script, env = {}) {
  const p = Bun.spawn(["bash", "-c", `box=$1; set -- none; . "$box"; ${script}`, "_", BOX], { cwd: dir, env: { ...process.env, ...env }, stdout: "pipe", stderr: "pipe" });
  const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
  return { code: await p.exited, out: out + err };
}

test("box.sh reports the R2 get only when the download succeeded", async () => {
  const store = fakeR2();
  const missing = await boxSh("unpack_bundle", { BUNDLE_URL: store.presign("missing", { method: "GET" }) });
  expect(missing.code).not.toBe(0);
  expect(missing.out).not.toContain("R2 get ok");
  await fetch(store.presign("there", { method: "PUT" }), { method: "PUT", body: Bun.file(bundle) });
  const there = await boxSh("unpack_bundle", { BUNDLE_URL: store.presign("there", { method: "GET" }) });
  expect(there).toMatchObject({ code: 0, out: expect.stringContaining("R2 get ok") });
});

test("box.sh reads the URLs from the file and fails a run that left no shard result", async () => {
  for (const withShard of [false, true]) {
    const store = fakeR2();
    const box = mkdtempSync(join(dir, "box-"));
    mkdirSync(join(box, "checkout/fleet-results"), { recursive: true });
    if (withShard) writeFileSync(join(box, "checkout/fleet-results/shard-0.json"), "{}");
    writeFileSync(join(box, "stub.sh"), `printf %s "$BUNDLE_URL" > ${box}/seen\n`);
    writeFileSync(join(box, "urls.env"), `export BUNDLE_URL='bundle-url'\nexport RESULT_URL='${store.presign("result", { method: "PUT" })}'\n`);
    const r = await boxSh(`SELF=${box}/stub.sh ENVFILE=${box}/urls.env CHECKOUT=${box}/checkout; main`, { FLEET_OUT: join(box, "out") });
    expect(r.code).toBe(0);
    expect(readFileSync(join(box, "seen"), "utf8")).toBe("bundle-url");
    await Bun.write(join(box, "got.tgz"), store.objects.get("result").body);
    if (await Bun.spawn(["tar", "-xzf", "got.tgz"], { cwd: box }).exited) throw new Error("tar failed");
    expect(JSON.parse(readFileSync(join(box, "result.json"), "utf8")).rc).toBe(withShard ? 0 : 1);
  }
});

test("delete removes only boxes carrying our prefix", async () => {
  const destroyed = [];
  const names = await (await import("./sandbox.mjs")).deleteOurs({ list: async () => [{ id: "1", name: "dbf4-x" }, { id: "2", name: "other" }, { id: "3", name: "" }], destroy: async id => destroyed.push(id) });
  expect(names).toEqual(["dbf4-x"]);
  expect(destroyed).toEqual(["1"]);
});
