#!/usr/bin/env bun
// Runs test shards of a shard.mjs bundle on disposable sandboxes, with R2 as the data plane.
//   run --bundle fleet.tgz --rev SHA --shards N --index I --providers a,b [--ttl SEC] [--out DIR]
//   list [--providers a,b]     every box each provider reports
//   delete-template            the E2B template `run` builds when it is missing
// A box only ever gets short-lived presigned URLs, never a key, and gets them as a file through the
// provider's file API, so they are on no command line. Every box is registered by its name before
// the create call and is deleted on every exit path (failed create and signals included), checked
// against the provider's list; its hard deadline covers a killed client. R2 objects live one run.
// Exits 1 when a shard is not proven passed or a box or object may be left behind.
// Keys come from the environment: SCCACHE_ENDPOINT, SCCACHE_BUCKET, AWS_ACCESS_KEY_ID,
// AWS_SECRET_ACCESS_KEY and the providers' own (E2B_API_KEY, DAYTONA_API_KEY, ...).
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export const PREFIX = "dbf-proof";
export const NAME_PREFIX = "dbf4-";
const E2B_TEMPLATE = "dbf4-ubuntu2404";
const BOX_SCRIPT = join(import.meta.dir, "box.sh");

// The keys every fleet tool reads; what the environment already has wins.
export function loadKeys(home = homedir()) {
  for (const file of [".config/sccache/s3.env", ".config/compute-secrets.env"]) {
    const path = join(home, file);
    if (!existsSync(path)) continue;
    for (const m of readFileSync(path, "utf8").matchAll(/^\s*(?:export\s+)?([A-Za-z_]\w*)=(.*)$/gm)) process.env[m[1]] ??= m[2].trim().replace(/^(["'])(.*)\1$/, "$2");
  }
}

const env = name => {
  const v = process.env[name];
  if (!v) throw new Error(`${name} is not set`);
  return v;
};

async function send(method, url, headers, content, path) {
  const form = new FormData();
  form.append("file", new Blob([content]), path.split("/").at(-1));
  const res = await fetch(url, { method, headers, body: form, signal: AbortSignal.timeout(90_000) });
  if (!res.ok) throw new Error(`${method} ${new URL(url).pathname} -> ${res.status} ${(await res.text()).slice(0, 300)}`);
}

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

export const shellExports = vars => Object.entries(vars).map(([k, v]) => `export ${k}='${String(v).replaceAll("'", `'\\''`)}'`).join("\n");

// Where box.sh reads what must not be on a command line.
const BOX_ENV = "/tmp/fleet-box.env";

// The command every provider runs: write box.sh with its settings and start it detached.
export function launchCommand(script, vars) {
  const exports = shellExports(vars);
  const at = script.indexOf("\n") + 1;
  const payload = Buffer.from(script.slice(0, at) + exports + "\n" + script.slice(at)).toString("base64");
  // The exit status file tells the poller about a box whose upload itself failed.
  return `{ command -v bash && command -v curl; } >/dev/null || apk add --no-cache bash curl tar >/dev/null; umask 022; rm -f /tmp/fleet-box.done; echo ${payload} | base64 -d > /tmp/fleet-box.sh && { nohup sh -c 'bash /tmp/fleet-box.sh; echo $? > /tmp/fleet-box.done' > /tmp/fleet-box.out 2>&1 < /dev/null & } && echo started`;
}

function e2b() {
  const base = "https://api.e2b.app";
  const headers = () => ({ "X-API-Key": env("E2B_API_KEY") });
  const tokens = new Map();
  let templateID;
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
    // Outside create(), so an interrupted run does not wait for a template build.
    async prepare() {
      templateID = await template();
    },
    async create(name, ttl) {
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
    upload: (id, path, content) => send("POST", `https://sandbox.e2b.app/files?path=${encodeURIComponent(path)}`, { "E2b-Sandbox-Id": id, "E2b-Sandbox-Port": "49983", "X-Access-Token": tokens.get(id) }, content, path),
    destroy: id => api("DELETE", `${base}/sandboxes/${id}`, headers(), undefined, { ok: [404] }),
    list: async () => (await api("GET", `${base}/v2/sandboxes?state=running,paused&limit=100`, headers())).map(s => ({ id: s.sandboxID, name: s.metadata?.name ?? "" })),
    async deleteTemplate() {
      const found = await findTemplate();
      if (found) await api("DELETE", `${base}/templates/${found.templateID}`, headers(), undefined, { ok: [404] });
      return found?.templateID;
    },
  };
}

export function daytona(keyName) {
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
    upload: (id, path, content) => send("POST", `${toolbox.get(id)}/${id}/files/upload?path=${encodeURIComponent(path)}`, headers(), content, path),
    // A box still being created answers 409 and is not deleted.
    destroy: id => api("DELETE", `${base}/sandbox/${id}`, headers(), undefined, { ok: [404] }),
    // The list lags behind a new box, so absence from it alone does not prove a delete.
    async gone(id) {
      const s = await api("GET", `${base}/sandbox/${id}`, headers(), undefined, { ok: [404] });
      return s.statusCode === 404 || s.state === "destroyed";
    },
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
    upload: (id, path, content) => api("PUT", `${base}/${id}/fs/write`, headers(), { path, content, mode: 0o644 }),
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
    upload: (id, path, content) => api("PUT", `${urls.get(id)}/filesystem/${encodeURIComponent(path)}`, headers(), { content }),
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
    async create(name, ttl) {
      // Its image is Debian, so box.sh chroots; lithosbox containers may not mount /proc.
      const box = await (await sdk()).create({ size: "large", timeout: ttl * 1000, ignore: ["lithosbox"], label: name });
      boxes.set(box.sandboxId, box);
      return box.sandboxId;
    },
    async exec(id, command) {
      const r = await boxes.get(id).runCommand(command, { timeout: 60_000 });
      return { code: r.exitCode, out: `${r.stdout}${r.stderr}` };
    },
    upload: (id, path, content) => boxes.get(id).filesystem.writeFile(path, content),
    destroy: async id => (await sdk()).destroy(id),
    list: async () => (await (await sdk()).list()).map(s => ({ id: s.instanceId ?? s.sandboxId, name: s.instance?.detail?.label ?? "" })),
  };
}

// The free plan holds one instabox sandbox, so this reuses the one named by FLEET_INSTABOX (a roster
// host) instead of creating: woken for the run, cleaned and stopped after it. It has NO hard
// deadline: sandbox timeouts are gone and maxRunMinutes is paid, and idle auto-suspend left it
// running 42 minutes after a killed client. So it only runs when asked for by name.
async function instaboxCli(args, stdin) {
  const p = Bun.spawn(["instabox", ...args], { stdin: stdin === undefined ? "ignore" : new Blob([stdin]), stdout: "pipe", stderr: "pipe", timeout: 300_000 });
  const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
  return { code: await p.exited, out: out + err, stdout: out };
}

export function instabox(cli = instaboxCli) {
  // Run name -> the sandbox this process asked to wake under it.
  const woken = new Map();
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
    async create(run) {
      const name = env("FLEET_INSTABOX");
      const box = await json(["get", name]);
      const wake = { stopped: "start", suspended: "resume", paused: "resume" }[box.state];
      if (!wake) throw new Error(`instabox ${name} is ${box.state}: someone else is using it`);
      if (!box.autoSuspendAfterSeconds) throw new Error(`instabox ${name} has no idle auto-suspend, so nothing would ever stop it`);
      woken.set(run, name);
      const r = await cli([wake, name]);
      if (r.code) {
        // A wake that timed out may still happen: stop it now, and reaping watches for a late one.
        const stop = await cli(["stop", name]);
        throw new Error(`instabox ${wake} ${name}: ${r.out.trim()}${stop.code ? `; stop: ${stop.out.trim()}` : ""}`);
      }
      return name;
    },
    exec,
    // Sent on stdin like every command here, never as an argument.
    async upload(id, path, content) {
      const r = await exec(id, `cat > ${path} <<'FLEET_EOF'\n${content}\nFLEET_EOF`);
      if (r.code) throw new Error(`instabox write ${path}: ${r.out.trim()}`);
    },
    // The sandbox does not carry the run's name, so only the one woken under it is this run's.
    async find(run) {
      return (await this.list()).filter(b => b.id === woken.get(run)).map(b => b.id);
    },
    async destroy(id) {
      // The sandbox outlives the run, so kill whatever still runs in the chroot and remove only box.sh's files.
      await exec(id, "for p in /proc/[0-9]*; do [ \"$(sudo readlink $p/root)\" = /ubuntu2404 ] && sudo kill -KILL ${p##*/}; done; sudo pkill -KILL -f '/tmp/fleet-box[.]sh'; sudo rm -rf --one-file-system /ubuntu2404 /tmp/fleet-* /home/runner/work/ferryx; true");
      const r = await cli(["stop", id]);
      if (r.code && (await json(["get", id])).state !== "stopped") throw new Error(`instabox stop ${id}: ${r.out.trim()}`);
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

export const r2 = () => new Bun.S3Client({
  // The defaults of scripts/sccache/sccache-wrap.
  endpoint: process.env.SCCACHE_ENDPOINT || "https://b1c1bfc44b1313b6f51553095ccb2eb4.r2.cloudflarestorage.com",
  bucket: process.env.SCCACHE_BUCKET || "ferryx-sccache", region: process.env.SCCACHE_REGION || "auto",
  accessKeyId: env("AWS_ACCESS_KEY_ID"), secretAccessKey: env("AWS_SECRET_ACCESS_KEY"),
});

const DAY_MS = 24 * 3600_000;
export const TIMING = { pollMs: 10_000, probeMs: 45_000, everyMs: 3000, confirmMs: 120_000, deleteMs: 300_000, lateMs: 60_000, attempts: 3 };

export async function stage(store, key, path, signal = new AbortController().signal) {
  const size = Bun.file(path).size;
  if (!size) throw new Error(`${path} is missing or empty`);
  const started = Date.now();
  // One streamed PUT: Bun 1.4.0's S3 multipart upload of a 500 MB file stalled with no connection.
  const res = await fetch(store.presign(key, { method: "PUT", expiresIn: 3600 }), { method: "PUT", body: Bun.file(path), signal: AbortSignal.any([signal, AbortSignal.timeout(1_800_000)]) });
  if (!res.ok) throw new Error(`R2 put ${key} -> ${res.status} ${(await res.text()).slice(0, 300)}`);
  console.log(`sandbox: R2 put ${key}, ${size} bytes in ${(Date.now() - started) / 1000}s`);
}

// What a killed run left in R2. Only the runner's own prefix: the bucket also holds the sccache.
export async function sweep(store, now = Date.now()) {
  for (let startAfter; ;) {
    const page = await store.list({ prefix: `${PREFIX}/`, ...(startAfter && { startAfter }) });
    const objects = page.contents ?? [];
    for (const o of objects) {
      if (!o.key.startsWith(`${PREFIX}/`) || !(now - new Date(o.lastModified).getTime() > DAY_MS)) continue;
      await store.delete(o.key);
      console.log(`sandbox: R2 deleted leftover ${o.key}`);
    }
    if (!page.isTruncated || !objects.length) return;
    startAfter = objects.at(-1).key;
  }
}

// The revision and test list a bundle was built from, as shard.mjs recorded them.
export async function manifest(bundle) {
  const p = Bun.spawn(["tar", "-xzOf", bundle, "fleet-out/bins.json"], { stdout: "pipe", stderr: "pipe" });
  const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
  if (await p.exited) throw new Error(`${bundle} has no fleet-out/bins.json: ${err.trim()}`);
  return JSON.parse(out);
}

// A box passes only with every requested shard of this build, complete and without a failure.
export function shardProblem(found, { indices, shards, commit, listSha }) {
  for (const index of indices) {
    const s = found.find(s => s.index === index);
    if (!s) return `no result for shard ${index}`;
    for (const [key, want] of Object.entries({ shards, commit, listSha })) {
      if (s[key] !== want) return `shard ${index} has ${key} ${s[key]}, not ${want}`;
    }
    if (s.complete !== true) return `shard ${index} did not finish every test`;
    if (s.failed.length) return `shard ${index} failed ${s.failed.join(", ")}`;
  }
}

async function attempt(times, everyMs, action) {
  for (let i = 1; ; i++) {
    try {
      return await action();
    } catch (e) {
      if (i >= times) throw e;
      await Bun.sleep(everyMs);
    }
  }
}

// A box still being created can refuse its delete for a while, so this keeps asking until the
// deadline, and at least `attempts` times.
async function destroy(provider, p, id, t) {
  const deadline = Date.now() + t.deleteMs;
  const gone = async () => !(await p.list()).some(b => b.id === id) && (!p.gone || (await p.gone(id)));
  for (let i = 1; ; i++) {
    try {
      await p.destroy(id);
      await until(`${provider} to drop ${id}`, t.confirmMs, gone, t.everyMs);
      return;
    } catch (e) {
      if (i >= t.attempts && Date.now() >= deadline) throw e;
      await Bun.sleep(t.everyMs);
    }
  }
}

// Deletes what was registered under one name. A create that failed may still have made the box,
// now or a little later, so the provider's list is watched for that name; no other name is touched.
async function reap({ provider, p, name, settled, box }, t, leaks) {
  await settled;
  const find = () => (p.find ? p.find(name) : p.list().then(all => all.filter(b => b.name === name).map(b => b.id)));
  const leak = (id, e) => {
    leaks.push({ provider, box: id, name, error: e.message });
    console.log(`sandbox: ${provider} ${id ?? name} NOT CONFIRMED DELETED: ${e.message}; only its TTL applies`);
  };
  const watchUntil = box.id ? 0 : Date.now() + t.lateMs;
  const failed = new Set();
  for (;;) {
    let listed = [], unlisted;
    try {
      listed = await attempt(t.attempts, t.everyMs, find);
    } catch (e) {
      unlisted = e;
    }
    for (const id of new Set([...(box.id ? [box.id] : []), ...listed])) {
      if (failed.has(id)) continue;
      try {
        await destroy(provider, p, id, t);
        console.log(`sandbox: ${provider} ${id} ${p.reused ? "cleaned and stopped" : "deleted"}, gone from the provider's list`);
      } catch (e) {
        failed.add(id);
        leak(id, e);
      }
    }
    delete box.id;
    if (Date.now() >= watchUntil) {
      if (unlisted) leak(undefined, new Error(`could not list boxes named ${name}: ${unlisted.message}`));
      return;
    }
    await Bun.sleep(t.everyMs);
  }
}

async function onProvider(provider, run) {
  const { store, ttl, out, t } = run;
  const resultKey = `${PREFIX}/${run.id}/${provider}.tgz`;
  const started = Date.now();
  const report = { provider, rc: null };
  let claim;
  try {
    const p = run.providers[provider]();
    report.quota = p.quota;
    await p.prepare?.();
    run.check();
    claim = run.claim(provider, p, resultKey);
    const id = (report.box = await claim.created);
    console.log(`sandbox: ${provider} ${id} created, ttl ${ttl}s`);
    await p.started?.(id);
    run.check();
    await p.upload(id, BOX_ENV, shellExports({
      BUNDLE_URL: store.presign(run.bundleKey, { method: "GET", expiresIn: ttl }),
      RESULT_URL: store.presign(resultKey, { method: "PUT", expiresIn: ttl }),
    }));
    const command = launchCommand(readFileSync(BOX_SCRIPT, "utf8"), { ...run.vars, ...p.vars, FLEET_MACHINE: provider });
    run.check();
    const launch = await p.exec(id, command);
    if (launch.code !== 0 || !launch.out.includes("started")) throw new Error(`launch exited ${launch.code}: ${launch.out.slice(-800)}`);
    await p.hold?.(id, ttl);
    let seen = "", finished = "", errors = 0, next = Date.now() + t.probeMs;
    await until("the result in R2", Math.max(60_000, ttl * 1000 - (Date.now() - started) - 60_000), async () => {
      run.check();
      if (await attempt(t.attempts, t.everyMs, () => store.exists(resultKey))) return true;
      if (Date.now() < next) return false;
      next = Date.now() + t.probeMs;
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
    }, t.pollMs);
    const dir = join(out, provider);
    mkdirSync(dir, { recursive: true });
    await Bun.write(join(dir, "result.tgz"), await attempt(t.attempts, t.everyMs, () => store.file(resultKey).arrayBuffer()));
    if (await Bun.spawn(["tar", "-xzf", "result.tgz"], { cwd: dir }).exited) throw new Error("the result archive did not unpack");
    Object.assign(report, JSON.parse(readFileSync(join(dir, "result.json"), "utf8")));
    const log = readFileSync(join(dir, "box.log"), "utf8");
    report.r2get = /^box: R2 get ok/m.test(log);
    report.r2put = true;
    const found = [...new Bun.Glob("shard-*.json").scanSync(dir)].map(f => JSON.parse(readFileSync(join(dir, f), "utf8")));
    for (const s of found) {
      report.shard = { index: s.index, shards: s.shards, commit: s.commit, listSha: s.listSha, tests: s.tests.length, passed: s.passed, ignored: s.ignored, failed: s.failed, complete: s.complete, seconds: s.seconds };
    }
    const problem = shardProblem(found, run.want);
    if (problem) report.rc ||= 1;
    if (report.rc !== 0) report.error = [problem, log.trimEnd().split("\n").slice(-8).join("\n")].filter(Boolean).join("\n");
  } catch (e) {
    report.error = e.message;
  } finally {
    if (claim) await run.reap(claim);
    // After the box is gone, so that nothing can upload it again.
    await run.drop(resultKey);
  }
  report.leaks = run.leaks.filter(l => l.provider === provider || l.key === resultKey);
  report.wallSeconds = (Date.now() - started) / 1000;
  return report;
}

// One run over every named provider. Resolves with the exit status; a signal resolves it with 130
// once every box, created or still being created, and every object of this run is gone.
// staged: a bundle the caller already put in R2, {key, commit, listSha}; it stays there for the caller.
export async function runFleet({ names, providers = PROVIDERS, store, bundle, staged, rev, shards, index, ttl, out, signals = process, timing, id = `${Date.now().toString(36)}${crypto.randomUUID().slice(0, 4)}` }) {
  const built = staged ?? (await manifest(bundle));
  if (built.commit !== rev) throw new Error(`${bundle} was built from ${built.commit ?? "an unrecorded revision"}, not ${rev}`);
  if (!built.listSha) throw new Error(`${bundle} records no test list hash`);
  const t = { ...TIMING, ...timing };
  const bundleKey = staged?.key ?? `${PREFIX}/${id}/fleet.tgz`;
  const dropBundle = () => staged || run.drop(bundleKey);
  const claims = new Set(), leaks = [], abort = new AbortController();
  const run = {
    id, providers, store, bundleKey, ttl, out, t, leaks,
    vars: { REV: rev, SHARDS: String(shards), INDEX: index },
    want: { indices: String(index).split(",").map(Number), shards: Number(shards), commit: rev, listSha: built.listSha },
    check() {
      if (abort.signal.aborted) throw new Error("interrupted");
    },
    // Registered before create() is even awaited: cleanup always knows the name.
    claim(provider, p, resultKey) {
      const claim = { provider, p, resultKey, name: `${NAME_PREFIX}${id}-${provider}`, box: {} };
      console.log(`sandbox: ${provider} creating ${claim.name}`);
      claim.created = (async () => p.create(claim.name, ttl))();
      claim.settled = claim.created.then(box => { claim.box.id = box; }, () => {});
      claims.add(claim);
      return claim;
    },
    reap: claim => (claim.reaped ??= reap(claim, t, leaks)),
    async drop(key) {
      try {
        await attempt(t.attempts, t.everyMs, () => store.delete(key));
      } catch (e) {
        leaks.push({ key, error: e.message });
        console.log(`sandbox: R2 ${key} NOT DELETED: ${e.message}; the next run sweeps it after a day`);
      }
    },
  };
  mkdirSync(out, { recursive: true });

  let interrupted, onInterrupt;
  const signalled = new Promise(resolve => { onInterrupt = resolve; });
  const handler = signal => {
    if (interrupted) return console.log(`sandbox: ${signal} ignored, still cleaning up`);
    console.log(`sandbox: ${signal}, deleting this run's boxes and objects`);
    abort.abort();
    interrupted = (async () => {
      await Promise.all([...claims].map(run.reap));
      await Promise.all([dropBundle(), ...[...claims].map(c => run.drop(c.resultKey))]);
      writeFileSync(join(out, "leaks.json"), JSON.stringify(leaks, null, 2));
      return 130;
    })();
    onInterrupt(interrupted);
  };
  const SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"];
  for (const s of SIGNALS) signals.on(s, handler);

  const work = async () => {
    try {
      await sweep(store);
    } catch (e) {
      console.log(`sandbox: R2 sweep failed: ${e.message}`);
    }
    let reports;
    try {
      run.check();
      if (!staged) await stage(store, bundleKey, bundle, abort.signal);
      console.log(`sandbox: run ${id}, shard ${index}/${shards} of ${rev.slice(0, 9)} on ${names.join(",")}, results ${out}`);
      reports = await Promise.all(names.map(async n => {
        const r = await onProvider(n, run);
        console.log(summary(r));
        return r;
      }));
    } finally {
      await dropBundle();
    }
    writeFileSync(join(out, "report.json"), JSON.stringify(reports, null, 2));
    writeFileSync(join(out, "leaks.json"), JSON.stringify(leaks, null, 2));
    return reports.every(r => r.rc === 0) && !leaks.length ? 0 : 1;
  };
  try {
    const code = await Promise.race([work().catch(e => { if (!interrupted) throw e; return interrupted; }), signalled]);
    return interrupted ? await interrupted : code;
  } finally {
    for (const s of SIGNALS) signals.off(s, handler);
  }
}

export function summary(r) {
  const s = r.shard;
  const tests = s ? `${s.passed}/${s.tests} passed, ${s.failed.length} failed, ${s.seconds}s` : "no shard result";
  return `sandbox: ${r.provider} rc=${r.rc} ${tests}, box ${r.seconds ?? "?"}s, wall ${r.wallSeconds}s, peak RSS ${r.peakRssKb ? Math.round(r.peakRssKb / 1024) : "?"} MB${r.leaks?.length ? `, LEAKED ${r.leaks.map(l => l.box ?? l.key ?? l.name).join(", ")}` : ""}${r.error ? `\n  ${r.error.replaceAll("\n", "\n  ")}` : ""}`;
}

// Deletes every box carrying our name prefix and nothing else; a box without a name is not ours.
export async function deleteOurs(p) {
  const mine = (await p.list()).filter(b => b.name.startsWith(NAME_PREFIX));
  for (const b of mine) await p.destroy(b.id);
  return mine.map(b => b.name);
}

const USAGE = "usage: sandbox.mjs run --bundle FILE --rev SHA40 [--shards N --index I --providers a,b --ttl SEC --out DIR] | list [--providers a,b] | delete [--providers a,b] | delete-template";

async function main() {
  const [mode, ...rest] = process.argv.slice(2);
  if (mode === "--help" || mode === "-h") return console.log(USAGE);
  loadKeys();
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
  } else if (mode === "delete") {
    for (const n of names) {
      try {
        const gone = await deleteOurs(PROVIDERS[n]());
        console.log(`sandbox: ${n} deleted ${gone.length} box(es) ${gone.join(" ")}`);
      } catch (e) {
        console.log(`sandbox: ${n} delete failed: ${e.message}`);
        process.exitCode = 1;
      }
    }
  } else if (mode === "delete-template") {
    console.log(`sandbox: E2B template ${(await e2b().deleteTemplate()) ?? "not found"} deleted`);
  } else if (mode === "run" && o.bundle && /^[0-9a-f]{40}$/.test(o.rev ?? "")) {
    const out = o.out ?? join(homedir(), ".cache/test-fleet", `sandbox-${Date.now().toString(36)}`);
    process.exit(await runFleet({ names, store: r2(), bundle: o.bundle, rev: o.rev, shards: o.shards, index: o.index, ttl: Number(o.ttl), out }));
  } else {
    console.error(USAGE);
    process.exit(2);
  }
}

if (import.meta.main) await main();
