#!/usr/bin/env bun
// Runs test shards of a shard.mjs bundle on disposable sandboxes, with R2 as the data plane.
//   run --bundle fleet.tgz --rev SHA --shards N --index I --providers a,b [--ttl SEC] [--out DIR]
//   list [--providers a,b]     every box each provider reports
//   delete-template            the E2B template `run` builds when it is missing
// The bundle goes to R2 once; a box only ever gets short-lived presigned URLs, never a key. Every
// box is created with the provider's own hard deadline, so a killed client cannot leave one
// running, and is deleted on every exit path and checked against the provider's list.
// Keys come from the environment: SCCACHE_ENDPOINT, SCCACHE_BUCKET, AWS_ACCESS_KEY_ID,
// AWS_SECRET_ACCESS_KEY and the providers' own (E2B_API_KEY, DAYTONA_API_KEY, ...).
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export const PREFIX = "dbf-proof";
const NAME_PREFIX = "dbf4-";
const E2B_TEMPLATE = "dbf4-ubuntu2404";
const BOX_SCRIPT = join(import.meta.dir, "box.sh");

const env = name => {
  const v = process.env[name];
  if (!v) throw new Error(`${name} is not set`);
  return v;
};

async function api(method, url, headers, body, { ok = [], timeout = 90_000 } = {}) {
  const res = await fetch(url, {
    method,
    headers: { ...(body !== undefined && { "content-type": "application/json" }), ...headers },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(timeout),
  });
  const text = await res.text();
  if (!res.ok && !ok.includes(res.status)) throw new Error(`${method} ${new URL(url).pathname} -> ${res.status} ${text.slice(0, 500)}`);
  return text ? JSON.parse(text) : {};
}

async function until(what, deadlineMs, probe, everyMs = 3000) {
  const deadline = Date.now() + deadlineMs;
  for (;;) {
    const v = await probe();
    if (v) return v;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await Bun.sleep(everyMs);
  }
}

// Connect's streaming envelope: one flag byte, a 4-byte big-endian length, then JSON.
export function envelope(value) {
  const body = new TextEncoder().encode(JSON.stringify(value));
  const out = new Uint8Array(5 + body.length);
  new DataView(out.buffer).setUint32(1, body.length);
  out.set(body, 5);
  return out;
}

export function parseEnvdStream(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let out = "", code = null;
  for (let at = 0; at + 5 <= bytes.length;) {
    const flags = view.getUint8(at), length = view.getUint32(at + 1);
    const message = JSON.parse(new TextDecoder().decode(bytes.subarray(at + 5, at + 5 + length)));
    at += 5 + length;
    if (flags & 2) {
      if (message.error) throw new Error(`envd: ${message.error.code} ${message.error.message}`);
      continue;
    }
    const { data, end } = message.event ?? {};
    for (const stream of [data?.stdout, data?.stderr]) if (stream) out += Buffer.from(stream, "base64").toString();
    if (end) code = end.exitCode ?? 0;
  }
  if (code === null) throw new Error("envd: the stream ended without an exit status");
  return { code, out };
}

// The command every provider runs: write box.sh with its settings and start it detached.
export function launchCommand(script, vars) {
  const exports = Object.entries(vars).map(([k, v]) => `export ${k}='${String(v).replaceAll("'", `'\\''`)}'`).join("\n");
  const at = script.indexOf("\n") + 1;
  const payload = Buffer.from(script.slice(0, at) + exports + "\n" + script.slice(at)).toString("base64");
  // The exit status file tells the poller about a box whose upload itself failed.
  return `{ command -v bash && command -v curl; } >/dev/null || apk add --no-cache bash curl tar >/dev/null; umask 022; rm -f /tmp/fleet-box.done; echo ${payload} | base64 -d > /tmp/fleet-box.sh && { nohup sh -c 'bash /tmp/fleet-box.sh; echo $? > /tmp/fleet-box.done' > /tmp/fleet-box.out 2>&1 < /dev/null & } && echo started`;
}

function e2b() {
  const base = "https://api.e2b.app";
  const headers = () => ({ "X-API-Key": env("E2B_API_KEY") });
  const tokens = new Map();
  const templates = () => api("GET", `${base}/templates`, headers());
  const findTemplate = async () => (await templates()).find(t => [...(t.names ?? []), ...(t.aliases ?? [])].some(n => n.split("/").at(-1) === E2B_TEMPLATE));

  // The stock template is Debian 12, older than the builder's glibc.
  async function template() {
    const found = await findTemplate();
    if (found?.buildStatus === "ready" || found?.buildStatus === "uploaded") return found.templateID;
    const made = await api("POST", `${base}/v3/templates`, headers(), { name: E2B_TEMPLATE, cpuCount: 8, memoryMB: 8192 });
    await api("POST", `${base}/v2/templates/${made.templateID}/builds/${made.buildID}`, headers(), { fromImage: "ubuntu:24.04", steps: [] });
    await until("the E2B template build", 900_000, async () => {
      const s = await api("GET", `${base}/templates/${made.templateID}/builds/${made.buildID}/status`, headers());
      if (s.status === "error") throw new Error(`E2B template build failed: ${JSON.stringify(s.reason ?? s.logs?.slice(-5))}`);
      return s.status === "ready";
    }, 10_000);
    return made.templateID;
  }

  return {
    quota: "8 vCPU, 8 GB, about 10 GB disk, 1 h per box",
    async create(name, ttl) {
      const templateID = await template();
      const box = await api("POST", `${base}/v2/sandboxes`, headers(), { templateID, timeout: Math.min(ttl, 3600), autoPause: false, metadata: { name } });
      tokens.set(box.sandboxID, box.envdAccessToken);
      return box.sandboxID;
    },
    async exec(id, command) {
      const res = await fetch("https://sandbox.e2b.app/process.Process/Start", {
        method: "POST",
        headers: {
          "content-type": "application/connect+json", "connect-protocol-version": "1",
          "E2b-Sandbox-Id": id, "E2b-Sandbox-Port": "49983", "X-Access-Token": tokens.get(id),
        },
        body: envelope({ process: { cmd: "/bin/bash", args: ["-c", command] } }),
        signal: AbortSignal.timeout(90_000),
      });
      if (!res.ok) throw new Error(`envd -> ${res.status} ${(await res.text()).slice(0, 300)}`);
      return parseEnvdStream(new Uint8Array(await res.arrayBuffer()));
    },
    destroy: id => api("DELETE", `${base}/sandboxes/${id}`, headers(), undefined, { ok: [404] }),
    list: async () => (await api("GET", `${base}/v2/sandboxes?state=running,paused&limit=100`, headers())).map(s => ({ id: s.sandboxID, name: s.metadata?.name ?? "" })),
    async deleteTemplate() {
      const found = await findTemplate();
      if (found) await api("DELETE", `${base}/templates/${found.templateID}`, headers(), undefined, { ok: [404] });
      return found?.templateID;
    },
  };
}

function daytona(keyName) {
  const base = "https://app.daytona.io/api";
  const headers = () => ({ authorization: `Bearer ${env(keyName)}` });
  const toolbox = new Map();
  return {
    quota: "4 vCPU, 8 GB, 10 GB disk; nproc shows the host's cores",
    async create(name, ttl) {
      const minutes = Math.ceil(ttl / 60);
      const made = await api("POST", `${base}/sandbox`, headers(), {
        name, buildInfo: { dockerfileContent: "FROM ubuntu:24.04\n" }, cpu: 4, memory: 8, disk: 10,
        autoStopInterval: minutes, autoDeleteInterval: 0, ttlMinutes: minutes,
      });
      return made.id;
    },
    async started(id) {
      const box = await until("the Daytona sandbox", 600_000, async () => {
        const s = await api("GET", `${base}/sandbox/${id}`, headers());
        if (["error", "build_failed"].includes(s.state)) throw new Error(`sandbox ${s.state}: ${s.errorReason}`);
        return s.state === "started" && s;
      });
      toolbox.set(id, box.toolboxProxyUrl);
    },
    async exec(id, command) {
      const r = await api("POST", `${toolbox.get(id)}/${id}/process/execute`, headers(), { command: `bash -c "echo ${Buffer.from(command).toString("base64")} | base64 -d | bash"`, timeout: 60 });
      return { code: r.exitCode, out: r.result ?? "" };
    },
    destroy: id => api("DELETE", `${base}/sandbox/${id}`, headers(), undefined, { ok: [404, 409] }),
    async list() {
      const r = await api("GET", `${base}/sandbox?limit=100`, headers());
      return (r.items ?? r).filter(s => s.state !== "destroyed").map(s => ({ id: s.id, name: s.name, state: s.state }));
    },
  };
}

function freestyle() {
  const base = "https://api.freestyle.sh/v5/vms";
  const headers = () => ({ authorization: `Bearer ${env("FREESTYLE_API_KEY")}` });
  return {
    quota: "4 vCPU, 8 GB, 32 GB disk",
    async create(name, ttl) {
      const vm = await api("POST", base, headers(), {
        slug: name, displayName: name, ttlSeconds: ttl,
        firewall: { rules: [{ action: "allow", source: {}, destination: { public: true } }] },
      });
      return vm.id;
    },
    async exec(id, command) {
      const r = await api("POST", `${base}/${id}/exec-await`, headers(), { command, timeoutMs: 60_000 });
      return { code: r.statusCode, out: `${r.stdout ?? ""}${r.stderr ?? ""}` };
    },
    destroy: id => api("DELETE", `${base}/${id}`, headers(), undefined, { ok: [404] }),
    list: async () => (await api("GET", `${base}?limit=100`, headers())).vms.map(v => ({ id: v.id, name: v.slug ?? "", state: v.state })),
  };
}

function blaxel() {
  const base = "https://api.blaxel.ai/v0/sandboxes";
  const headers = () => ({ authorization: `Bearer ${env("BL_API_KEY")}`, "X-Blaxel-Workspace": env("BL_WORKSPACE") });
  const urls = new Map();
  return {
    quota: "4 GB for the whole account, 2 vCPU, disk carved from that memory",
    async create(name, ttl) {
      await api("POST", base, headers(), {
        metadata: { name },
        spec: {
          region: "us-pdx-1", runtime: { image: "blaxel/base-image:latest", memory: 4096 },
          lifecycle: { expirationPolicies: [{ type: "ttl-max-age", value: `${Math.ceil(ttl / 60)}m`, action: "delete" }] },
        },
      });
      return name;
    },
    async started(id) {
      const box = await until("the Blaxel sandbox", 600_000, async () => {
        const s = await api("GET", `${base}/${id}`, headers());
        if (s.status === "FAILED") throw new Error("sandbox FAILED");
        return s.status === "DEPLOYED" && s;
      });
      urls.set(id, box.metadata.url);
    },
    // Without a keepAlive process the VM freezes seconds after the last request, the job with it.
    hold: (id, ttl) => api("POST", `${urls.get(id)}/process`, headers(), { command: "sh -c 'until [ -f /tmp/fleet-box.done ]; do sleep 5; done'", keepAlive: true, timeout: ttl, waitForCompletion: false }),
    async exec(id, command) {
      const r = await api("POST", `${urls.get(id)}/process`, headers(), { command: `sh -c "echo ${Buffer.from(command).toString("base64")} | base64 -d | sh"`, waitForCompletion: true, timeout: 60 });
      return { code: r.exitCode, out: r.logs ?? r.stdout ?? "" };
    },
    destroy: id => api("DELETE", `${base}/${id}`, headers(), undefined, { ok: [404] }),
    async list() {
      const r = await api("GET", base, headers());
      return (r.data ?? r).map(s => ({ id: s.metadata.name, name: s.metadata.name, state: s.status }));
    },
  };
}

function computesdk() {
  // The SDK refreshes the `compute login` token; scripts/test-fleet/package.json installs it.
  const sdk = async () => (await import("computesdk")).compute.instances;
  const boxes = new Map();
  return {
    quota: "size large: 8 GB, 16 GB disk, Debian 12 image",
    async create(_name, ttl) {
      // Its image is Debian, so box.sh chroots; lithosbox containers may not mount /proc.
      const box = await (await sdk()).create({ size: "large", timeout: ttl * 1000, ignore: ["lithosbox"] });
      boxes.set(box.sandboxId, box);
      return box.sandboxId;
    },
    async exec(id, command) {
      const r = await boxes.get(id).runCommand(command, { timeout: 60_000 });
      return { code: r.exitCode, out: `${r.stdout}${r.stderr}` };
    },
    destroy: async id => (await sdk()).destroy(id),
    // The platform keeps no caller-chosen name.
    list: async () => (await (await sdk()).list()).map(s => ({ id: s.instanceId ?? s.sandboxId, name: "" })),
  };
}

// The free plan holds one instabox sandbox, so this reuses the one named by FLEET_INSTABOX (a roster
// host) instead of creating: woken for the run, cleaned and stopped after it. It has NO hard
// deadline: sandbox timeouts are gone and maxRunMinutes is paid, and idle auto-suspend left it
// running 42 minutes after a killed client. So it only runs when asked for by name.
function instabox() {
  const cli = async (args, stdin) => {
    const p = Bun.spawn(["instabox", ...args], { stdin: stdin === undefined ? "ignore" : new Blob([stdin]), stdout: "pipe", stderr: "pipe", timeout: 300_000 });
    const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
    return { code: await p.exited, out: out + err, stdout: out };
  };
  const json = async args => {
    const r = await cli([...args, "--json"]);
    if (r.code) throw new Error(`instabox ${args.join(" ")}: ${r.out.trim()}`);
    return JSON.parse(r.stdout);
  };
  const exec = (id, command) => cli(["exec", id, "--timeout", "60", "--stdin", "--", "bash"], command);
  return {
    quota: "4 vCPU, 8 GB, 20 GB; one reused sandbox on the free plan",
    reused: true,
    // Its image leaves about 3 GB free on the root disk, too little for the unpacked bundle.
    vars: { FLEET_TMPFS: "6g" },
    async create() {
      const name = env("FLEET_INSTABOX");
      const box = await json(["get", name]);
      const wake = { stopped: "start", suspended: "resume", paused: "resume" }[box.state];
      if (!wake) throw new Error(`instabox ${name} is ${box.state}: someone else is using it`);
      if (!box.autoSuspendAfterSeconds) throw new Error(`instabox ${name} has no idle auto-suspend, so nothing would ever stop it`);
      const r = await cli([wake, name]);
      if (r.code) throw new Error(`instabox ${wake} ${name}: ${r.out.trim()}`);
      return name;
    },
    exec,
    async destroy(id) {
      // The sandbox outlives the run, so kill whatever still runs in the chroot and remove only box.sh's files.
      await exec(id, "for p in /proc/[0-9]*; do [ \"$(sudo readlink $p/root)\" = /ubuntu2404 ] && sudo kill -KILL ${p##*/}; done; sudo pkill -KILL -f '/tmp/fleet-box[.]sh'; sudo rm -rf --one-file-system /ubuntu2404 /tmp/fleet-* /home/runner/work/ferryx; true");
      const r = await cli(["stop", id]);
      if (r.code) throw new Error(`instabox stop ${id}: ${r.out.trim()}`);
    },
    list: async () => (await json(["ls"])).filter(b => b.state !== "stopped").map(b => ({ id: b.name, name: b.name, state: b.state })),
  };
}

export const PROVIDERS = {
  e2b, daytona: () => daytona("DAYTONA_API_KEY"), "daytona-alt": () => daytona("DAYTONA_ALT_API_KEY"),
  freestyle, blaxel, computesdk, instabox,
};
// What `run` uses unasked: the providers with their own hard TTL, a free quota and room for the bundle.
const RUN_DEFAULT = "e2b,daytona,daytona-alt,freestyle";

const r2 = () => new Bun.S3Client({
  endpoint: env("SCCACHE_ENDPOINT"), bucket: env("SCCACHE_BUCKET"), region: "auto",
  accessKeyId: env("AWS_ACCESS_KEY_ID"), secretAccessKey: env("AWS_SECRET_ACCESS_KEY"),
});

async function stage(store, key, path) {
  const size = Bun.file(path).size;
  if (!size) throw new Error(`${path} is missing or empty`);
  if (await store.exists(key) && (await store.stat(key)).size === size) return console.log(`sandbox: ${key} already in R2 (${size} bytes)`);
  const started = Date.now();
  // One streamed PUT: Bun 1.4.0's S3 multipart upload of a 500 MB file stalled with no connection.
  const res = await fetch(store.presign(key, { method: "PUT", expiresIn: 3600 }), { method: "PUT", body: Bun.file(path), signal: AbortSignal.timeout(1_800_000) });
  if (!res.ok) throw new Error(`R2 put ${key} -> ${res.status} ${(await res.text()).slice(0, 300)}`);
  console.log(`sandbox: R2 put ${key}, ${size} bytes in ${(Date.now() - started) / 1000}s`);
}

// Boxes this process made and has not yet seen disappear.
const live = new Map();

async function remove(provider, p, id) {
  try {
    await p.destroy(id);
    await until(`${provider} to drop ${id}`, 120_000, async () => !(await p.list()).some(b => b.id === id));
    live.delete(id);
    console.log(`sandbox: ${provider} ${id} ${p.reused ? "cleaned and stopped" : "deleted"}, gone from the provider's list`);
  } catch (e) {
    console.log(`sandbox: ${provider} ${id} NOT CONFIRMED DELETED: ${e.message}; its TTL still applies`);
  }
}

async function onProvider(provider, ctx) {
  const p = PROVIDERS[provider]();
  const { store, run, ttl, bundleKey, out, vars } = ctx;
  const resultKey = `${PREFIX}/${run}/${provider}.tgz`;
  const started = Date.now();
  const report = { provider, quota: p.quota, rc: null };
  let id;
  try {
    id = await p.create(`${NAME_PREFIX}${run}-${provider}`, ttl);
    live.set(id, { provider, p });
    report.box = id;
    console.log(`sandbox: ${provider} ${id} created, ttl ${ttl}s`);
    await p.started?.(id);
    const command = launchCommand(readFileSync(BOX_SCRIPT, "utf8"), {
      ...vars, ...p.vars, FLEET_MACHINE: provider,
      BUNDLE_URL: store.presign(bundleKey, { method: "GET", expiresIn: ttl }),
      RESULT_URL: store.presign(resultKey, { method: "PUT", expiresIn: ttl }),
    });
    const launch = await p.exec(id, command);
    if (launch.code !== 0 || !launch.out.includes("started")) throw new Error(`launch exited ${launch.code}: ${launch.out.slice(-800)}`);
    await p.hold?.(id, ttl);
    let seen = "", finished = "", errors = 0, next = Date.now() + 45_000;
    await until("the result in R2", Math.max(60_000, ttl * 1000 - (Date.now() - started) - 60_000), async () => {
      if (await store.exists(resultKey)) return true;
      if (Date.now() < next) return false;
      next = Date.now() + 45_000;
      try {
        const probe = (await p.exec(id, "cat /tmp/fleet-box.done 2>/dev/null; echo '|'; grep -h '^box: phase' /tmp/fleet-result/box.log 2>/dev/null | tail -n 1; tail -n 1 /tmp/fleet-result/box.log /tmp/fleet-box.out 2>/dev/null")).out;
        const [done, ...rest] = probe.split("|");
        const tail = rest.join("|").trim();
        if (tail !== seen) console.log(`sandbox: ${provider} ${(seen = tail).replace(/\s*\n\s*/g, " | ").slice(0, 300)}`);
        errors = 0;
        // Finished without a result in R2: only the box's own log can say why.
        if (done.trim() && !(await store.exists(resultKey))) finished = `the box finished with status ${done.trim()} and uploaded nothing: ${tail.slice(-600)}`;
      } catch (e) {
        if (++errors >= 4) throw new Error(`the box stopped answering: ${e.message}`);
      }
      if (finished) throw new Error(finished);
      return false;
    }, 10_000);
    const dir = join(out, provider);
    mkdirSync(dir, { recursive: true });
    await Bun.write(join(dir, "result.tgz"), await store.file(resultKey).arrayBuffer());
    if (await Bun.spawn(["tar", "-xzf", "result.tgz"], { cwd: dir }).exited) throw new Error("the result archive did not unpack");
    Object.assign(report, JSON.parse(readFileSync(join(dir, "result.json"), "utf8")));
    const log = readFileSync(join(dir, "box.log"), "utf8");
    report.r2get = /^box: R2 get ok/m.test(log);
    report.r2put = true;
    for (const f of new Bun.Glob("shard-*.json").scanSync(dir)) {
      const s = JSON.parse(readFileSync(join(dir, f), "utf8"));
      report.shard = { index: s.index, shards: s.shards, commit: s.commit, listSha: s.listSha, tests: s.tests.length, passed: s.passed, ignored: s.ignored, failed: s.failed, complete: s.complete, seconds: s.seconds };
    }
    if (report.rc !== 0) report.error = log.trimEnd().split("\n").slice(-8).join("\n");
  } catch (e) {
    report.error = e.message;
  } finally {
    if (id) await remove(provider, p, id);
  }
  report.wallSeconds = (Date.now() - started) / 1000;
  return report;
}

export function summary(r) {
  const s = r.shard;
  const tests = s ? `${s.passed}/${s.tests} passed, ${s.failed.length} failed, ${s.seconds}s` : "no shard result";
  return `sandbox: ${r.provider} rc=${r.rc} ${tests}, box ${r.seconds ?? "?"}s, wall ${r.wallSeconds}s, peak RSS ${r.peakRssKb ? Math.round(r.peakRssKb / 1024) : "?"} MB${r.error ? `\n  ${r.error.replaceAll("\n", "\n  ")}` : ""}`;
}

async function main() {
  const [mode, ...rest] = process.argv.slice(2);
  const o = { providers: mode === "run" ? RUN_DEFAULT : Object.keys(PROVIDERS).join(","), ttl: "1800", shards: "24", index: "0" };
  for (let i = 0; i < rest.length; i += 2) o[rest[i].replace(/^--/, "")] = rest[i + 1];
  const names = o.providers.split(",");
  const unknown = names.filter(n => !PROVIDERS[n]);
  if (unknown.length) throw new Error(`unknown provider ${unknown.join(",")}; known: ${Object.keys(PROVIDERS).join(",")}`);
  if (mode === "list") {
    for (const n of names) {
      try {
        const boxes = await PROVIDERS[n]().list();
        console.log(`sandbox: ${n} ${boxes.length} box(es) ${JSON.stringify(boxes)}`);
      } catch (e) {
        console.log(`sandbox: ${n} list failed: ${e.message}`);
        process.exitCode = 1;
      }
    }
  } else if (mode === "delete-template") {
    console.log(`sandbox: E2B template ${(await e2b().deleteTemplate()) ?? "not found"} deleted`);
  } else if (mode === "run" && o.bundle && /^[0-9a-f]{40}$/.test(o.rev ?? "")) {
    const run = Date.now().toString(36);
    const store = r2();
    const bundleKey = `${PREFIX}/${o.rev}/fleet.tgz`;
    const out = o.out ?? join(homedir(), ".cache/test-fleet", `sandbox-${run}`);
    mkdirSync(out, { recursive: true });
    await stage(store, bundleKey, o.bundle);
    for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
      process.once(signal, async () => {
        await Promise.all([...live].map(([id, b]) => remove(b.provider, b.p, id)));
        process.exit(130);
      });
    }
    const ctx = { store, run, ttl: Number(o.ttl), bundleKey, out, vars: { REV: o.rev, SHARDS: o.shards, INDEX: o.index } };
    console.log(`sandbox: run ${run}, shard ${o.index}/${o.shards} of ${o.rev.slice(0, 9)} on ${names.join(",")}, results ${out}`);
    const reports = await Promise.all(names.map(async n => {
      const r = await onProvider(n, ctx).catch(e => ({ provider: n, rc: null, error: e.message }));
      console.log(summary(r));
      return r;
    }));
    writeFileSync(join(out, "report.json"), JSON.stringify(reports, null, 2));
    process.exit(reports.every(r => r.rc === 0) ? 0 : 1);
  } else {
    console.error("usage: sandbox.mjs run --bundle FILE --rev SHA40 [--shards N --index I --providers a,b --ttl SEC --out DIR] | list | delete-template");
    process.exit(2);
  }
}

if (import.meta.main) await main();
