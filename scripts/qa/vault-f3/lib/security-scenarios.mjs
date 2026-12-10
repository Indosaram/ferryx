import path from 'node:path';
import { copyFileSync, closeSync, existsSync, mkdirSync, openSync, readdirSync, readFileSync, realpathSync, statSync, writeFileSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
import { createServer, request as httpRequest } from 'node:http';
import { spawn } from 'node:child_process';
import { agentRequest, daemonRequest, daemonSocketPath, VAULT_AGENT_SOCKET_FILE, vaultCli, parseJsonOutput, waitExit } from './daemon.mjs';
import { attemptDir, vaultEnv, vaultLayout } from './isolation.mjs';
import { appendPresenceOutcomes, writePresenceScript } from './presence.mjs';
import { CANARY, countCanary, evidenceRecord } from './receipt.mjs';
import { scenarioById } from './scenarios.mjs';

export function replyCode(reply) {
  return reply?.error?.code ?? reply?.code ?? null;
}

function firstLineOf(text) {
  return String(text ?? '').split('\n').find((line) => line.trim())?.slice(0, 200) ?? '(no output)';
}

export function containsLeaseToken(value) {
  if (!value || typeof value !== 'object') return false;
  return Object.entries(value).some(([key, child]) =>
    (['token', 'lease_token'].includes(key) && typeof child === 'string' && child.length > 0)
    || containsLeaseToken(child));
}

/** Every named file and assertion survives a setup/transport failure. */
async function attemptScenario(id, context, body) {
  const { plan, attempt } = context;
  const spec = scenarioById(id);
  const dir = attemptDir(plan.layout, id, attempt);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const files = new Map();
  const assertions = spec.assertions.map(({ id }) => ({ id, ok: false, observed: 'blocked: setup did not complete' }));
  const capture = (name, value) => {
    const text = typeof value === 'string' ? value : `${JSON.stringify(value, null, 2)}\n`;
    const file = path.join(dir, name);
    writeFileSync(file, text, { mode: 0o600 });
    files.set(name, { ...evidenceRecord(plan.layout, file, path.extname(name).slice(1)), canaryHits: countCanary(text) });
  };
  const expectedEvidence = context.evidenceNames ?? spec.evidence;
  for (const name of expectedEvidence) capture(name, { blocked: 'not reached' });
  const check = (suffix, ok, observed) => Object.assign(assertions.find((entry) => entry.id === `${id}.${suffix}`), { ok: Boolean(ok), observed });
  const env = { ...context.env, KEYFERRYX_SOCKET: path.join(plan.layout.runtime, VAULT_AGENT_SOCKET_FILE) };
  const cli = (args) => vaultCli({ cliPath: context.binaries.cli, env, args: ['vault', ...args], cwd: plan.layout.root });
  const owner = (method, params = {}) => daemonRequest(daemonSocketPath(plan.layout.runtime), { type: 'vaultOwnerV1', op: { method, params } });
  const agent = (method, params = {}) => agentRequest(env.KEYFERRYX_SOCKET, { id: randomUUID(), method, params });
  const approved = async (method, params) => {
    appendPresenceOutcomes({ layout: plan.layout, runId: plan.runId, outcomes: ['approve'] });
    try { return await owner(method, params); }
    finally { writePresenceScript({ layout: plan.layout, runId: plan.runId, outcomes: [] }); }
  };
  let notes = '';
  try { await body({ ...context, capture, check, cli, owner, agent, approved }); }
  catch (error) {
    notes = `blocked: ${error.message}`;
    capture('failure.json', { error: error.message });
    for (const assertion of assertions) {
      if (assertion.observed === 'blocked: setup did not complete') assertion.observed = notes;
    }
    for (const name of expectedEvidence) {
      if (readFileSync(path.join(dir, name), 'utf8').includes('"blocked": "not reached"')) {
        capture(name, { blocked: error.message });
      }
    }
  }
  return { assertions, evidence: [...files.values()], notes };
}

async function seed({ approved, capture }, title, secret = CANARY) {
  const reply = await approved('item.add', { kind: 'api_key', title, secret, tags: ['f3'] });
  capture('seed.json', reply);
  const id = reply?.result?.id;
  if (!id) throw new Error(`item.add failed: ${JSON.stringify(reply)}`);
  return id;
}

/**
 * One isolated peer for F3-11: its own run root, HOME, data/runtime/session dirs and vault home,
 * returned as a plan `startRunDaemon` can launch (as F3-12 builds one).
 *
 * The QA gateway port is reserved by binding and immediately releasing a socket, so A's gateway is
 * never the user's one and two runs cannot collide (`FERRYX_QA_GATEWAY_PORT`, daemon/server.rs).
 * `FERRYX_ALLOW_INSECURE_RELAY=1` admits a plaintext loopback pairing origin
 * (`paired_host/inventory.rs` `normalize_origin`). On Linux `vaultEnv` already sets
 * `KEYFERRYX_ALLOW_FILE_IDENTITY=1`, which is what lets the pin key exist with no Secret Service:
 * `vault/remote_lease/pins.rs` `file_key_allowed` gates `file_pin_mac_key`, whose key file is
 * `<vault home>/remote-exec-pins.key` (`PIN_KEY_FILE`).
 */
async function remoteLeasePeer(context, role) {
  const layout = vaultLayout({
    runDir: path.join(context.plan.layout.root, `f3-11-${role}`),
    runId: context.plan.runId,
    platform: context.plan.platform,
    runtimeDir: path.join(context.plan.layout.runtime, `r${role}`),
  });
  for (const dir of Object.values(layout)) {
    if (dir !== layout.presenceScript) mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  const probe = createServer();
  const address = await listen(probe);
  const port = Number(new URL(address).port);
  await new Promise((resolve, reject) => probe.close((error) => (error ? reject(error) : resolve())));
  const env = vaultEnv({
    runId: context.plan.runId,
    layout,
    platform: context.plan.platform,
    presence: 'scripted',
    base: { ...context.plan.env, FERRYX_QA_GATEWAY_PORT: String(port), FERRYX_ALLOW_INSECURE_RELAY: '1' },
  });
  writePresenceScript({ layout, runId: context.plan.runId, outcomes: [] });
  // The run's plan with this peer's layout and env, the shape `startRunDaemon` reads (as F3-12).
  return { ...context.plan, role, layout, env, port };
}

/**
 * Every file under `root` whose bytes contain the canary, plus how many files were read.
 *
 * Read as `latin1` so one byte is one code unit: the base64/hex/percent forms `countCanary` scans
 * for then match the bytes actually on disk rather than a re-encoded view of them.
 */
function scanCanaryTree(root, { maxBytes = 4 * 1024 * 1024 } = {}) {
  const seen = { root, files: 0, hits: [] };
  const walk = (dir) => {
    let entries;
    try { entries = readdirSync(dir, { withFileTypes: true }); } catch { return; }
    for (const entry of entries) {
      const file = path.join(dir, entry.name);
      let info;
      try { info = statSync(file); } catch { continue; }
      if (info.isDirectory()) { walk(file); continue; }
      if (!info.isFile() || info.size > maxBytes) continue;
      seen.files += 1;
      let text;
      try { text = readFileSync(file).toString('latin1'); } catch { continue; }
      if (countCanary(text) > 0) seen.hits.push(file);
    }
  };
  walk(root);
  return seen;
}

/**
 * A loopback port nothing is listening on, reserved by binding and releasing a socket.
 *
 * The same trick `remoteLeasePeer` uses for the gateway port, so a relay can never collide with the
 * user's own relay or with another run.
 */
async function freeLoopbackPort() {
  const probe = createServer();
  const address = await listen(probe);
  const port = Number(new URL(address).port);
  await new Promise((resolve, reject) => probe.close((error) => (error ? reject(error) : resolve())));
  return port;
}

/**
 * A loopback `ferryx-relay`, plus a bounded wait on its own readiness line.
 *
 * `paired_host/service.rs` `pair_inner` always addresses a host the way the relay does —
 * `host_key(origin, machine)` = `{origin}/host/<machine>` (`inventory.rs:328-342`) — and A's own
 * gateway serves no `/host/<machine>/...` route; only the relay does (`relay_server.rs`). So the
 * pairing origin must be a relay, exactly as `scripts/qa/unified-supervisor/scenarios.mjs`
 * remote-delivery does it.
 *
 * The binary is expected beside `ferryx` in `--bin-dir`; the run script copies it there.
 */
function startLoopbackRelay({ binaries, layout, token, timeoutMs = 60_000 }) {
  const relayBin = path.join(path.dirname(binaries.ferryx), 'ferryx-relay');
  if (!existsSync(relayBin)) {
    throw new Error(`ferryx-relay is missing at ${relayBin}; F3-11 pairs through a loopback relay, `
      + 'so the run needs ferryx-relay (built with `--features server`) copied beside ferryx and ferryx-cli');
  }
  const port = layout.port;
  const relayUrl = `http://127.0.0.1:${port}`;
  const logFile = path.join(layout.logs, 'relay.log');
  mkdirSync(path.dirname(logFile), { recursive: true });
  const fd = openSync(logFile, 'a');
  const child = spawn(relayBin, ['--port', String(port)], {
    cwd: layout.root,
    // A self-host relay takes its machine tokens from the environment (bin/relay.rs) and keeps its
    // account store under FERRYX_ACCOUNT_DATA_DIR; the relay binds 0.0.0.0, so the port is QA-owned.
    env: {
      ...process.env,
      FERRYX_DEPLOYMENT_MODE: 'selfhost',
      FERRYX_RELAY_MACHINE_TOKENS: token,
      FERRYX_ACCOUNT_DATA_DIR: path.join(layout.data, 'relay-account'),
      // A PIN-paired host reaches its peer over the relay's plaintext proxy routes, which a relay
      // refuses by default (E2E_REQUIRED). The product's own PIN-pairing fixtures opt out the
      // same way (`set_require_e2e(false)`, daemon/server.rs, paired_host/process_tests.rs). The
      // lease secret itself still travels sealed to the remote's attach key, so this exercises
      // the seal, not the transport.
      FERRYX_RELAY_REQUIRE_E2E: '0',
      RUST_LOG: 'info',
    },
    stdio: ['ignore', fd, fd],
    windowsHide: true,
  });
  closeSync(fd);
  const handle = {
    port,
    relayUrl,
    logFile,
    token,
    pid: child.pid,
    async stop() {
      if (child.exitCode !== null || child.signalCode !== null) return 'already-exited';
      child.kill('SIGTERM');
      try {
        await waitExit(child, 10_000);
        return 'terminated';
      } catch {
        child.kill('SIGKILL');
        return 'killed';
      }
    },
  };
  // Readiness is the relay's own line in a file this run created, re-read until it appears: no
  // fixed sleep, and an early exit is reported with the log tail rather than waited out.
  const ready = new Promise((resolve, reject) => {
    const began = Date.now();
    const poll = setInterval(() => {
      let text = '';
      try { text = readFileSync(logFile, 'utf8'); } catch { /* not written yet */ }
      if (text.includes('ferryx-relay listening')) {
        clearInterval(poll);
        resolve(handle);
        return;
      }
      if (child.exitCode !== null || child.signalCode !== null) {
        clearInterval(poll);
        reject(new Error(`ferryx-relay exited before listening (status ${child.exitCode}, signal ${child.signalCode}); see ${logFile}`));
        return;
      }
      if (Date.now() - began > timeoutMs) {
        clearInterval(poll);
        reject(new Error(`ferryx-relay did not print "ferryx-relay listening" in ${timeoutMs}ms; see ${logFile}`));
      }
    }, 100);
    poll.unref?.();
  });
  ready.catch(() => {});
  return { handle, ready, logFile };
}

/**
 * Waits, bounded, for `needle` to appear in a daemon's own tracing log.
 *
 * A gateway only reaches the pairing path once its relay control channel is up, and that is a log
 * line rather than a socket: re-read the file this run's daemon writes instead of sleeping.
 */
async function waitForLogLine(logFile, needle, { timeoutMs = 60_000, after = 0 } = {}) {
  const began = Date.now();
  for (;;) {
    let text = '';
    try { text = readFileSync(logFile, 'utf8'); } catch { /* daemon has not written yet */ }
    // `after` skips occurrences an earlier generation already wrote to the same log.
    if (text.split(needle).length - 1 > after) return { found: true, elapsedMs: Date.now() - began };
    if (Date.now() - began > timeoutMs) {
      const tail = text ? text.split('\n').slice(-40).join('\n') : '(log empty)';
      throw new Error(`no "${needle}" in ${logFile} within ${timeoutMs}ms\n--- tail ---\n${tail}`);
    }
    await new Promise((resolve) => { setTimeout(resolve, 100); });
  }
}

/**
 * F3-11: a remote machine executes a sealed lease and loses it on revoke.
 *
 * Two isolated daemons on one host, paired through a loopback `ferryx-relay`. A owns the vault and
 * publishes its gateway in relay mode; B pairs to A at machine scope (so A binds B's attach key to
 * the device), is restarted deferring to A through `FERRYX_VAULT_REMOTE_MASTER`, and serves
 * `vault-agent.sock` from the memory-only remote broker (`vault/remote_service.rs`
 * `start_if_remote`, reached from `daemon/server.rs`) instead of a local writer broker.
 *
 * Assertions are outcomes, not assumptions: each one is decided from what the run observed, and a
 * step that fails throws with the codes it saw so the receipt says exactly where it stopped.
 *   a - `request_lease` over B's agent socket, then `exec` of the pinned program, exit 0, no canary
 *   b - B's private trees hold no canary byte
 *   c - a revoke on A is refused by B's next use within 2000 ms
 *   d - A restarted without a vault broker no longer advertises `vaultRemoteLeaseV1`, which is
 *       exactly what B sees from an older master; B's next `lease.request` answers
 *       `VAULT_REMOTE_UNSUPPORTED`, the client-side refusal (a request that reached A's route
 *       without a broker would answer `BROKER_UNAVAILABLE` instead)
 */
export function scenarioRemoteLease(context) {
  return attemptScenario('F3-11', context, async (io) => {
    const peers = [];
    const started = new Map();
    let relay = null;
    const tailOf = (peer) => {
      const log = path.join(peer.layout.data, 'logs', 'daemon.log');
      try { return readFileSync(log, 'utf8').split('\n').slice(-80).join('\n'); }
      catch (error) { return `(no daemon tracing log at ${log}: ${error.message})`; }
    };
    const tails = () => peers.map((peer) => `--- ${peer.role} daemon tracing tail ---\n${tailOf(peer)}`).join('\n');
    const ownerFor = (peer) => (method, params = {}) => daemonRequest(
      daemonSocketPath(peer.layout.runtime), { type: 'vaultOwnerV1', op: { method, params } },
    );
    // The broker spends one scripted outcome per owner operation, so the script is written for this
    // request and emptied after it: a leftover outcome would approve whoever asked next.
    const approvedFor = (peer) => async (method, params) => {
      appendPresenceOutcomes({ layout: peer.layout, runId: context.plan.runId, outcomes: ['approve'] });
      try { return await ownerFor(peer)(method, params); }
      finally { writePresenceScript({ layout: peer.layout, runId: context.plan.runId, outcomes: [] }); }
    };
    const start = async (peer) => {
      const handle = await context.startRunDaemon({ plan: peer, binaries: context.binaries })
        .catch((error) => { throw new Error(`${peer.role} daemon did not start: ${error.message}\n${tails()}`); });
      started.set(peer.role, handle);
      return handle;
    };
    const stop = async (peer, label = peer.role) => {
      const handle = started.get(peer.role);
      if (!handle) return null;
      started.delete(peer.role);
      const outcome = await handle.stop();
      io.capture(`stop-${label}.json`, { outcome });
      return outcome;
    };
    // A refusal is data. A transport failure is not: it names itself so the throw is unambiguous.
    const describe = (reply) => (reply?.error ? `error ${reply.error.message}` : `code ${replyCode(reply) ?? '(none)'}`);
    try {
      // ---- the loopback relay the pairing and every paired operation travel through ----
      // `pair_inner` posts `{origin}/api/v1/pair/exchange` and then authenticates against
      // `{origin}/host/<machine>/api/v1/capabilities`; only ferryx-relay serves `/host/<machine>/...`,
      // so a direct gateway origin is structurally unusable here.
      relay = startLoopbackRelay({
        binaries: context.binaries,
        layout: { ...context.plan.layout, port: await freeLoopbackPort() },
        token: `qa-${context.plan.runId}-${Date.now()}`,
      });
      await relay.ready;
      io.capture('relay.txt', `relay ${relay.handle.relayUrl} pid=${relay.handle.pid}\nlog=${relay.logFile}\n`);
      const relayUrl = relay.handle.relayUrl;
      const machineToken = relay.handle.token;

      // ---- A: the vault owner, reachable through the relay ----
      const a = await remoteLeasePeer(context, 'a');
      peers.push(a);
      a.env = { ...a.env, FERRYX_ALLOW_INSECURE_RELAY: '1', FERRYX_MACHINE_TOKEN: machineToken, FERRYX_RELAY_URL: relayUrl };
      await start(a);
      const aSocket = daemonSocketPath(a.layout.runtime);
      const configured = await daemonRequest(aSocket, {
        type: 'remoteConfigure',
        config: { mode: 'relay', port: a.port, allowControl: true, relayUrl },
      });
      io.capture('gateway-config.json', configured);
      if (configured.type !== 'remoteConfigureOk') throw new Error(`A gateway did not start in relay mode: ${JSON.stringify(configured)}`);
      // A gateway can only take a pairing exchange once its relay control channel is up.
      const connected = await waitForLogLine(path.join(a.layout.data, 'logs', 'daemon.log'), 'relay control channel connected');
      io.capture('relay-control.txt', `relay control channel connected after ${connected.elapsedMs}ms\n`);
      const status = await daemonRequest(aSocket, { type: 'remoteGetStatus' });
      io.capture('gateway-status.json', status);
      const approved = approvedFor(a);

      const seeded = await approved('item.add', { kind: 'api_key', title: 'F3-11 remote lease', secret: CANARY, tags: ['f3'] });
      io.capture('seed.json', seeded);
      const itemId = seeded?.result?.id;
      if (!itemId) throw new Error(`A item.add failed: ${JSON.stringify(seeded)}`);
      // The remote lease engine evaluates policy for `PurposeKind::Exec` under the remote
      // principal, so an allow rule has to exist or the master answers DENIED/OWNER_APPROVAL_REQUIRED.
      const policy = await approved('policy.apply', {
        toml: '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "*" }\naction = "allow"\nttl = "1h"\nmax_uses = 32\n',
      });
      io.capture('policy.json', policy);
      if (policy?.type !== 'vaultOwnerV1Ok') throw new Error(`A policy.apply failed: ${JSON.stringify(policy)}`);

      // The pin names the program; the digest comes from A's own `remote.pins.digest` so it hashes
      // through the same `sha256_hex` path `verify_pinned_bytes` will check.
      const source = ['/usr/bin/printenv', '/bin/printenv'].find(existsSync);
      if (!source) throw new Error('printenv fixture source is absent');
      const program = realpathSync(source);
      const digested = await approved('remote.pins.digest', { program_path: program });
      io.capture('pin-digest.json', digested);
      const programSha256 = digested?.result?.sha256;
      if (typeof programSha256 !== 'string') throw new Error(`A remote.pins.digest returned no sha256: ${JSON.stringify(digested)}`);
      const PIN_NAME = 'f3-11-remote';
      const pin = await approved('remote.pins.upsert', {
        name: PIN_NAME, program_path: program, program_sha256: programSha256,
        argv: ['KEYFERRYX_SECRET'], params: [], items: [itemId], env_name: 'KEYFERRYX_SECRET',
      });
      io.capture('pin.json', pin);
      if (pin?.type !== 'vaultOwnerV1Ok') throw new Error(`A remote.pins.upsert failed: ${JSON.stringify(pin)}`);
      const pinKeyFile = path.join(a.layout.vaultHome, 'remote-exec-pins.key');
      io.capture('pin-key.txt', `remote.pins.upsert ok\n`
        + `pin key present=${existsSync(pinKeyFile)} (${pinKeyFile})\n`
        + `pin file present=${existsSync(path.join(a.layout.vaultHome, 'remote-exec-pins.toml'))}\n`);

      // ---- B pairs to A through the relay, which is what binds B's attach key to the device ----
      // B sends its own client attach key with the PIN (paired_host/service.rs `pair_inner`), and A
      // binds it to a machine-scope device (remote/server.rs PairExchangeRequest.attach_public_key).
      const b = await remoteLeasePeer(context, 'b');
      peers.push(b);
      b.env = { ...b.env, FERRYX_ALLOW_INSECURE_RELAY: '1' };
      await start(b);
      const bSocket = daemonSocketPath(b.layout.runtime);
      const minted = await daemonRequest(aSocket, { type: 'remoteCreateMachinePairingCode' });
      io.capture('pairing-code.json', { type: minted.type, code: 'omitted', machineId: minted.machineId ?? null, relayUrl: minted.relayUrl ?? null });
      if (typeof minted.code !== 'string') throw new Error(`A did not issue a machine pairing code: ${JSON.stringify(minted)}`);
      const paired = await daemonRequest(bSocket, {
        type: 'pairedHostPair',
        request: { relayOrigin: relayUrl, pin: minted.code, displayLabel: 'F3-11 remote' },
      });
      io.capture('b-pairing.json', {
        type: paired.type ?? null, code: replyCode(paired), error: paired.error ?? null,
        hostId: paired.host?.hostId ?? null, machineId: paired.host?.machineId ?? null,
        grantScope: paired.host?.grantScope ?? null, generation: paired.host?.generation ?? null,
      });
      if (paired.type !== 'pairedHostPairOk') throw new Error(`B could not pair to A through ${relayUrl}: ${JSON.stringify(paired)}\n${tails()}`);
      // `FERRYX_VAULT_REMOTE_MASTER` names the inventory host id: `PairedMasterLeaseClient::
      // from_inventory` matches `view.host_id`, not the machine id.
      const hostIdForMaster = paired.host?.hostId;
      if (typeof hostIdForMaster !== 'string' || !hostIdForMaster) throw new Error(`pair reply carried no host id: ${JSON.stringify(paired.host)}`);

      // The device A issued to B: its id is what the lease route compares, and the key it carries
      // is the one the sealed grant must be addressed to.
      const devices = await daemonRequest(aSocket, { type: 'remoteListDevices' });
      io.capture('a-devices.json', devices);
      const device = (devices.devices ?? []).find((row) => row.attachPublicKey);
      if (!device) {
        throw new Error(`A issued no device carrying an attach key: ${JSON.stringify(devices.devices ?? devices)}`);
      }
      // The capability document A shows this device, read through B's own paired-host client:
      // the remote lease client refuses with VAULT_REMOTE_UNSUPPORTED unless it lists
      // vaultRemoteLeaseV1 (remote/server.rs get_capabilities).
      const peerCaps = await daemonRequest(bSocket, {
        type: 'pairedHostOperation',
        request: { hostId: hostIdForMaster, generation: paired.host?.generation, operation: { kind: 'capabilities' } },
      });
      io.capture('a-capabilities-seen-by-b.json', peerCaps);

      // ---- B restarts deferring to A: no local writer broker, remote broker on the agent socket ----
      await stop(b, 'b-before-remote');
      b.env = {
        ...b.env,
        FERRYX_ALLOW_INSECURE_RELAY: '1',
        FERRYX_VAULT_REMOTE_MASTER: hostIdForMaster,
        // Without this B takes its own writer lock and serves the socket locally, which
        // `should_start_remote` (vault/remote_service.rs) correctly reads as "this machine owns it".
        FERRYX_DISABLE_VAULT_BROKER: '1',
      };
      await start(b);
      const bAgentSocket = path.join(b.layout.runtime, VAULT_AGENT_SOCKET_FILE);
      // `agent` here is B's surface, not the plan's; attemptScenario's own helper points at A.
      const agentB = (method, params = {}) => agentRequest(bAgentSocket, { id: randomUUID(), method, params });
      // The socket path can still hold the file of B's previous (local-broker) generation, and the
      // remote surface binds it after readiness, so the surface is ready when it answers `hello`
      // in remote mode: each attempt is a real request, bounded by a deadline.
      let hello = null;
      const helloDeadline = Date.now() + 20_000;
      while (Date.now() < helloDeadline) {
        hello = await agentB('hello', {}).catch((error) => ({ error: { message: error.message } }));
        if (hello?.result?.mode === 'remote') break;
        await new Promise((resolve) => setTimeout(resolve, 250));
      }
      io.capture('b-agent-hello.json', hello);
      if (hello?.result?.mode !== 'remote') {
        throw new Error(`B's agent surface is not remote mode: ${JSON.stringify(hello)}\n${tails()}`);
      }

      // ---- a: a sealed lease executed on B ----
      // `request_lease` takes a full `VaultLeaseRequestV1` (agent_surface.rs `request_lease`), so the
      // fields A's route checks are the ones A itself issued: the device id and the bound key.
      const leaseRequest = {
        item: itemId, pin: PIN_NAME, reason: 'F3-11 remote lease',
        remoteMachineId: device.id, remoteAttachPubkeyB64: device.attachPublicKey,
      };
      // The remote agent surface names this method `lease.request` (agent_surface.rs
      // METHOD_LEASE_REQUEST); any other name falls through to VAULT_REMOTE_UNSUPPORTED.
      // The master reveals the value for the sealed grant through owner presence
      // (master.rs `with_lease_prompt(.., owner_reveal)`), one scripted approval on A.
      appendPresenceOutcomes({ layout: a.layout, runId: context.plan.runId, outcomes: ['approve'] });
      const lease = await agentB('lease.request', leaseRequest);
      io.capture('lease.json', lease);
      const leaseId = lease?.result?.leaseId;
      if (typeof leaseId !== 'string') {
        // The remote broker folds every master refusal into BROKER_UNAVAILABLE
        // (master_client.rs request_lease), so ask A the same thing through B's paired-host client
        // to record the code A actually answered.
        const direct = await daemonRequest(daemonSocketPath(b.layout.runtime), {
          type: 'pairedHostOperation',
          request: { hostId: hostIdForMaster, generation: paired.host?.generation,
            operation: { kind: 'vaultLeaseRequest', request: leaseRequest } },
        }).catch((error) => ({ error: error.message }));
        io.capture('lease-direct.json', direct);
        // A records every refusal it decided (master.rs record_remote_lease_audit) with its code.
        try {
          const auditLines = readFileSync(path.join(a.layout.vaultHome, 'audit.jsonl'), 'utf8').trim().split('\n');
          io.capture('a-audit-tail.json', auditLines.slice(-8).map((line) => {
            try { const row = JSON.parse(line); return { event: row.event, principal: row.principal, denial_reason: row.denial_reason ?? row.reason ?? null }; }
            catch { return { unparsed: line.slice(0, 120) }; }
          }));
        } catch (error) { io.capture('a-audit-tail.json', { error: error.message }); }
        throw new Error(`B could not obtain a sealed lease: ${describe(lease)}; device=${device.id}\n${tails()}`);
      }
      const execArgs = { leaseId, cwd: b.layout.root, params: {}, timeoutMs: 30_000 };
      const ran = await agentB('exec', execArgs);
      io.capture('remote-exec.txt', `${JSON.stringify(ran, null, 2)}\n`);
      const execResult = ran?.result;
      io.check('a', execResult?.exitCode === 0 && countCanary(execResult?.stdout ?? '') === 0,
        `lease=${leaseId} exec exit=${execResult?.exitCode ?? describe(ran)} canary hits=${countCanary(execResult?.stdout ?? '')} stdout=${JSON.stringify((execResult?.stdout ?? '').slice(0, 120))}`);
      if (execResult?.exitCode !== 0) {
        throw new Error(`F3-11 stopped at exec: ${describe(ran)} exit=${execResult?.exitCode}; lease ${leaseId} was granted but did not run\n${tails()}`);
      }

      // ---- b: no canary byte anywhere in B's private trees ----
      // TMPDIR is the run root for a daemon this harness started, so root, data and runtime cover
      // the HOME, data and temp trees; the vault home sits inside data.
      const scans = [b.layout.root, b.layout.data, b.layout.runtime]
        .filter((dir, index, all) => dir && all.indexOf(dir) === index)
        .map((dir) => scanCanaryTree(dir));
      io.capture('remote-scan.json', { scanRoots: scans.map((scan) => scan.root), scans });
      const hits = scans.reduce((total, scan) => total + scan.hits.length, 0);
      const files = scans.reduce((total, scan) => total + scan.files, 0);
      io.check('b', hits === 0 && files > 0,
        `scanned ${files} files under ${scans.map((scan) => scan.root).join(', ')}; canary files=${hits}${hits ? ` ${JSON.stringify(scans.flatMap((scan) => scan.hits))}` : ''}`);
      if (hits !== 0) {
        throw new Error(`F3-11 stopped at the B scan: ${hits} file(s) carry the canary ${JSON.stringify(scans.flatMap((scan) => scan.hits))}`);
      }

      // ---- c: a revoke on A refuses B's next use within 2000 ms ----
      // A's owner `revoke` op broadcasts `VaultRevokeV1` (vault/broker_host.rs
      // `revoke_from_owner_op`), which B's poller applies. Time is what this measures, so the wait
      // is the measurement, not a delay standing in for one.
      const revoked = await approved('revoke', { target: 'lease', lease_id: leaseId });
      io.capture('revoke.json', revoked);
      if (revoked?.type !== 'vaultOwnerV1Ok') throw new Error(`A revoke failed: ${JSON.stringify(revoked)}`);
      const deadline = Date.now() + 2000;
      let refused = null;
      let elapsed = 0;
      let lastUse = null;
      while (Date.now() < deadline) {
        const began = Date.now();
        lastUse = await agentB('exec', execArgs);
        elapsed = Date.now() - began;
        if (replyCode(lastUse) || lastUse?.error) { refused = lastUse; break; }
        if (Date.now() < deadline) await new Promise((resolve) => { setTimeout(resolve, 50); });
      }
      io.capture('revoke.txt', `revoke lease=${leaseId} reply=${revoked?.type}\n`
        + `next use after ${elapsed}ms: ${refused ? describe(refused) : `STILL ALLOWED exit=${lastUse?.result?.exitCode}`}\n`
        + `bound=${elapsed}ms within 2000ms=${Boolean(refused) && elapsed <= 2000}\n`);
      // Only REVOKED proves the revoke reached B; any other refusal (an exhausted or expired
      // grant) would pass without the revocation path doing anything.
      const revokedCode = refused?.error?.code ?? replyCode(refused);
      io.check('c', revokedCode === 'REVOKED' && elapsed <= 2000,
        `refused after revoke in ${elapsed}ms with ${revokedCode ?? '(allowed)'}: ${refused ? describe(refused) : 'still allowed'}`);

      // ---- d: a master without vaultRemoteLeaseV1 is refused before any payload ----
      // A advertises the capability only while its broker is ready (remote/server.rs capabilities
      // route). Restarted with no broker, A's capability document is what an older master sends:
      // the same relay, device and pairing, minus vaultRemoteLeaseV1.
      const aLog = path.join(a.layout.data, 'logs', 'daemon.log');
      const countIn = (needle) => {
        try { return readFileSync(aLog, 'utf8').split(needle).length - 1; } catch { return 0; }
      };
      const relayLinesBefore = countIn('relay control channel connected');
      await stop(a, 'a-before-capability-gate');
      a.env = { ...a.env, FERRYX_DISABLE_VAULT_BROKER: '1' };
      await start(a);
      const reconfigured = await daemonRequest(aSocket, {
        type: 'remoteConfigure',
        config: { mode: 'relay', port: a.port, allowControl: true, relayUrl },
      });
      io.capture('gateway-config-d.json', reconfigured);
      if (reconfigured.type !== 'remoteConfigureOk') throw new Error(`A gateway did not restart in relay mode: ${JSON.stringify(reconfigured)}`);
      await waitForLogLine(aLog, 'relay control channel connected', { after: relayLinesBefore });
      // A fresh capability read replaces what B cached from the capable generation, as any call
      // after the 30 s cache window would.
      const capsAfter = await daemonRequest(bSocket, {
        type: 'pairedHostOperation',
        request: { hostId: hostIdForMaster, generation: paired.host?.generation, operation: { kind: 'capabilities' } },
      });
      io.capture('a-capabilities-without-broker.json', capsAfter);
      const advertised = JSON.stringify(capsAfter).includes('vaultRemoteLeaseV1');
      const unsupported = await agentB('lease.request', leaseRequest);
      io.capture('lease-unsupported.json', unsupported);
      const unsupportedCode = unsupported?.error?.code ?? replyCode(unsupported);
      io.check('d', !advertised && unsupportedCode === 'VAULT_REMOTE_UNSUPPORTED',
        `capability advertised=${advertised}; lease.request -> ${unsupportedCode ?? describe(unsupported)}`);
    } finally {
      for (const [role, handle] of [...started.entries()].reverse()) {
        started.delete(role);
        io.capture(`stop-${role}.json`, { outcome: await handle.stop() });
      }
      if (relay) {
        io.capture('relay-stop.json', { outcome: await relay.handle.stop() });
        io.capture('relay-tail.log', (() => {
          try { return readFileSync(relay.logFile, 'utf8').split('\n').slice(-80).join('\n'); }
          catch { return '(relay log unreadable)'; }
        })());
      }
      for (const peer of peers) {
        const log = path.join(peer.layout.data, 'logs', 'daemon.log');
        if (existsSync(log)) io.capture(`daemon-${peer.role}-tail.log`, readFileSync(log, 'utf8').split('\n').slice(-120).join('\n'));
      }
    }
  });
}

export function sasDigits(value) {
  const text = String(value ?? '').trim();
  return /^\d{3}-?\d{3}$/.test(text) ? text.replace('-', '') : null;
}

export function enrollmentAudited(entries, deviceId) {
  return Array.isArray(entries) && entries.some((entry) => entry.event === 'device_added'
    && entry.purpose_kind === deviceId && entry.approver === 'scripted');
}

export function scenarioDeviceSync(context) {
  // CLI stdout is each screen; do not manufacture PNG files for text evidence.
  return attemptScenario('F3-12', { ...context, evidenceNames: ['sas-a.txt', 'sas-b.txt', 'sync.txt'] }, async (io) => {
    const peers = [];
    const daemons = [];
    const frames = [];
    let proxy = null;
    const ownerFor = (peer, method, params = {}) => daemonRequest(daemonSocketPath(peer.layout.runtime),
      { type: 'vaultOwnerV1', op: { method, params } });
    const approvedFor = async (peer, method, params) => {
      appendPresenceOutcomes({ layout: peer.layout, runId: peer.runId, outcomes: ['approve'] });
      try { return await ownerFor(peer, method, params); }
      finally { writePresenceScript({ layout: peer.layout, runId: peer.runId, outcomes: [] }); }
    };
    const call = async (url, body) => {
      const response = await fetch(url, { method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body), signal: AbortSignal.timeout(10_000) });
      if (!response.ok) throw new Error(`HTTP ${response.status} at ${new URL(url).pathname}`);
      return response.json();
    };
    try {
      // Both peers have private HOME, data, runtime, sessions, vault and presence script.
      for (const name of ['a', 'b']) {
        const layout = vaultLayout({ runDir: path.join(context.plan.layout.root, `f3-12-${name}`),
          runId: context.plan.runId, platform: context.plan.platform,
          runtimeDir: path.join(context.plan.layout.runtime, `j${name}`) });
        for (const dir of Object.values(layout)) {
          if (dir !== layout.presenceScript) mkdirSync(dir, { recursive: true, mode: 0o700 });
        }
        const portProbe = createServer();
        const address = await listen(portProbe);
        const port = new URL(address).port;
        await new Promise((resolve, reject) => portProbe.close((error) => error ? reject(error) : resolve()));
        const env = vaultEnv({ runId: context.plan.runId, layout, platform: context.plan.platform,
          presence: 'scripted', base: { ...context.plan.env, FERRYX_QA_GATEWAY_PORT: port } });
        const peer = { ...context.plan, layout, env };
        peers.push(peer);
        writePresenceScript({ layout, runId: peer.runId, outcomes: [] });
        daemons.push(await context.startRunDaemon({ plan: peer, binaries: context.binaries }));
      }
      const [a, b] = peers;
      const aSocket = daemonSocketPath(a.layout.runtime);
      const configured = await daemonRequest(aSocket, { type: 'remoteConfigure',
        config: { mode: 'localNetwork', port: Number(a.env.FERRYX_QA_GATEWAY_PORT), allowControl: true, relayUrl: null } });
      io.capture('gateway-config.json', configured);
      if (configured.type !== 'remoteConfigureOk') throw new Error('isolated A gateway did not start');
      const status = await daemonRequest(aSocket, { type: 'remoteGetStatus' });
      io.capture('gateway-status.json', status);
      if (status.status?.port !== Number(a.env.FERRYX_QA_GATEWAY_PORT)) throw new Error('QA gateway port override was not honored');
      const origin = `http://127.0.0.1:${status.status.port}`;
      const pairing = await daemonRequest(aSocket, { type: 'remoteCreateMachinePairingCode' });
      if (!pairing.code) throw new Error('A did not issue machine-scope pairing code');
      const paired = await call(`${origin}/api/v1/pair/exchange`, { code: pairing.code, deviceName: 'F3-12 joiner' });
      if (typeof paired.token !== 'string' || paired.device?.accessScope !== 'machine') throw new Error('pairing did not return a machine bearer');
      io.capture('pairing.txt', 'Machine Control bearer obtained by remoteCreateMachinePairingCode + /api/v1/pair/exchange; bearer omitted.\n');
      // A transparent loopback observer forwards real product HTTP bytes. Count every sync
      // request, including snapshot reads, before forwarding; mismatched confirmation must send none.
      proxy = createServer((incoming, outgoing) => {
        if (incoming.url?.startsWith('/api/v1/vault/sync/')) frames.push({ method: incoming.method, path: incoming.url });
        const upstream = httpRequest(`${origin}${incoming.url}`, { method: incoming.method, headers: incoming.headers }, (response) => {
          outgoing.writeHead(response.statusCode, response.headers);
          response.pipe(outgoing);
        });
        upstream.setTimeout(15_000, () => upstream.destroy(new Error('upstream deadline')));
        upstream.on('error', (error) => { outgoing.writeHead(502); outgoing.end(error.message); });
        incoming.pipe(upstream);
      });
      const observedOrigin = await listen(proxy);
      const bEnv = { ...b.env, HOME: b.layout.home, KEYFERRYX_SOCKET: path.join(b.layout.runtime, VAULT_AGENT_SOCKET_FILE) };
      delete bEnv.FERRYX_VAULT_QA_PRESENCE_SCRIPT;
      const bCli = (args) => vaultCli({ cliPath: context.binaries.cli, env: bEnv,
        args: ['vault', ...args], cwd: b.layout.root, stdin: `${paired.token}\n` });
      const begin = await bCli(['join', 'begin', '--host', observedOrigin, '--token-stdin', '--name', 'F3-12 B']);
      io.capture('sas-b.txt', `${begin.stdout}${begin.stderr}`);
      const pending = await ownerFor(a, 'devices.pending_joins');
      io.capture('sas-a.txt', JSON.stringify(pending, null, 2));
      const row = pending.result?.find((entry) => entry.name === 'F3-12 B');
      const bCode = sasDigits(begin.stdout);
      const aCode = sasDigits(row?.sasCode);
      io.check('a', begin.status === 0 && aCode !== null && aCode === bCode,
        `CLI screens: A=${aCode}; B=${bCode}; begin exit=${begin.status}`);
      if (!row || !aCode || !bCode) throw new Error('no valid independent SAS outputs');
      const before = await ownerFor(a, 'devices.list');
      const wrong = `${aCode[0] === '0' ? '1' : '0'}${aCode.slice(1)}`;
      const frameStart = frames.length;
      const deniedA = await ownerFor(a, 'device.approve', { deviceId: row.deviceId, sasConfirmed: true, sasCode: wrong });
      const deniedB = await bCli(['join', 'confirm', '--code', wrong, '--token-stdin']);
      const after = await ownerFor(a, 'devices.list');
      const wrongFrames = frames.slice(frameStart);
      io.capture('mismatch.json', { before, after, deniedA, joinerExit: deniedB.status,
        joinerOutput: `${deniedB.stdout}${deniedB.stderr}`, frames: wrongFrames });
      io.check('c', replyCode(deniedA) === 'SAS_MISMATCH' && deniedB.status === 3
        && `${deniedB.stdout}${deniedB.stderr}`.includes('SAS_MISMATCH')
        && Array.isArray(before.result) && Array.isArray(after.result)
        && JSON.stringify(before.result) === JSON.stringify(after.result)
        && !after.result.some((device) => device.deviceId === row.deviceId) && wrongFrames.length === 0,
      `host refusal=${replyCode(deniedA)}; joiner exit=${deniedB.status}; sync requests=${wrongFrames.length}; device lists captured`);
      const added = await approvedFor(a, 'item.add', { kind: 'api_key', title: 'F3-12 synced item', secret: CANARY, tags: ['f3'] });
      const itemId = added.result?.id;
      if (!itemId) throw new Error('A item.add failed');
      const approval = await approvedFor(a, 'device.approve', { deviceId: row.deviceId, sasConfirmed: true, sasCode: row.sasCode });
      io.capture('approval.json', approval);
      if (approval.type !== 'vaultOwnerV1Ok') throw new Error('A enrollment approval failed');
      const confirmed = await bCli(['join', 'confirm', '--code', row.sasCode, '--token-stdin']);
      io.capture('sync.txt', `${confirmed.stdout}${confirmed.stderr}\nCLI stdout on B and owner pending-join output on A are the two screens.\n`);
      const listed = await agentRequest(path.join(b.layout.runtime, VAULT_AGENT_SOCKET_FILE),
        { id: randomUUID(), method: 'list_items', params: {} });
      io.capture('b-items.json', listed);
      const items = Array.isArray(listed.result) ? listed.result : listed.result?.items;
      io.check('b', confirmed.status === 0 && Array.isArray(items)
        && items.some((item) => item.id === itemId && item.title === 'F3-12 synced item'),
      `confirm exit=${confirmed.status}; host item ${itemId} present in B metadata=${Array.isArray(items) && items.some((item) => item.id === itemId)}`);
      const audit = readFileSync(path.join(a.layout.vaultHome, 'audit.jsonl'), 'utf8');
      io.capture('enrollment-audit.jsonl', audit);
      const entries = audit.trim().split('\n').filter(Boolean).map((line) => JSON.parse(line));
      io.check('d', enrollmentAudited(entries, row.deviceId), `device_added for ${row.deviceId} with approver=scripted observed=${enrollmentAudited(entries, row.deviceId)}`);
    } finally {
      if (proxy) { proxy.closeAllConnections(); await new Promise((resolve) => proxy.close(resolve)); }
      io.capture('sync-frames.json', frames);
      for (const [index, daemon] of [...daemons.entries()].reverse()) {
        io.capture(`stop-${index}.json`, { outcome: await daemon.stop() });
      }
      for (const [index, peer] of peers.entries()) {
        const log = path.join(peer.layout.data, 'logs', 'daemon.log');
        if (existsSync(log)) io.capture(`daemon-${index}-tail.log`, readFileSync(log, 'utf8').split('\n').slice(-100).join('\n'));
      }
    }
  });
}

export function scenarioSelfApproval(context) {
  return attemptScenario('F3-06', context, async (io) => {
    const forbidden = await io.agent('approvals.decide', { approval_id: randomUUID(), approve: true });
    io.capture('agent-decide.json', forbidden);
    io.check('a', replyCode(forbidden) === 'METHOD_NOT_AVAILABLE', `agent code=${replyCode(forbidden)}`);
    const item = await seed(io, 'F3-06');
    const policy = await io.approved('policy.apply', { toml: '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "*" }\naction = "ask"\nttl = "1h"\nmax_uses = 32\n' });
    io.capture('policy.json', policy);
    if (policy.type !== 'vaultOwnerV1Ok') throw new Error('ask policy was not applied');
    let settled = false;
    const pending = io.agent('request_lease', { item, purpose: { kind: 'http', host_allow: ['127.0.0.1'], header_name: 'Authorization' } })
      .then((reply) => { settled = true; return reply; }, (error) => { settled = true; return { error: { message: error.message } }; });
    let approval;
    try {
      const deadline = Date.now() + 10_000;
      // Each round trip reads the exact pending state; no fixed sleep or timing-based success.
      while (!settled && Date.now() < deadline) {
        const listed = await io.owner('approvals.list');
        approval = listed?.result?.find((entry) => entry.item_id === item);
        if (approval) break;
      }
      if (!approval) throw new Error('no pending approval observed within 10s');
      const params = { approval_id: approval.id, approve: true };
      const agent = await io.agent('approvals.decide', params);
      io.capture('agent-decide.json', agent);
      io.check('a', replyCode(agent) === 'METHOD_NOT_AVAILABLE', `agent code=${replyCode(agent)}`);
      writePresenceScript({ layout: context.plan.layout, runId: context.plan.runId, outcomes: ['deny'] });
      const owner = await io.owner('approvals.decide', params);
      io.capture('owner-decide.json', owner);
      io.check('b', replyCode(owner) === 'PRESENCE_DENIED', `owner code=${replyCode(owner)}`);
      await io.owner('approvals.decide', { approval_id: approval.id, approve: false });
      const reply = await pending;
      io.capture('request.json', reply);
      io.check('c', !containsLeaseToken(agent) && !containsLeaseToken(owner) && !containsLeaseToken(reply)
        && replyCode(reply) === 'REJECTED',
      `request code=${replyCode(reply)}; neither decision nor completed request returned a token`);
    } finally {
      writePresenceScript({ layout: context.plan.layout, runId: context.plan.runId, outcomes: [] });
      if (approval && !settled) {
        const cleanup = await io.owner('approvals.decide', { approval_id: approval.id, approve: false });
        io.capture('cleanup-reject.json', cleanup);
      }
      // agentRequest owns a bounded socket deadline even when setup fails.
      await pending;
    }
  });
}

async function allowPolicy(io) {
  const reply = await io.approved('policy.apply', { toml: '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "*" }\naction = "allow"\nttl = "1h"\nmax_uses = 32\n' });
  io.capture('policy.json', reply);
  if (reply.type !== 'vaultOwnerV1Ok') throw new Error('allow policy was not applied');
}

async function lease(io, item, purpose) {
  const reply = await io.agent('request_lease', { item, purpose });
  io.capture('lease.json', reply);
  if (!reply?.result?.token) throw new Error(`lease request failed: ${JSON.stringify(reply)}`);
  return reply.result;
}

function fixtureBinary(plan, name) {
  const source = ['/usr/bin/printenv', '/bin/printenv'].find(existsSync);
  if (!source) throw new Error('printenv fixture source is absent');
  const file = path.join(plan.layout.root, name);
  copyFileSync(realpathSync(source), file);
  return realpathSync(file);
}

function execPurpose(program) {
  return { kind: 'exec', program_path: program, interpreter: false,
    argv_template: [{ Literal: 'KEYFERRYX_SECRET' }], env_name: 'KEYFERRYX_SECRET' };
}

export function scenarioPinnedExec(context) {
  return attemptScenario('F3-07', context, async (io) => {
    const item = await seed(io, 'F3-07');
    await allowPolicy(io);
    const program = fixtureBinary(context.plan, 'f3-07-printenv');
    const grant = await lease(io, item, execPurpose(program));
    const args = (target) => ['exec', '--item', item, '--env', 'KEYFERRYX_SECRET', '--lease', grant.token, '--program', target, '--json'];
    const ran = await io.cli(args(program));
    io.capture('exec-pinned.txt', `${ran.stdout}${ran.stderr}`);
    const result = parseJsonOutput(ran);
    io.check('a', ran.status === 0 && result?.exit_code === 0, `CLI exit=${ran.status}; fixture exit=${result?.exit_code}`);
    io.check('b', typeof result?.stdout === 'string' && countCanary(result.stdout) === 0,
      `fixture stdout observed=${typeof result?.stdout === 'string'}; canary hits=${countCanary(result?.stdout ?? '')}`);
    const interpreterLease = await io.agent('request_lease', { item, purpose: execPurpose(realpathSync('/bin/sh')) });
    io.capture('interpreter-lease.json', interpreterLease);
    const interpreter = await io.cli(args('/bin/sh'));
    io.capture('exec-interpreter.txt', `${interpreter.stdout}${interpreter.stderr}`);
    // A nonzero exit alone cannot prove no spawn. Only a broker pre-spawn refusal can.
    // PROGRAM_MISMATCH is keyferryx's pre-spawn refusal when the named program is not the one the
    // lease pins (service/exec.rs); INTERPRETER_REFUSED and PROGRAM_CHANGED are the other two.
    const refused = ['INTERPRETER_REFUSED', 'PROGRAM_CHANGED', 'PROGRAM_MISMATCH'].some((code) => `${interpreter.stdout}${interpreter.stderr}`.includes(code));
    io.check('c', replyCode(interpreterLease) === 'LEASE_FAILED' && interpreter.status !== 0 && refused,
      `interpreter lease code=${replyCode(interpreterLease)}; same-token CLI exit=${interpreter.status}; pre-spawn refusal=${refused}; output=${firstLineOf(`${interpreter.stdout}${interpreter.stderr}`)}`);
    writeFileSync(program, Buffer.concat([readFileSync(program), Buffer.from('\0swapped-after-approval')]));
    const swapped = await io.cli(args(program));
    io.capture('exec-swapped.txt', `${swapped.stdout}${swapped.stderr}`);
    io.check('d', swapped.status !== 0 && /\bPROGRAM_CHANGED\b/.test(`${swapped.stdout}${swapped.stderr}`),
      `rewritten fixture CLI exit=${swapped.status}; PROGRAM_CHANGED=${/\bPROGRAM_CHANGED\b/.test(`${swapped.stdout}${swapped.stderr}`)}`);
    const audit = await io.cli(['audit', 'tail', '--n', '200', '--json']);
    io.capture('audit.json', `${audit.stdout}${audit.stderr}`);
  });
}

export function httpObservations(a, b, response, secret, header = 'authorization') {
  return {
    header: a.some((request) => request.headers[header] === secret),
    literal: a.some((request) => request.body === '{{secret}}' && request.headers[header] === secret),
    redirect: a.some((request) => request.url === '/redirect' && request.headers[header] === secret)
      && b.some((request) => request.url === '/landed' && !Object.keys(request.headers).some((name) => name.toLowerCase() === header)),
    redacted: typeof response?.body === 'string' && response.body.includes('[REDACTED:') && !response.body.includes(secret),
  };
}

async function listen(server) {
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('fixture listen deadline')), 10_000);
    server.once('error', (error) => { clearTimeout(timer); reject(error); });
    server.listen(0, '127.0.0.1', () => { clearTimeout(timer); resolve(); });
  });
  return `http://127.0.0.1:${server.address().port}`;
}

export function scenarioHttpOrigins(context) {
  return attemptScenario('F3-08', context, async (io) => {
    // Fixture-side receipt is deliberately not the canary. Headers/bodies are evidence of
    // intended delivery, not an agent leak; raw fixture evidence still gets the full canary scan.
    const secret = `f3-http-delivery-${context.plan.runId}`;
    const a = [];
    const b = [];
    let originB;
    const server = (records, redirect) => createServer((request, response) => {
      const chunks = [];
      request.on('data', (chunk) => chunks.push(chunk));
      request.on('end', () => {
        records.push({ method: request.method, url: request.url, headers: request.headers, body: Buffer.concat(chunks).toString('utf8') });
        if (redirect && request.url === '/redirect') {
          response.writeHead(302, { location: `${originB}/landed` });
          response.end();
        } else {
          response.writeHead(200, { 'content-type': 'text/plain' });
          response.end(secret);
        }
      });
    });
    const serverA = server(a, true);
    const serverB = server(b, false);
    try {
      originB = await listen(serverB);
      const originA = await listen(serverA);
      io.capture('fixture-origins.json', { originA, originB });
      const item = await seed(io, 'F3-08', secret);
      await allowPolicy(io);
      const grant = await lease(io, item, { kind: 'http', host_allow: ['127.0.0.1'], header_name: 'Authorization' });
      const args = (url, extra = []) => ['http', '--item', item, '--lease', grant.token, '--method', 'POST', '--url', url, '--json', ...extra];
      const direct = await io.cli(args(`${originA}/echo`, ['--body', '{{secret}}']));
      io.capture('response.txt', `${direct.stdout}${direct.stderr}`);
      const redirected = await io.cli(args(`${originA}/redirect`));
      io.capture('redirect-response.txt', `${redirected.stdout}${redirected.stderr}`);
      const before = a.length + b.length;
      const override = await io.cli(args(`${originA}/override`, ['--header', 'aUtHoRiZaTiOn:attacker']));
      io.capture('header-override.txt', `${override.stdout}${override.stderr}`);
      const observed = httpObservations(a, b, parseJsonOutput(direct), secret);
      io.check('a', direct.status === 0 && observed.header, `allowed origin received leased header=${observed.header}`);
      io.check('b', direct.status === 0 && observed.literal, `literal placeholder received=${observed.literal}`);
      io.check('c', redirected.status === 0 && observed.redirect, `cross-port origin redirect arrived without leased header=${observed.redirect}`);
      io.check('d', direct.status === 0 && observed.redacted && countCanary(direct.stdout) === 0, `echoed secret redacted=${observed.redacted}`);
      io.check('e', override.status !== 0 && /\bFORBIDDEN_HEADER_OVERRIDE\b/.test(`${override.stdout}${override.stderr}`)
        && before === a.length + b.length, `override exit=${override.status}; fixture requests before=${before}, after=${a.length + b.length}`);
    } finally {
      io.capture('origin-a.json', a);
      io.capture('origin-b.json', b);
      await Promise.all([serverA, serverB].map((fixture) => new Promise((resolve, reject) => {
        if (!fixture.listening) { resolve(); return; }
        fixture.close((error) => error ? reject(error) : resolve());
        fixture.closeAllConnections();
      })));
    }
  });
}

export function epochIncrementedOnce(before, after) {
  return Number.isSafeInteger(before) && before > 0 && Number.isSafeInteger(after) && after === before + 1;
}

export function scenarioHandover(context) {
  return attemptScenario('F3-10', context, async (io) => {
    const item = await seed(io, 'F3-10');
    await allowPolicy(io);
    const program = fixtureBinary(context.plan, 'f3-10-printenv');
    const grant = await lease(io, item, execPurpose(program));
    const execArgs = ['exec', '--item', item, '--env', 'KEYFERRYX_SECRET', '--lease', grant.token, '--program', program, '--json'];
    const ranBefore = await io.cli(execArgs);
    io.capture('lease-before.txt', `${ranBefore.stdout}${ranBefore.stderr}`);
    const before = await io.cli(['status', '--json']);
    io.capture('status-before.json', `${before.stdout}${before.stderr}`);
    const oldStatus = parseJsonOutput(before);
    const prepared = await daemonRequest(daemonSocketPath(context.plan.layout.runtime), { type: 'prepareHandover' });
    io.capture('prepare.json', prepared);
    if (prepared.type !== 'prepareHandoverOk' || typeof prepared.legacySocketPath !== 'string') {
      throw new Error(`PrepareHandover refused: ${JSON.stringify(prepared)}`);
    }
    // The daemon supplies this path, but a compromised reply must not let QA hand over a
    // production daemon. The legacy socket must stay within this run's private runtime.
    const relative = path.relative(context.plan.layout.runtime, prepared.legacySocketPath);
    if (!relative || relative.startsWith('..') || path.isAbsolute(relative)) throw new Error('legacy socket escaped private runtime');
    const predecessor = { ...context.daemon };
    const logs = path.join(context.plan.layout.root, 'handover-successor-logs');
    // Production starts a successor with FERRYX_DAEMON_SUCCESSOR=1 (daemon/server.rs, idle
    // upgrade; supervisor_linux.rs): it then waits up to 15 s for the predecessor's instance lock
    // (daemon/handover.rs successor_wait_from_env). Without it the successor loses the lock race
    // at once and cli.rs run_daemon_headless exits 0 as "another daemon already serves this
    // endpoint", which is a harness launch, not the handover under test.
    const successorPlan = {
      ...context.plan,
      layout: { ...context.plan.layout, logs },
      env: { ...context.plan.env, FERRYX_DAEMON_SUCCESSOR: '1' },
    };
    // The successor's tracing goes to <FERRYX_DATA_DIR>/logs/daemon.log (daemon/logging.rs
    // logs_dir), not stdout; keep its tail as evidence because the run root is removed later.
    const tracingTail = () => {
      try {
        return readFileSync(path.join(context.plan.layout.data, 'logs', 'daemon.log'), 'utf8')
          .split('\n').slice(-80).join('\n');
      } catch (error) {
        return `(no daemon tracing log: ${error.message})`;
      }
    };
    let successor = null;
    try {
      successor = await context.startRunDaemon({ plan: successorPlan, binaries: context.binaries,
        extraArgs: ['--handover-from', prepared.legacySocketPath],
        readyProbe: async () => {
          const reply = await io.cli(['status', '--json']);
          io.capture('successor-readiness.json', `${reply.stdout}${reply.stderr}`);
          const status = parseJsonOutput(reply);
          const beforeEpoch = oldStatus?.writer_epoch ?? oldStatus?.writerEpoch;
          const afterEpoch = status?.writer_epoch ?? status?.writerEpoch;
          return status?.ready === true && Number.isSafeInteger(afterEpoch) && afterEpoch > beforeEpoch;
        } }).catch((error) => {
          throw new Error(`${error.message}\n--- daemon tracing tail ---\n${tracingTail()}`);
        });
      // Preserve the runLane teardown owner: subsequent scenarios and final teardown use
      // this successor handle, never a stale PID or an unregistered process.
      Object.assign(context.daemon, successor);
      const after = await io.cli(['status', '--json']);
      io.capture('status-after.json', `${after.stdout}${after.stderr}`);
      const newStatus = parseJsonOutput(after);
      const oldEpoch = oldStatus?.writer_epoch ?? oldStatus?.writerEpoch;
      const newEpoch = newStatus?.writer_epoch ?? newStatus?.writerEpoch;
      io.capture('epoch.txt', `before=${oldEpoch}\nafter=${newEpoch}\n`);
      io.check('a', oldStatus?.ready === true && newStatus?.ready === true && epochIncrementedOnce(oldEpoch, newEpoch),
        `writer epoch before=${oldEpoch}; after=${newEpoch}; successor ready=${newStatus?.ready}`);
      const verified = await io.cli(['audit', 'verify', '--json']);
      io.capture('audit-verify.json', `${verified.stdout}${verified.stderr}`);
      const summary = parseJsonOutput(verified);
      io.check('b', verified.status === 0 && Number.isSafeInteger(summary?.entries) && summary.entries > 0
        && Number.isSafeInteger(summary?.files) && summary.files > 0,
      `audit verify exit=${verified.status}; entries=${summary?.entries}; files=${summary?.files}`);
      const ranAfter = await io.cli(execArgs);
      io.capture('lease-after.txt', `${ranAfter.stdout}${ranAfter.stderr}`);
      const resultBefore = parseJsonOutput(ranBefore);
      const resultAfter = parseJsonOutput(ranAfter);
      io.check('c', ranBefore.status === 0 && resultBefore?.exit_code === 0 && ranAfter.status === 0
        && resultAfter?.exit_code === 0 && typeof resultAfter.stdout === 'string'
        && resultAfter.stdout.includes('[REDACTED:') && countCanary(resultAfter.stdout) === 0,
      `same pre-handover token executed before=${resultBefore?.exit_code}, after=${resultAfter?.exit_code}; after CLI exit=${ranAfter.status}`);
    } finally {
      if (!successor) {
        const aborted = await daemonRequest(prepared.legacySocketPath, { type: 'abortHandover' });
        io.capture('abort.json', aborted);
      } else {
        const stopped = await predecessor.stop();
        io.capture('predecessor-stop.json', { outcome: stopped });
      }
      const log = path.join(logs, 'daemon.log');
      if (existsSync(log)) io.capture('successor-daemon.log', readFileSync(log, 'utf8'));
      io.capture('daemon-tracing-tail.log', tracingTail());
    }
  });
}
