#!/usr/bin/env bun
// Two-machine browser-vault-everywhere QA proof harness (Plan Todo 18).
//
// Runs strictly under Bun (never node/npx/npm) against ONE isolated local account/relay server,
// daemon-only machine P (headless Pro), aware desktop-app machine A (Air), and on-demand machine C,
// with completely isolated FERRYX_DATA_DIR, FERRYX_RUNTIME_DIR, and FERRYX_VAULT_HOME per machine.
// NEVER touches production daemons, vaults, or browser profiles.
//
// Usage:
//   bun scripts/qa/browser-vault-everywhere/run.mjs [options]
//
// Options:
//   --out-dir <dir>         Output directory for result.json and screenshots
//   --ferryx-bin <path>     Path to `ferryx` daemon binary (auto-discovered if omitted)
//   --cli-bin <path>        Path to `ferryx-cli` binary (auto-discovered if omitted)
//   --account-bin <path>    Path to `ferryx-account` binary (auto-discovered if omitted)
//   --relay-bin <path>      Path to `ferryx-relay` binary (auto-discovered if omitted)
//   --engine-dir <path>     Path to Chromium engine directory containing ferryx_engine
//   --scenario <spec>       `all` | `happy` | `degraded` | comma-separated `IS-1,IS-3,...`
//   --skip-engine           Allow running without Chromium engine (marks engine rows SKIPPED_NO_ENGINE)
//   --require-engine        Fail preflight immediately if Chromium engine is not present
//   --keep-temp             Keep isolated per-machine temp directories after exit
//   --help, -h              Print usage and exit 0
//
// Exit codes:
//   0  EVERY selected IS row and degraded-mode check is PASS with zero secret/PII leakage
//   1  One or more checks FAILED, skipped due to missing engine, or leaked sensitive data
//   2  Usage / argument error

import { randomBytes } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { CHECK_RUNNERS } from './checks.mjs';
import {
  IsolatedCluster,
  makeQaRunId,
  openDaemonEventStream,
  resolveBinaries,
  waitUntil,
} from './cluster.mjs';
import { startFixtureSuite, verifyFixturePortsReleased } from './fixtures.mjs';
import {
  ALL_IS_IDS,
  buildVerdictReport,
  DEGRADED_IS_IDS,
  HAPPY_IS_IDS,
  redactText,
  validateVerdictReport,
} from './redaction.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
export const REPO_ROOT = path.resolve(HERE, '../../..');

export class UsageError extends Error {
  constructor(message) {
    super(message);
    this.name = 'UsageError';
  }
}

export const USAGE_TEXT = `Usage: bun scripts/qa/browser-vault-everywhere/run.mjs [options]

Options:
  --out-dir <dir>         Directory for result.json and screenshots
  --ferryx-bin <path>     Path to ferryx binary (auto-discovered if omitted)
  --cli-bin <path>        Path to ferryx-cli binary (auto-discovered if omitted)
  --account-bin <path>    Path to ferryx-account binary (auto-discovered if omitted)
  --relay-bin <path>      Path to ferryx-relay binary (auto-discovered if omitted)
  --engine-dir <path>     Path to Chromium engine directory (default: FERRYX_CEF_ENGINE_DIR)
  --scenario <spec>       all | happy | degraded | IS-1,IS-2,... (default: all)
  --skip-engine           Skip engine-only browser assertions (never fakes PASS)
  --require-engine        Fail immediately if ferryx_engine is absent
  --keep-temp             Keep isolated run temp directory after exit
  --help, -h              Show this help
`;

/** Resolves `--scenario` into an ordered, deduplicated array of IS IDs. */
export function selectScenarios(spec = 'all') {
  const raw = String(spec ?? 'all').trim();
  if (!raw || raw.toLowerCase() === 'all') return [...ALL_IS_IDS];
  if (raw.toLowerCase() === 'happy') return [...HAPPY_IS_IDS];
  if (raw.toLowerCase() === 'degraded') return [...DEGRADED_IS_IDS];

  const chosen = [];
  const seen = new Set();
  for (const part of raw.split(',').map((s) => s.trim().toUpperCase()).filter(Boolean)) {
    if (!ALL_IS_IDS.includes(part)) {
      throw new UsageError(`unknown scenario "${part}"; expected all, happy, degraded, or ${ALL_IS_IDS.join(',')}`);
    }
    if (!seen.has(part)) {
      seen.add(part);
      chosen.push(part);
    }
  }
  if (chosen.length === 0) {
    throw new UsageError('--scenario produced an empty scenario list');
  }
  return chosen;
}

/** Parses CLI arguments strictly (rejecting unknown flags and conflicting engine flags). */
export function parseArgs(argv = []) {
  const out = {
    help: false,
    outDir: null,
    ferryxBin: null,
    cliBin: null,
    accountBin: null,
    relayBin: null,
    engineDir: null,
    scenarioSpec: 'all',
    scenarios: [...ALL_IS_IDS],
    skipEngine: false,
    requireEngine: false,
    keepTemp: false,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const eq = arg.indexOf('=');
    const flag = eq === -1 ? arg : arg.slice(0, eq);
    const inline = eq === -1 ? undefined : arg.slice(eq + 1);
    const nextValue = () => {
      const val = inline ?? argv[++i];
      if (val === undefined || (inline === undefined && val.startsWith('--'))) {
        throw new UsageError(`${flag} requires a value`);
      }
      return val;
    };

    switch (flag) {
      case '--help':
      case '-h':
        out.help = true;
        break;
      case '--out-dir':
        out.outDir = path.resolve(nextValue());
        break;
      case '--ferryx-bin':
        out.ferryxBin = path.resolve(nextValue());
        break;
      case '--cli-bin':
        out.cliBin = path.resolve(nextValue());
        break;
      case '--account-bin':
        out.accountBin = path.resolve(nextValue());
        break;
      case '--relay-bin':
        out.relayBin = path.resolve(nextValue());
        break;
      case '--engine-dir':
        out.engineDir = path.resolve(nextValue());
        break;
      case '--scenario':
        out.scenarioSpec = nextValue();
        break;
      case '--skip-engine':
        out.skipEngine = true;
        break;
      case '--require-engine':
        out.requireEngine = true;
        break;
      case '--keep-temp':
        out.keepTemp = true;
        break;
      default:
        throw new UsageError(`unknown argument "${arg}"`);
    }
  }

  if (out.skipEngine && out.requireEngine) {
    throw new UsageError('--skip-engine and --require-engine are mutually exclusive');
  }
  out.scenarios = selectScenarios(out.scenarioSpec);
  return out;
}

/**
 * Runs the selected IS-1..IS-15 verification suite against a completely isolated local cluster.
 */
export async function runHarness(options) {
  const startedAt = new Date().toISOString();
  const startedMs = Date.now();
  const runId = makeQaRunId();
  const shortNonce = randomBytes(4).toString('hex');

  const outDir = options.outDir ?? path.join(REPO_ROOT, '.omo', 'evidence', 'browser-vault-everywhere', runId);
  const screenshotsDir = path.join(outDir, 'screenshots');
  const tempRoot = path.join(os.tmpdir(), `fx-bve-run-${runId}-${shortNonce}`);
  // Keep Unix socket runtime dirs super short (< 40 chars) for macOS 104-byte sun_path limit.
  const runtimeBaseDir = path.join(os.tmpdir(), `fx-bve-${shortNonce}`);
  mkdirSync(outDir, { recursive: true, mode: 0o700 });
  mkdirSync(screenshotsDir, { recursive: true, mode: 0o700 });

  const binaries = resolveBinaries(REPO_ROOT, {
    ferryxBin: options.ferryxBin,
    cliBin: options.cliBin,
    accountBin: options.accountBin,
    relayBin: options.relayBin,
    engineDir: options.engineDir,
  });

  if (!binaries.cli) {
    throw new Error('ferryx-cli binary not found; pass --cli-bin <path> or build with cargo');
  }
  if (!binaries.account && !binaries.relay) {
    throw new Error('neither ferryx-account nor ferryx-relay found; pass --account-bin / --relay-bin');
  }

  const engineAvailable = !options.skipEngine && Boolean(binaries.engineDir);
  if (options.requireEngine && !engineAvailable) {
    throw new Error('Chromium engine (ferryx_engine) is required (--require-engine) but not found via --engine-dir or FERRYX_CEF_ENGINE_DIR');
  }

  const sensitiveSet = new Set();
  const registerSensitive = (...values) => {
    for (const v of values) {
      if (typeof v === 'string' && v.length >= 4) sensitiveSet.add(v);
    }
  };
  const sensitiveNeedles = () => [...sensitiveSet];

  const fixtures = await startFixtureSuite();
  registerSensitive(
    fixtures.tokens.siteACookie,
    fixtures.tokens.siteALocalStorage,
    fixtures.tokens.siteBCookie,
    fixtures.tokens.deviceBoundCookie,
    fixtures.tokens.vaultExpectedHeader,
    fixtures.origins.siteA,
    fixtures.origins.siteB,
    fixtures.origins.deviceBound,
    fixtures.origins.localDev127,
    fixtures.origins.localDevLocalhost,
    fixtures.origins.localDevIpv6,
    fixtures.origins.vaultHttp,
  );

  const cluster = new IsolatedCluster({
    runId,
    runDir: tempRoot,
    runtimeBaseDir,
    binaries,
    skipEngine: options.skipEngine,
  });
  registerSensitive(cluster.machineToken);

  const onSignal = async (signal) => {
    console.error(`[bve-qa] caught ${signal}; cleaning up isolated cluster...`);
    await fixtures.stop().catch(() => {});
    await cluster.cleanup({ keepRunDir: options.keepTemp }).catch(() => {});
    process.exit(130);
  };
  process.once('SIGINT', () => { onSignal('SIGINT'); });
  process.once('SIGTERM', () => { onSignal('SIGTERM'); });

  const checks = [];
  let machineA = null;
  let machineP = null;
  let hostPOnA = null;
  let syncInitialized = false;
  let recoverySecret = null;
  let contenderMachine = null;
  let thirdMachineC = null;

  try {
    // 1. If standalone `ferryx-account` AND `ferryx-relay` are both present, boot `ferryx-account`
    // first on `accountDataDir` to verify standalone `ferryx-account` initializes cleanly, then
    // switch to `ferryx-relay` on the same `accountDataDir` for full two-machine Noise-IK pairing.
    if (binaries.account && binaries.relay) {
      await cluster.startAccountService({ preferStandaloneAccount: true });
      await cluster.stopAccountService();
    }
    await cluster.startAccountService();

    // 2. Start daemon-only machine P (headless Pro) and app machine A (Air).
    machineP = cluster.createMachine('p');
    machineA = cluster.createMachine('a');
    if (machineP.controllerSecret) registerSensitive(machineP.controllerSecret);
    if (machineA.controllerSecret) registerSensitive(machineA.controllerSecret);
    await cluster.startDaemon('p');
    await cluster.startDaemon('a');

    // 3. Sign both machines into the same fresh isolated account.
    const accountEmail = `bve-${runId}@qa.invalid`;
    const sessP = await cluster.signInMachine('p', { email: accountEmail });
    const sessA = await cluster.signInMachine('a', { email: accountEmail });
    if (sessP?.sessionToken) registerSensitive(sessP.sessionToken);
    if (sessA?.sessionToken) registerSensitive(sessA.sessionToken);

    // 4. Attach aware desktop stream on A (P remains strictly daemon-only!).
    const reattachAwareDesktopA = async () => {
      if (machineA.eventStream) {
        await machineA.eventStream.close().catch(() => {});
      }
      machineA.eventStream = await openDaemonEventStream(machineA.daemonSocket, {
        announceAware: true,
        clientCapabilities: ['browserSyncV1'],
      });
    };
    await reattachAwareDesktopA();

    // 5. Connect relay gateways and pair A <-> P if ferryx-relay is running.
    if (binaries.relay) {
      await cluster.connectRelayGateway('p');
      await cluster.connectRelayGateway('a');
      hostPOnA = await cluster.pairMachines('a', 'p');
      await cluster.pairMachines('p', 'a');
    }

    const reconnectGatewaysAfterAccountRestart = async () => {
      if (!binaries.relay) return;
      for (const role of ['p', 'a']) {
        const m = cluster.machines.get(role);
        if (m?.proc) {
          await cluster.connectRelayGateway(role).catch(() => {});
        }
      }
      if (cluster.machines.get('a')?.proc && cluster.machines.get('p')?.proc) {
        const refreshed = await cluster.pairMachines('a', 'p').catch(() => null);
        if (refreshed) hostPOnA = refreshed;
      }
    };

    const refreshRecoverySecret = async () => {
      const reply = await machineA.daemonRpc({
        type: 'browserSyncCall',
        op: { op: 'recoverySecret' },
      });
      if (reply?.type === 'browserSyncCallOk' && typeof reply.value === 'string' && reply.value) {
        recoverySecret = reply.value;
        registerSensitive(recoverySecret);
      }
      return recoverySecret;
    };

    const ensureSyncActive = async () => {
      if (syncInitialized) return;
      const enableA = await machineA.cli(['browser', 'sync', 'enable', '--device-name', 'Air-A', '--show-secret', '--json']);
      if (enableA.code !== 0) {
        throw new Error(`browser sync enable on A failed (exit ${enableA.code}): ${redactText(enableA.stderr, sensitiveNeedles())}`);
      }
      recoverySecret = enableA.json?.recoverySecret ?? (await refreshRecoverySecret());
      if (recoverySecret) registerSensitive(recoverySecret);

      // Enable on P (auto-join if vault devices already paired, or recover via sync secret).
      const enableP = await machineP.cli(['browser', 'sync', 'enable', '--device-name', 'Pro-P', '--json']);
      if (enableP.code !== 0 || enableP.json?.outcome === 'needsKey') {
        if (!recoverySecret) throw new Error('no recovery secret available to join P to browser sync');
        const recP = await machineP.cli(['browser', 'sync', 'recover', recoverySecret, '--json']);
        if (recP.code !== 0) {
          throw new Error(`browser sync recover on P failed (exit ${recP.code})`);
        }
      }
      await machineA.cli(['browser', 'sync', 'now', '--json']);
      await machineP.cli(['browser', 'sync', 'now', '--json']);

      // Ensure vault.accountSync is enabled on both A and P so vault mailbox & policy sync run cleanly.
      await machineA.daemonRpc({ type: 'browserSyncCall', op: { op: 'setVaultAccountSync', enabled: true } });
      await machineP.daemonRpc({ type: 'browserSyncCall', op: { op: 'setVaultAccountSync', enabled: true } });

      // Wait until A and P have exchanged vault device introductions (if paired via relay).
      if (binaries.relay) {
        const pDeviceId = (await machineP.ownerRpc('status', {}))?.result?.device_id;
        if (pDeviceId) {
          await waitUntil(
            async () => {
              await machineA.cli(['browser', 'sync', 'now', '--json']);
              await machineP.cli(['browser', 'sync', 'now', '--json']);
              const devs = (await machineA.ownerRpc('devices.list', {}))?.result ?? [];
              return Array.isArray(devs) && devs.some((d) => (d.deviceId ?? d.device_id) === pDeviceId);
            },
            { timeoutMs: 25_000, intervalMs: 300, label: 'vault device enrollment between A and P' },
          );
        }
      }
      syncInitialized = true;
    };

    const ensureContenderMachine = async () => {
      if (contenderMachine) return contenderMachine;
      contenderMachine = cluster.createMachine('contender');
      await cluster.startDaemon('contender');
      await cluster.signInMachine('contender', { email: accountEmail });
      if (binaries.relay) {
        await cluster.connectRelayGateway('contender');
      }
      return contenderMachine;
    };

    const ensureThirdMachineC = async () => {
      if (thirdMachineC) return thirdMachineC;
      thirdMachineC = cluster.createMachine('c');
      await cluster.startDaemon('c');
      await cluster.signInMachine('c', { email: accountEmail });
      if (binaries.relay) {
        await cluster.connectRelayGateway('c');
        await cluster.pairMachines('a', 'c');
        await cluster.pairMachines('c', 'a');
      }
      await refreshRecoverySecret();
      if (recoverySecret) {
        await thirdMachineC.cli(['browser', 'sync', 'recover', recoverySecret, '--json']);
      } else {
        await thirdMachineC.cli(['browser', 'sync', 'enable', '--device-name', 'Machine-C', '--json']);
      }
      await thirdMachineC.daemonRpc({ type: 'browserSyncCall', op: { op: 'setVaultAccountSync', enabled: true } });
      await thirdMachineC.cli(['browser', 'sync', 'now', '--json']);
      const cDeviceId = (await thirdMachineC.ownerRpc('status', {}))?.result?.device_id;
      if (cDeviceId) {
        await waitUntil(
          async () => {
            await machineA.cli(['browser', 'sync', 'now', '--json']);
            const devs = (await machineA.ownerRpc('devices.list', {}))?.result ?? [];
            return Array.isArray(devs) && devs.some((d) => (d.deviceId ?? d.device_id) === cDeviceId);
          },
          { timeoutMs: 25_000, intervalMs: 300, label: 'vault device enrollment for machine C' },
        );
      }
      return thirdMachineC;
    };

    const ctx = {
      repoRoot: REPO_ROOT,
      runId,
      shortNonce,
      outDir,
      screenshotsDir,
      cluster,
      fixtures,
      machineA,
      machineP,
      get hostPOnA() { return hostPOnA; },
      get recoverySecret() { return recoverySecret; },
      engineAvailable,
      skipEngine: options.skipEngine,
      registerSensitive,
      sensitiveNeedles,
      ensureSyncActive,
      refreshRecoverySecret,
      reattachAwareDesktopA,
      reconnectGatewaysAfterAccountRestart,
      ensureContenderMachine,
      ensureThirdMachineC,
    };

    // 6. Execute each selected IS scenario in order.
    for (const scenarioId of options.scenarios) {
      const runner = CHECK_RUNNERS[scenarioId];
      if (!runner) {
        throw new Error(`no check runner registered for ${scenarioId}`);
      }
      console.log(`[bve-qa] running ${scenarioId}...`);
      const result = await runner(ctx);
      checks.push(result);
      console.log(`[bve-qa] ${scenarioId}: ${result.status} (${result.durationMs}ms)${result.failureReason ? ` - ${result.failureReason}` : ''}`);
    }
  } finally {
    // Clean up browser sync key slot from OS keystore before shutting down daemons so zero test
    // entries linger in macOS Keychain / Linux Secret Service.
    if (thirdMachineC?.proc) {
      await thirdMachineC.cli(['browser', 'sync', 'disable', '--json'], { timeoutMs: 10_000 }).catch(() => {});
    }
    if (machineA?.proc) {
      await machineA.cli(['browser', 'sync', 'disable', '--delete-server-data', '--json'], { timeoutMs: 10_000 }).catch(() => {});
    }
    if (machineP?.proc) {
      await machineP.cli(['browser', 'sync', 'disable', '--json'], { timeoutMs: 10_000 }).catch(() => {});
    }
    await fixtures.stop().catch(() => {});
    verifyFixturePortsReleased(fixtures.ports, fixtures.host);
    await cluster.cleanup({ keepRunDir: options.keepTemp }).catch(() => {});
  }

  const report = buildVerdictReport({
    runId,
    startedAt,
    durationMs: Date.now() - startedMs,
    selectedScenarios: options.scenarios,
    engineMode: engineAvailable ? 'chromium' : (options.skipEngine ? 'skipped' : 'missing'),
    host: {
      platform: process.platform,
      arch: process.arch,
      release: os.release(),
    },
    binaries: {
      cli: binaries.cli ? path.basename(binaries.cli) : null,
      ferryx: binaries.ferryx ? path.basename(binaries.ferryx) : null,
      account: binaries.account ? path.basename(binaries.account) : null,
      relay: binaries.relay ? path.basename(binaries.relay) : null,
      enginePresent: Boolean(binaries.engineDir),
    },
    checks,
    dynamicNeedles: sensitiveNeedles(),
  });

  const schemaErrors = validateVerdictReport(report);
  if (schemaErrors.length > 0) {
    report.overall = 'FAIL';
    report.schemaErrors = schemaErrors;
  }

  const reportPath = path.join(outDir, 'result.json');
  writeFileSync(reportPath, `${JSON.stringify(report, null, 2)}\n`, { mode: 0o600 });
  return { report, reportPath };
}

async function main() {
  let options;
  try {
    options = parseArgs(process.argv.slice(2));
  } catch (error) {
    if (error instanceof UsageError) {
      console.error(`error: ${error.message}\n\n${USAGE_TEXT}`);
      process.exit(2);
    }
    throw error;
  }

  if (options.help) {
    console.log(USAGE_TEXT);
    process.exit(0);
  }

  try {
    const { report, reportPath } = await runHarness(options);
    console.log(`[bve-qa] verdict: ${report.overall} (pass=${report.summary.pass}/${report.summary.total}, leaks=${report.leakScan.leakCount})`);
    console.log(`[bve-qa] report: ${reportPath}`);
    process.exit(report.overall === 'PASS' ? 0 : 1);
  } catch (error) {
    console.error(`[bve-qa] fatal: ${redactText(error?.message ?? String(error))}`);
    process.exit(1);
  }
}

if (import.meta.main) {
  await main();
}
