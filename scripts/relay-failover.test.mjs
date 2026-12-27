import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { Database } from "bun:sqlite";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  ACCEPT_STALE_REPLICA,
  CONFIRM_POWER_OFF,
  CONFIRM_STANDBY_OFF,
  FailoverConfigError,
  NEW_RELAY,
  PINNED_LITESTREAM_SHA256,
  PROBE_TOKEN,
  TLS_STAGED_DIR,
  applyDnsStep,
  applyPlan,
  backupStatusPlan,
  classifyProbe,
  demotePlan,
  deployStandbyPlan,
  dnsPlan,
  inspectDnsRecords,
  loadConfig,
  promoteStandbyPlan,
  recordPromotedGeneration,
  replicaPathForGeneration,
  resolveCloudflareToken,
  resumePrimaryPlan,
  validateConfig,
  verifyDnsPreflight,
} from "./relay-failover.mjs";

const SCRIPTS = dirname(fileURLToPath(import.meta.url));
const FIXTURES = join(SCRIPTS, "fixtures", "relay-failover");
const CONFIG = join(FIXTURES, "config.json");

const expected = (name) => JSON.parse(readFileSync(join(FIXTURES, name), "utf8"));

function dryRun(...args) {
  const result = spawnSync(process.execPath, [join(SCRIPTS, "relay-failover.mjs"), ...args, "--config", CONFIG], {
    encoding: "utf8",
  });
  expect(result.status).toBe(0);
  return JSON.parse(result.stdout);
}

const baseConfig = () => JSON.parse(readFileSync(CONFIG, "utf8"));

function makeSudoStub(binDir) {
  writeFileSync(
    join(binDir, "sudo"),
    `#!/bin/sh
if [ "$1" = "-u" ]; then shift 2; fi
if [ "$1" = "chown" ]; then exit 0; fi
if [ "$1" = "install" ]; then
  shift
  args=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -o|-g) shift 2 ;;
      *) args="$args $(printf '%s' "$1" | sed "s/'/'\\\\''/g; s/^/'/; s/\$/'/")"; shift ;;
    esac
  done
  eval "exec /usr/bin/install $args"
fi
exec "$@"
`,
  );
  chmodSync(join(binDir, "sudo"), 0o755);
}

/** An ssh that runs the command here, so a script's remote half is executed too. */
function makeSshStub(binDir) {
  makeSudoStub(binDir);
  writeFileSync(join(binDir, "ssh"), '#!/bin/sh\nshift\nexec sh -c "$*"\n');
  writeFileSync(join(binDir, "chown"), "#!/bin/sh\nexit 0\n");
  chmodSync(join(binDir, "ssh"), 0o755);
  chmodSync(join(binDir, "chown"), 0o755);
}

const commandOf = (plan, id) => plan.steps.find((step) => step.id === id).command;

/**
 * A directory that plays one host: `systemctl show` reports the units named in `active`, and curl
 * answers `health` (null: connection refused). `run` executes a generated command there.
 */
function fakeHost(prefix) {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), prefix)));
  const bin = join(dir, "bin");
  mkdirSync(bin);
  makeSshStub(bin);
  const stub = (name, body) => {
    writeFileSync(join(bin, name), `#!/bin/sh\n${body}\n`);
    chmodSync(join(bin, name), 0o755);
  };
  const host = {
    dir,
    stub,
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}` },
    path: (...parts) => join(dir, ...parts),
    active(...units) {
      stub(
        "systemctl",
        `echo "$*" >> '${dir}/systemctl.log'\ncase "$1" in show) for u; do :; done; case " ${units.join(" ")} " in *" $u "*) echo active ;; *) echo inactive ;; esac ;; esac`,
      );
    },
    health(role) {
      stub("curl", role === null ? "exit 7" : `echo '{"ok":true,"role":"${role}"}'`);
    },
    run(command) {
      const local = command.replaceAll("/etc/", `${dir}/etc/`).replaceAll(TLS_STAGED_DIR, `${dir}/staged`);
      return spawnSync("sh", ["-c", local], { env: host.env, encoding: "utf8" });
    },
    remove: () => rmSync(dir, { recursive: true, force: true }),
  };
  host.active();
  host.health(null);
  mkdirSync(join(dir, "etc", "ferryx"), { recursive: true });
  return host;
}

/** The fixture config with one role's directories inside `host`. */
function configOn(host, role) {
  const config = baseConfig();
  Object.assign(config[role], {
    binary: host.path("ferryx-relay"),
    dataDir: host.path("data"),
    relayDataDir: host.path("relay"),
    tlsCacheDir: host.path("tls"),
  });
  mkdirSync(config[role].dataDir, { recursive: true });
  return config;
}

const UNREACHABLE = { code: 255, out: "", err: "ssh: connect to host primary.example.net port 22: Operation timed out\r\n" };
const REACHABLE = { code: 0, out: `${PROBE_TOKEN}\n`, err: "" };

/** Applies a plan with a scripted probe answer; `fail` names steps that fail. */
async function applyScripted(planOf, { probe = REACHABLE, fail = [], age = 5, ...options } = {}) {
  const config = validateConfig(baseConfig());
  const ran = [];
  let error = null;
  try {
    await applyPlan(planOf(config), config, {
      executeApi: async (step) => ran.push(step.id),
      execute: async (step) => {
        ran.push(step.id);
        if (fail.includes(step.id)) throw new Error(`${step.id} exited 255`);
        if (step.kind === "probe") return probe;
        return { code: 0, out: step.id === "replica-age" ? `newest_replica_at=2026-12-23T01:02:03Z age_seconds=${age}` : "" };
      },
      ...options,
    });
  } catch (thrown) {
    error = thrown.message;
  }
  return { ran, error };
}
const promote = (options) => applyScripted(promoteStandbyPlan, options);
const resume = (options) => applyScripted(resumePrimaryPlan, { readDns: async () => ({ content: baseConfig().primary.ip }), ...options });

describe("relay-failover plans and fixtures", () => {
  test.each([
    [["deploy-standby"], "deploy-standby.plan.json"],
    [["promote-standby"], "promote-standby.plan.json"],
    [["resume-primary"], "resume-primary.plan.json"],
    [["demote", "primary"], "demote-primary.plan.json"],
    [["dns", "standby"], "dns-standby.plan.json"],
  ])("%p dry-run plan matches the fixture", (args, fixture) => {
    expect(dryRun(...args)).toEqual(expected(fixture));
  });

  test("standby is read-only before holding a database, never replicates, and uses 7d cross-region litestream", () => {
    const plan = deployStandbyPlan(validateConfig(baseConfig()));
    const ids = plan.steps.map((step) => step.id);
    expect(ids.indexOf("standby-marker")).toBeLessThan(ids.indexOf("standby-first-restore"));
    expect(ids.indexOf("standby-first-restore")).toBeLessThan(ids.indexOf("standby-start"));
    expect(plan.steps.find((step) => step.id === "standby-start").command).toContain("disable --now litestream.service");

    const lsConfig = plan.steps.find((step) => step.id === "standby-litestream-config").content;
    expect(lsConfig).toContain("retention: 168h");
    expect(lsConfig).toContain("region: us-west-004");

    const installCmd = plan.steps.find((step) => step.id === "primary-install-litestream").command;
    expect(installCmd).toContain(PINNED_LITESTREAM_SHA256["linux-amd64"]);
    expect(installCmd).toContain(PINNED_LITESTREAM_SHA256["linux-arm64"]);
    expect(installCmd).toContain("sha256sum -c -");
  });

  test("systemd unit runs --tls-domain, CAP_NET_BIND_SERVICE, no proxy trust header, and installs standby.conf + scheduled root TLS staging", () => {
    const plan = deployStandbyPlan(validateConfig(baseConfig()));
    const unit = plan.steps.find((step) => step.id === "standby-relay-unit").content;
    expect(unit).toContain("--tls-domain relay.ferryx.dev");
    expect(unit).toContain("AmbientCapabilities=CAP_NET_BIND_SERVICE");
    expect(unit).not.toContain("FERRYX_ACCOUNT_TRUST_PROXY_HEADERS");

    const dropin = plan.steps.find((step) => step.id === "standby-relay-dropin");
    expect(dropin.path).toBe("/etc/systemd/system/ferryx-relay.service.d/standby.conf");
    expect(dropin.content).toContain("--tls-domain relay-2.ferryx.dev");

    const dirs = plan.steps.find((step) => step.id === "standby-user-and-dirs").command;
    expect(dirs).toContain(`install -d -m 0700 -o root -g root '${TLS_STAGED_DIR}'`);

    const tlsScript = plan.steps.find((step) => step.id === "primary-tls-stage-sync-script").content;
    expect(tlsScript).toContain("chown -R root:root");
    expect(tlsScript).toContain("chmod 0700");
    expect(tlsScript).not.toContain('<<<"$remote_script"');

    const tlsTimer = plan.steps.find((step) => step.id === "primary-tls-stage-sync-timer").content;
    expect(tlsTimer).toContain("OnUnitActiveSec=6h");

    const tlsCopy = plan.steps.find((step) => step.id === "copy-tls-cache").command;
    expect(tlsCopy).toContain("/usr/local/bin/ferryx-tls-stage-sync.sh");
    expect(tlsCopy).toContain(`'${TLS_STAGED_DIR}'`);
    expect(plan.steps.find((step) => step.id === "primary-sync-timers").command).toContain(
      "restart ferryx-machine-keys-sync.timer ferryx-tls-stage-sync.timer",
    );
  });

  test("D13 promotion order checks the target first, then fences the relay before its replicator, and moves to a new replica", () => {
    const plan = promoteStandbyPlan(validateConfig(baseConfig()));
    const ids = plan.steps.map((step) => step.id);
    expect(ids).toEqual([
      "verify-standby-role",
      "verify-tls-cache",
      "verify-standby-dirs",
      "standby-litestream-config",
      "probe-primary",
      "verify-replication",
      "sync-machine-keys",
      "fence-primary",
      "prove-last-write",
      "final-machine-keys",
      "verify-primary-silent",
      "replica-age",
      "stop-restore-timer",
      "stop-relay",
      "final-restore",
      "remove-marker",
      "bump-lease-epoch",
      "install-tls-cache",
      "promoted-litestream-config",
      "record-generation",
      "start-replication",
      "promoted-health",
      "update-dns",
      "enable-promoted",
    ]);

    expect(plan.nextReplicaGeneration).toBe(2);
    expect(plan.nextReplicaPath).toBe("account-store/gen-2");
    expect(plan.steps.find((step) => step.id === "promoted-litestream-config").content).toContain("path: account-store/gen-2");

    const finalRestore = plan.steps.find((step) => step.id === "final-restore");
    expect(finalRestore.command).toContain("stop ferryx-standby-restore.service && sudo systemctl start ferryx-standby-restore.service");

    const fence = plan.steps.find((step) => step.id === "fence-primary").command;
    expect(fence.indexOf("disable --now ferryx-relay.service")).toBeGreaterThan(-1);
    expect(fence.indexOf("disable --now ferryx-relay.service")).toBeLessThan(fence.indexOf("disable --now litestream.service"));

    const healthStep = plan.steps.find((step) => step.id === "promoted-health");
    expect(healthStep.command).toContain("curl -sf --max-time 5 --resolve 'relay.ferryx.dev:443:127.0.0.1'");
    expect(healthStep.command).toContain("https://relay.ferryx.dev/healthz");
    expect(healthStep.command).toContain("date +%s");

    const tlsInstall = plan.steps.find((step) => step.id === "install-tls-cache");
    expect(tlsInstall.command).toContain(`sudo cp -a '${TLS_STAGED_DIR}/.'`);
    expect(tlsInstall.command).toContain("rm -f /etc/systemd/system/ferryx-relay.service.d/standby.conf");

    const dnsStep = plan.steps.find((step) => step.id === "update-dns");
    expect(dnsStep.body).toEqual({
      type: "A",
      name: "relay.ferryx.dev",
      content: "198.51.100.20",
      ttl: 60,
      proxied: false,
    });
  });

  test("executes generated install-tls-cache, verify-tls-cache, and verify-standby-role shell commands", () => {
    const dir = mkdtempSync(join(tmpdir(), "ferryx-failover-shell-"));
    try {
      const binDir = join(dir, "bin");
      const staged = join(dir, "staged");
      const emptyStaged = join(dir, "staged-empty");
      const absentStaged = join(dir, "staged-absent");
      const tlsDst = join(dir, "tls");
      const dataDir = join(dir, "account-data");
      const dropinDir = join(dir, "systemd-dropin");
      mkdirSync(binDir, { recursive: true });
      mkdirSync(staged, { recursive: true });
      mkdirSync(emptyStaged, { recursive: true });
      mkdirSync(dataDir, { recursive: true });
      mkdirSync(dropinDir, { recursive: true });
      writeFileSync(join(staged, "cert.pem"), "CERT");
      writeFileSync(join(staged, ".acme-meta"), "META");
      const dropinFile = join(dropinDir, "standby.conf");
      writeFileSync(dropinFile, "[Service]\n");
      const markerFile = join(dataDir, "standby.readonly");
      writeFileSync(markerFile, "");

      makeSudoStub(binDir);
      writeFileSync(join(binDir, "systemctl"), "#!/bin/sh\nexit 0\n");
      chmodSync(join(binDir, "systemctl"), 0o755);
      const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };

      const cfg = baseConfig();
      cfg.standby.tlsCacheDir = tlsDst;
      cfg.standby.dataDir = dataDir;
      const plan = promoteStandbyPlan(validateConfig(cfg));

      const verifyTlsTemplate = plan.steps.find((s) => s.id === "verify-tls-cache").command;
      expect(spawnSync("sh", ["-ec", verifyTlsTemplate.replaceAll(TLS_STAGED_DIR, absentStaged)], { env, encoding: "utf8" }).status).not.toBe(0);
      expect(spawnSync("sh", ["-ec", verifyTlsTemplate.replaceAll(TLS_STAGED_DIR, emptyStaged)], { env, encoding: "utf8" }).status).not.toBe(0);
      expect(spawnSync("sh", ["-ec", verifyTlsTemplate.replaceAll(TLS_STAGED_DIR, staged)], { env, encoding: "utf8" }).status).toBe(0);

      const tlsCmd = plan.steps
        .find((s) => s.id === "install-tls-cache")
        .command.replaceAll(TLS_STAGED_DIR, staged)
        .replaceAll("/etc/systemd/system/ferryx-relay.service.d/standby.conf", dropinFile);
      const res = spawnSync("sh", ["-ec", tlsCmd], { env, encoding: "utf8" });
      expect(res.status).toBe(0);
      expect(readFileSync(join(tlsDst, "cert.pem"), "utf8")).toBe("CERT");
      expect(readFileSync(join(tlsDst, ".acme-meta"), "utf8")).toBe("META");
      expect(statSync(tlsDst).mode & 0o777).toBe(0o700);
      expect(existsSync(dropinFile)).toBe(false);

      const roleCmd = plan.steps.find((s) => s.id === "verify-standby-role").command;
      const curlMock = join(binDir, "curl");
      writeFileSync(curlMock, '#!/bin/sh\nprintf \'{"ok":true,"role":"primary"}\'\n');
      chmodSync(curlMock, 0o755);
      const failPrimary = spawnSync("sh", ["-ec", roleCmd], { env, encoding: "utf8" });
      expect(failPrimary.status).not.toBe(0);
      expect(failPrimary.stderr).toContain("swap primary and standby");

      writeFileSync(curlMock, '#!/bin/sh\nprintf \'{"ok":true,"role":"standby"}\'\n');
      expect(spawnSync("sh", ["-ec", roleCmd], { env, encoding: "utf8" }).status).toBe(0);

      rmSync(markerFile);
      const failNoMarker = spawnSync("sh", ["-ec", roleCmd], { env, encoding: "utf8" });
      expect(failNoMarker.status).not.toBe(0);
      expect(failNoMarker.stderr).toContain("standby.readonly");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("executes primary-replica-exists against header-only, error, and valid litestream outputs", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-failover-replica-"));
    try {
      const binDir = join(dir, "bin");
      mkdirSync(binDir, { recursive: true });
      makeSudoStub(binDir);
      const envFile = join(dir, "litestream.env");
      writeFileSync(envFile, "LITESTREAM_TEST_LOADED=1\n");
      const lsStub = join(binDir, "litestream");
      const cfg = baseConfig();
      cfg.primary.dataDir = dir;
      const plan = deployStandbyPlan(validateConfig(cfg));
      const cmd = plan.steps
        .find((s) => s.id === "primary-replica-exists")
        .command.replaceAll("/etc/ferryx/litestream.env", envFile)
        .replace("$(date +%s) + 60", "$(date +%s) + 0");
      const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };

      writeFileSync(lsStub, "#!/bin/sh\necho 'name   generation         lag   start                  end'\n");
      chmodSync(lsStub, 0o755);
      expect(spawnSync("sh", ["-ec", cmd], { env, encoding: "utf8" }).status).not.toBe(0);

      writeFileSync(lsStub, "#!/bin/sh\necho 's3   0123456789abcdef   0s   2026-12-23T00:00:00Z   2026-12-23T00:00:01Z'\nexit 1\n");
      expect(spawnSync("sh", ["-ec", cmd], { env, encoding: "utf8" }).status).not.toBe(0);

      writeFileSync(
        lsStub,
        '#!/bin/sh\n[ "${LITESTREAM_TEST_LOADED:-}" = "1" ] || exit 9\necho \'name   generation         lag   start                  end\'\necho \'s3     0123456789abcdef   0s    2026-12-23T00:00:00Z   2026-12-23T00:00:01Z\'\n',
      );
      expect(spawnSync("sh", ["-ec", cmd], { env, encoding: "utf8" }).status).toBe(0);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("health checks poll until the role matches and give up at the deadline", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-failover-health-"));
    try {
      const attempts = join(dir, "attempts");
      writeFileSync(
        join(dir, "curl"),
        `#!/bin/sh\necho x >> '${attempts}'\nif [ "$(wc -l < '${attempts}')" -ge 2 ]; then echo '{"ok":true,"role":"primary"}'; else exit 7; fi\n`,
      );
      chmodSync(join(dir, "curl"), 0o755);
      const env = { ...process.env, PATH: `${dir}:${process.env.PATH}` };
      const steps = promoteStandbyPlan(validateConfig(baseConfig())).steps;
      const command = steps.find((step) => step.id === "promoted-health").command;
      expect(spawnSync("sh", ["-c", command], { env }).status).toBe(0);
      expect(readFileSync(attempts, "utf8")).toBe("x\nx\n");

      writeFileSync(join(dir, "curl"), `#!/bin/sh\necho '{"ok":true,"role":"standby"}'\n`);
      const expired = spawnSync("sh", ["-c", command.replace("+ 60 ))", "+ 0 ))")], { env, encoding: "utf8" });
      expect(expired.status).toBe(1);
      expect(expired.stderr).toContain("health check timed out");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("final-restore fails when the host ends up without a database", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-failover-restore-"));
    try {
      const binDir = join(dir, "bin");
      mkdirSync(binDir);
      makeSudoStub(binDir);
      writeFileSync(join(binDir, "systemctl"), "#!/bin/sh\nexit 0\n");
      chmodSync(join(binDir, "systemctl"), 0o755);
      const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };
      const cfg = baseConfig();
      cfg.standby.dataDir = join(dir, "data");
      mkdirSync(cfg.standby.dataDir);
      const command = promoteStandbyPlan(validateConfig(cfg)).steps.find((step) => step.id === "final-restore").command;
      expect(spawnSync("sh", ["-c", command], { env }).status).not.toBe(0);
      writeFileSync(join(cfg.standby.dataDir, "account-store.sqlite3"), "db");
      expect(spawnSync("sh", ["-c", command], { env }).status).toBe(0);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("ferryx-tls-stage-sync.sh replaces the staged cache as 0700 without touching its parent directory", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-tls-stage-"));
    try {
      const src = join(dir, "src");
      const dataDir = join(dir, "data");
      const parent = join(dir, "var-lib");
      const staged = join(parent, "staged");
      const binDir = join(dir, "bin");
      for (const path of [src, dataDir, parent, binDir]) mkdirSync(path);
      chmodSync(parent, 0o755);
      makeSshStub(binDir);
      const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };
      const sync = () =>
        spawnSync("bash", [join(SCRIPTS, "relay", "ferryx-tls-stage-sync.sh"), src, dataDir, "standby", staged], { env, encoding: "utf8" });

      expect(sync().status).toBe(1);
      expect(existsSync(staged)).toBe(false);

      writeFileSync(join(src, "relay.pem"), "CERT-V1");
      writeFileSync(join(src, ".meta"), "META-V1");
      expect(sync().status).toBe(0);
      expect(readFileSync(join(staged, "relay.pem"), "utf8")).toBe("CERT-V1");
      expect(readFileSync(join(staged, ".meta"), "utf8")).toBe("META-V1");
      expect(statSync(staged).mode & 0o777).toBe(0o700);
      expect(statSync(join(staged, "relay.pem")).mode & 0o777).toBe(0o600);
      expect(statSync(parent).mode & 0o777).toBe(0o755);

      rmSync(join(src, ".meta"));
      writeFileSync(join(src, "relay.pem"), "CERT-V2");
      expect(sync().status).toBe(0);
      expect(readFileSync(join(staged, "relay.pem"), "utf8")).toBe("CERT-V2");
      expect(existsSync(join(staged, ".meta"))).toBe(false);
      expect(readdirSync(parent)).toEqual(["staged"]);

      // tar unpacks a stream cut between two files without an error, so the receiver sees one file.
      writeFileSync(join(src, "second.pem"), "SECOND");
      writeFileSync(join(binDir, "ssh"), `#!/bin/sh\nshift\ncat > /dev/null\ntar -C '${src}' -cf - ./relay.pem | sh -c "$*"\n`);
      const cut = sync();
      expect(cut.status).not.toBe(0);
      expect(cut.stderr).toContain("incomplete copy");
      expect(readFileSync(join(staged, "relay.pem"), "utf8")).toBe("CERT-V2");
      expect(readdirSync(parent)).toEqual(["staged"]);
      makeSshStub(binDir);
      rmSync(join(src, "second.pem"));

      writeFileSync(join(dataDir, "standby.readonly"), "");
      writeFileSync(join(src, "relay.pem"), "CERT-V3-SHOULD-SKIP");
      expect(sync().status).toBe(0);
      expect(readFileSync(join(staged, "relay.pem"), "utf8")).toBe("CERT-V2");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("ferryx-standby-restore.sh fails and keeps the current copy when there is no replica", () => {
    const host = fakeHost("fx-standby-restore-");
    try {
      mkdirSync(host.path("data"));
      writeFileSync(host.path("data", "standby.readonly"), "");
      writeFileSync(host.path("data", "account-store.sqlite3"), "current");
      host.stub("litestream", 'case "$*" in *-if-replica-exists*) exit 0 ;; esac; echo "no matching backups found" >&2; exit 1');
      const restore = spawnSync("bash", [join(SCRIPTS, "relay", "ferryx-standby-restore.sh"), host.path("data")], { env: host.env });
      expect(restore.status).not.toBe(0);
      expect(readFileSync(host.path("data", "account-store.sqlite3"), "utf8")).toBe("current");
    } finally {
      host.remove();
    }
  });

  test("ferryx-machine-keys-sync.sh replaces the registry only on a standby and refuses a short copy", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-machine-keys-"));
    try {
      const binDir = join(dir, "bin");
      const [relay, account, standbyAccount, standbyRelay] = ["relay", "account", "standby-account", "standby-relay"].map((name) => join(dir, name));
      for (const path of [binDir, relay, account, standbyAccount, standbyRelay]) mkdirSync(path);
      makeSshStub(binDir);
      const env = { ...process.env, PATH: `${binDir}:${process.env.PATH}` };
      const script = join(SCRIPTS, "relay", "ferryx-machine-keys-sync.sh");
      const sync = () =>
        spawnSync("bash", [script, relay, account, "standby", standbyAccount, standbyRelay, "ferryx"], { env, encoding: "utf8" });
      const copy = join(standbyRelay, "machine_keys.json");
      writeFileSync(join(standbyAccount, "standby.readonly"), "");

      const missing = sync();
      expect(missing.status).toBe(1);
      expect(missing.stderr).toContain("MACHINE_KEYS_MISSING");
      expect(existsSync(copy)).toBe(false);

      writeFileSync(join(relay, "machine_keys.json"), '{"m1":"k1"}');
      expect(sync().status).toBe(0);
      expect(readFileSync(copy, "utf8")).toBe('{"m1":"k1"}');
      expect(statSync(copy).mode & 0o777).toBe(0o600);

      writeFileSync(join(relay, "machine_keys.json"), '{"m1":"k1","m2":"k2"}');
      writeFileSync(join(binDir, "ssh"), '#!/bin/sh\nshift\nhead -c 5 | sh -c "$*"\n');
      const short = sync();
      expect(short.status).not.toBe(0);
      expect(short.stderr).toContain("incomplete copy");
      expect(readFileSync(copy, "utf8")).toBe('{"m1":"k1"}');
      expect(readdirSync(standbyRelay)).toEqual(["machine_keys.json"]);

      makeSshStub(binDir);
      rmSync(join(standbyAccount, "standby.readonly"));
      const promoted = sync();
      expect(promoted.status).not.toBe(0);
      expect(promoted.stderr).toContain("receiver is not a standby");
      expect(readFileSync(copy, "utf8")).toBe('{"m1":"k1"}');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("backup-status fails only when the replica is behind the database, missing or unreadable", () => {
    const host = fakeHost("fx-backup-status-");
    try {
      const db = host.path("account-store.sqlite3");
      const replica = host.path("replica.sqlite3");
      const store = new Database(db, { create: true });
      store.exec("CREATE TABLE _litestream_seq (id INTEGER PRIMARY KEY, seq INTEGER); INSERT INTO _litestream_seq VALUES (1, 1)");
      store.exec("CREATE TABLE users (email TEXT); INSERT INTO users VALUES ('first@example.test')");
      store.close();
      copyFileSync(db, replica);
      const wroteSecondsAgo = (seconds) => utimesSync(db, new Date(), new Date(Date.now() - seconds * 1000));
      const at = (secondsAgo) => `${new Date(Date.now() - secondsAgo * 1000).toISOString().slice(0, 19)}Z`;
      const row = (generation, secondsAgo) => `s3 ${generation} 0s ${at(90_000)} ${at(secondsAgo)}`;
      const check = (rows, { exit = 0, restore = 0, limit = "120" } = {}) => {
        host.stub(
          "litestream",
          `case "$1" in restore) [ ${restore} -eq 0 ] || exit ${restore}; while [ "$1" != -o ]; do shift; done; exec cp '${replica}' "$2" ;; esac
cat <<'EOF'
name generation lag start end
${rows.join("\n")}
EOF
exit ${exit}`,
        );
        return spawnSync("bash", [join(SCRIPTS, "relay", "ferryx-backup-status.sh"), db, limit], { env: host.env, encoding: "utf8" });
      };

      wroteSecondsAgo(61);
      const fresh = check([row("00000000000000aa", 60), row("00000000000000bb", 86_400)]);
      expect(fresh.stderr).toBe("");
      expect(fresh.status).toBe(0);
      expect(Number(fresh.stdout.match(/age_seconds=(\d+)/)[1])).toBeWithin(60, 70);

      // Idle: the last write is replicated, however long ago that was.
      wroteSecondsAgo(86_400);
      expect(check([row("00000000000000aa", 86_390)]).status).toBe(0);
      const sameSecond = () => {
        const seconds = Math.floor(Date.now() / 1000) - 5000;
        utimesSync(db, new Date(), new Date(seconds * 1000));
        return check([`s3 00000000000000aa 0s ${at(90_000)} ${new Date(seconds * 1000).toISOString().slice(0, 19)}Z`]);
      };
      expect(sameSecond().status).toBe(0);
      // A checkpoint moved the file time, but the contents are the same apart from Litestream's own.
      const bookkeeping = new Database(db);
      bookkeeping.exec("UPDATE _litestream_seq SET seq = 2");
      bookkeeping.close();
      wroteSecondsAgo(1000);
      const checkpointed = check([row("00000000000000aa", 5000)]);
      expect(checkpointed.stdout).toContain("unreplicated_seconds=0");
      expect(checkpointed.status).toBe(0);
      expect(check([row("00000000000000aa", 5000)], { restore: 1 }).stderr).toContain("REPLICA_CHECK_FAILED");

      // Behind: a write older than the limit is not in the replica.
      const behind = new Database(db);
      behind.exec("INSERT INTO users VALUES ('second@example.test')");
      behind.close();
      // A write in the same second as the newest replica row can be missing from it.
      const hidden = sameSecond();
      expect(hidden.status).toBe(1);
      expect(hidden.stderr).toContain("BACKUP_STALE");
      expect(hidden.stdout).toMatch(/unreplicated_seconds=50\d\d /);
      wroteSecondsAgo(130);
      const stale = check([row("00000000000000aa", 5000)]);
      expect(stale.status).toBe(1);
      expect(stale.stderr).toContain("BACKUP_STALE");
      // A recent write is watched until it passes the limit, then it is stale too.
      wroteSecondsAgo(0);
      const recent = check([row("00000000000000aa", 5000)], { limit: "1" });
      expect(recent.status).toBe(1);
      expect(recent.stderr).toContain("BACKUP_STALE");
      // A copy cannot be ahead of its own replica, so a standby reports the age and nothing else.
      writeFileSync(host.path("standby.readonly"), "");
      const standby = check([row("00000000000000aa", 5000)]);
      expect(standby.status).toBe(0);
      expect(standby.stdout).toMatch(/ age_seconds=50\d\d$/m);
      expect(check([]).status).toBe(1);
      rmSync(host.path("standby.readonly"));

      expect(check([]).stderr).toContain("BACKUP_MISSING");
      expect(check([]).status).toBe(1);
      const failed = check([row("00000000000000aa", 1)], { exit: 1 });
      expect(failed.status).toBe(1);
      expect(failed.stderr).toContain("BACKUP_CHECK_FAILED");
    } finally {
      host.remove();
    }

    const step = backupStatusPlan(validateConfig(baseConfig())).steps[0];
    expect(step.host).toBe("root@primary.example.net");
    expect(step.command).toContain("/usr/local/bin/ferryx-backup-status.sh");
    const deploy = deployStandbyPlan(validateConfig(baseConfig())).steps;
    for (const host of ["primary", "standby"]) {
      expect(deploy.find((s) => s.id === `${host}-backup-status-unit`).content).toContain(
        "ExecStart=/usr/local/bin/ferryx-backup-status.sh /var/lib/ferryx/account-data/account-store.sqlite3 120",
      );
      expect(deploy.find((s) => s.id === `${host}-backup-status-timer`).content).toContain("OnUnitActiveSec=60s");
    }
    expect(deploy.find((s) => s.id === "primary-machine-keys-sync-timer").content).toContain("OnUnitActiveSec=60s");
  });

  test("files reach standby's private directories as root with sudo rsync, and demote enables relay and uses active generation", () => {
    const cfg = baseConfig();
    cfg.litestream.generation = 3;
    const plan = deployStandbyPlan(validateConfig(cfg));
    const copyKey = commandOf(plan, "copy-signing-key");
    expect(copyKey).toContain("sudo rsync");
    expect(copyKey).toContain("--rsync-path='sudo rsync'");
    expect(copyKey).toContain("--chown='ferryx:ferryx'");
    expect(plan.steps.find((s) => s.id === "copy-relay-keys").command).toContain("sudo /usr/local/bin/ferryx-machine-keys-sync.sh");
    expect(plan.steps.find((s) => s.id === "primary-replica-exists").command).toContain("litestream.env");
    expect(plan.steps.find((s) => s.id === "primary-replicate").command).toContain("restart litestream.service");
    expect(plan.steps.find((s) => s.id === "standby-start").command).toContain("restart ferryx-relay.service ferryx-standby-restore.timer");

    const demote = demotePlan(validateConfig(cfg), "primary");
    expect(demote.steps.find((s) => s.id === "start-restore").command).toContain("enable ferryx-relay.service");
    expect(demote.steps.find((s) => s.id === "start-restore").command).toContain("restart ferryx-relay.service ferryx-standby-restore.timer");
    expect(demote.steps.find((s) => s.id === "demote-litestream-config").content).toContain("path: account-store/gen-3");
  });

  test("replicaPathForGeneration and recordPromotedGeneration advance replica path atomically", () => {
    expect(replicaPathForGeneration("account-store", 1)).toBe("account-store");
    expect(replicaPathForGeneration("account-store/", 2)).toBe("account-store/gen-2");
    expect(replicaPathForGeneration("account-store", 5)).toBe("account-store/gen-5");

    const dir = mkdtempSync(join(tmpdir(), "fx-failover-gen-"));
    try {
      const cfgPath = join(dir, "config.json");
      writeFileSync(cfgPath, `${JSON.stringify(baseConfig(), null, 2)}\n`);
      recordPromotedGeneration(cfgPath, 2);
      const updated = loadConfig(cfgPath);
      expect(updated.litestream.generation).toBe(2);
      expect(promoteStandbyPlan(updated).nextReplicaPath).toBe("account-store/gen-3");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("fence safety and CLI flags", () => {
  test("a failed DNS preflight stops promotion before verify-standby-role or fence-primary", async () => {
    const config = validateConfig(baseConfig());
    const plan = promoteStandbyPlan(config);
    const ran = [];
    await expect(
      applyPlan(plan, config, {
        preflightDns: async () => {
          throw new Error("DNS_RECORD_SET_INVALID: CNAME present");
        },
        execute: async (step) => {
          ran.push(step.id);
          return { code: 0, out: "" };
        },
      }),
    ).rejects.toThrow("DNS_RECORD_SET_INVALID");
    expect(ran).toEqual([]);
  });

  test.each([
    ["never connected", UNREACHABLE.err, 255, "unreachable"],
    ["no route on every address", "debug1: connect to address 192.0.2.1 port 22: No route to host\nssh: connect to host p port 22: No route to host", 255, "unreachable"],
    ["refused by a running host", "ssh: connect to host p port 22: Connection refused", 255, "unproven"],
    ["refused on one of two addresses", "debug1: connect to address 192.0.2.1 port 22: Connection refused\nssh: connect to host p port 22: Network is unreachable", 255, "unproven"],
    ["authentication", "root@p: Permission denied (publickey).", 255, "unproven"],
    ["host key", "Host key verification failed.", 255, "unproven"],
    ["dropped after connecting", "debug1: Connection established.\nConnection closed by 192.0.2.1 port 22", 255, "unproven"],
    ["banner timeout", "debug1: Connection established.\nConnection timed out during banner exchange", 255, "unproven"],
    ["unknown name", "ssh: Could not resolve hostname p: nodename nor servname provided", 255, "unproven"],
    ["jump host", "debug1: Executing proxy command: exec ssh -W p:22 j\nssh: connect to host j port 22: Operation timed out", 255, "unproven"],
    ["remote command exits 255", "", 255, "unproven"],
    ["shell without the token", "", 0, "unproven"],
  ])("probe: %s", (_name, err, code, answer) => {
    expect(classifyProbe({ code, out: "", err })).toBe(answer);
  });

  test("only a host that ssh never reached accepts --confirm-power-off", async () => {
    expect(classifyProbe(REACHABLE)).toBe("reachable");
    const beforeStop = ["verify-standby-role", "verify-tls-cache", "verify-standby-dirs", "standby-litestream-config", "probe-primary"];

    const unconfirmed = await promote({ probe: UNREACHABLE });
    expect(unconfirmed.error).toContain("FENCE_FAILED");
    expect(unconfirmed.error).toContain(CONFIRM_POWER_OFF);
    expect(unconfirmed.ran).toEqual(beforeStop);

    const refusedLogin = await promote({ probe: { code: 255, out: "", err: "Permission denied (publickey)." }, confirmPowerOff: true });
    expect(refusedLogin.error).toContain("PRIMARY_NOT_PROVEN_OFF");
    expect(refusedLogin.ran).toEqual(beforeStop);

    // The verifier's case: ssh answers, the relay cannot be stopped, and the flag is given.
    const stuck = await promote({ fail: ["fence-primary"], confirmPowerOff: true });
    expect(stuck.error).toContain("FENCE_FAILED");
    expect(stuck.ran.at(-1)).toBe("fence-primary");

    const confirmed = await promote({ probe: UNREACHABLE, confirmPowerOff: true });
    expect(confirmed.error).toBeNull();
    expect(confirmed.ran).not.toContain("fence-primary");
    expect(confirmed.ran.indexOf("replica-age")).toBeLessThan(confirmed.ran.indexOf("remove-marker"));
    expect(confirmed.ran.slice(-3)).toEqual(["promoted-health", "update-dns", "enable-promoted"]);
  });

  test("an unreachable primary's replica older than 60 s needs its own acceptance", async () => {
    const old = await promote({ probe: UNREACHABLE, confirmPowerOff: true, age: 61 });
    expect(old.error).toContain("REPLICA_TOO_OLD: the newest replicated write is from 2026-12-23T01:02:03Z (61 s ago). Compare that time with when the outage began");
    expect(old.error).toContain(`${CONFIRM_POWER_OFF} ${ACCEPT_STALE_REPLICA} --config`);
    expect(old.ran.at(-1)).toBe("replica-age");
    expect((await promote({ probe: UNREACHABLE, confirmPowerOff: true, age: 60 })).error).toBeNull();
    expect((await promote({ probe: UNREACHABLE, confirmPowerOff: true, age: 61, acceptStaleReplica: true })).error).toBeNull();
    const unknown = await promote({ probe: UNREACHABLE, confirmPowerOff: true, acceptStaleReplica: true, age: "?" });
    expect(unknown.error).toContain("REPLICA_AGE_UNKNOWN");
  });

  test("a planned promotion proves the last write before the marker goes, and says how to resume", async () => {
    const planned = await promote();
    expect(planned.error).toBeNull();
    expect(planned.ran.indexOf("fence-primary")).toBeLessThan(planned.ran.indexOf("prove-last-write"));
    expect(planned.ran.indexOf("prove-last-write")).toBeLessThan(planned.ran.indexOf("remove-marker"));
    expect(planned.ran).not.toContain("replica-age");

    for (const id of ["prove-last-write", "final-machine-keys", "final-restore"]) {
      const { ran, error } = await promote({ fail: [id] });
      expect(ran.at(-1)).toBe(id);
      expect(error).toContain("resume-primary");
    }
    // Before the fence nothing is stopped, so there is nothing to resume.
    for (const id of ["verify-replication", "sync-machine-keys"]) {
      const { ran, error } = await promote({ fail: [id] });
      expect(ran.at(-1)).toBe(id);
      expect(error).not.toContain("resume-primary");
    }
  });

  test("a promotion copies the machine keys of a primary that has any, before and after the fence", () => {
    const config = validateConfig(baseConfig());
    const copy = commandOf(deployStandbyPlan(config, { newRelay: true }), "copy-relay-keys");
    const plan = promoteStandbyPlan(config);
    for (const id of ["sync-machine-keys", "final-machine-keys"]) expect(commandOf(plan, id)).toEndWith(copy);
  });

  test("a stopped promotion names the exact commands that continue it", async () => {
    const line = (args) => `bun scripts/relay-failover.mjs ${args} --config '/tmp/my relay.json' --apply`;
    const stop = async (id, options = {}) =>
      (await promote({ configPath: "/tmp/my relay.json", persistGeneration: () => {}, fail: [id], ...options })).error;
    const lost = line(`resume-primary ${CONFIRM_STANDBY_OFF}`);
    const marker = "ssh root@standby.example.net 'sudo -u ferryx touch /var/lib/ferryx/account-data/standby.readonly'";
    for (const id of ["stop-relay", "final-restore"]) {
      const error = await stop(id);
      for (const command of [line("promote-standby"), line("resume-primary"), lost]) expect(error).toContain(command);
      expect(error).not.toContain(marker);
    }
    for (const id of ["remove-marker", "promoted-litestream-config"]) {
      const error = await stop(id);
      for (const command of [marker, line("promote-standby"), line("resume-primary"), lost]) expect(error).toContain(command);
    }
    for (const id of ["start-replication", "promoted-health"]) {
      const error = await stop(id);
      for (const command of ["restart litestream.service ferryx-relay.service'", line("dns standby"), lost]) expect(error).toContain(command);
      expect(error).not.toContain(line("promote-standby"));
      expect(error).not.toContain(line("resume-primary"));
    }
    // The units start at boot only after enable-promoted, so a restarted host needs them started.
    const noDns = { fail: [], executeApi: async () => Promise.reject(new Error("CLOUDFLARE_UNAVAILABLE: no answer")) };
    for (const error of [await stop("enable-promoted"), await stop("update-dns", noDns)]) {
      expect(error).toContain("start its units first");
      const start = error.indexOf("restart litestream.service ferryx-relay.service'");
      expect(start).toBeGreaterThan(-1);
      expect(start).toBeLessThan(error.indexOf(line("dns standby")));
    }
    const poweredOff = await stop("final-restore", { probe: UNREACHABLE, confirmPowerOff: true });
    expect(poweredOff).toContain(line(`promote-standby ${CONFIRM_POWER_OFF}`));
    expect(poweredOff).toContain(`to put the old primary back into service, start the old primary, then run: ${line("resume-primary")}`);
  });

  test("resume-primary replaces a lost standby's answers with proof that it is off", async () => {
    const silent = { ...UNREACHABLE, err: UNREACHABLE.err.replace("primary", "standby") };
    const unconfirmed = await resume({ probe: silent });
    expect(unconfirmed.error).toContain("STANDBY_UNREACHABLE");
    expect(unconfirmed.error).toContain(`resume-primary ${CONFIRM_STANDBY_OFF} --config`);
    for (const err of ["Permission denied (publickey).", "Host key verification failed.", "ssh: connect to host s port 22: Connection refused", "debug1: Connection established.\nConnection closed by 192.0.2.1 port 22"]) {
      const unproven = await resume({ probe: { code: 255, out: "", err }, confirmStandbyOff: true });
      expect(unproven.error).toContain("STANDBY_NOT_PROVEN_OFF");
      expect(unproven.ran).toEqual(["probe-standby"]);
    }

    const generations = [];
    const lost = { probe: silent, confirmStandbyOff: true, configPath: "/tmp/f.json" };
    const persistGeneration = (_path, generation) => generations.push(generation);
    const resumed = await resume({ ...lost, persistGeneration });
    expect(resumed.error).toBeNull();
    expect(resumed.ran).toEqual(["probe-standby", "verify-standby-silent", "verify-primary-replica", "raise-lease-epoch", "resumed-litestream-config", "resume-primary", "resumed-health"]);
    // Generation 2 may have reached the standby before it was recorded here.
    expect(generations).toEqual([3]);
    const config = validateConfig(baseConfig());
    expect(resumePrimaryPlan(config).steps.find((step) => step.id === "resumed-litestream-config").content).toContain("path: account-store/gen-3\n");

    for (const content of [baseConfig().standby.ip, "203.0.113.9"]) {
      const moved = await resume({ ...lost, persistGeneration, readDns: async () => ({ content }) });
      expect(moved.error).toContain("DNS_NOT_AT_PRIMARY");
      expect(moved.error).toContain("The standby was lost after DNS moved");
      // Moving DNS by hand and rerunning would drop the standby's writes, so no command is offered.
      expect(moved.error).not.toContain("resume-primary");
      expect(moved.ran).toEqual(["probe-standby", "verify-standby-silent"]);
    }
    expect(generations).toEqual([3]);

    const outage = await resume({ ...lost, persistGeneration, readDns: async () => Promise.reject(new Error("CLOUDFLARE_UNAVAILABLE: no answer")) });
    expect(outage.error).toContain("CLOUDFLARE_UNAVAILABLE");
    expect(outage.error).toContain(`rerun: bun scripts/relay-failover.mjs resume-primary ${CONFIRM_STANDBY_OFF} --config /tmp/f.json --apply`);
    expect(outage.ran).toEqual(["probe-standby", "verify-standby-silent"]);
    expect(generations).toEqual([3]);

    // A standby that answers is asked, whatever the flag says.
    const promoted = await resume({ confirmStandbyOff: true, fail: ["verify-standby-not-promoted"] });
    expect(promoted.ran).toEqual(["probe-standby", "verify-standby-not-promoted"]);
    expect(promoted.error).toContain("demote standby --config");
  });

  test("a promoted host starts nothing at boot before DNS points at it", () => {
    const steps = promoteStandbyPlan(validateConfig(baseConfig())).steps;
    const at = (id) => steps.findIndex((step) => step.id === id);
    expect(commandOf({ steps }, "stop-relay")).toContain("disable --now ferryx-relay.service");
    expect(at("stop-relay")).toBeLessThan(at("remove-marker"));
    const enabling = steps.filter((step) => /systemctl enable/.test(step.command ?? "")).map((step) => step.id);
    expect(enabling).toEqual(["enable-promoted"]);
    expect(at("enable-promoted")).toBeGreaterThan(at("update-dns"));
    expect(dnsPlan(validateConfig(baseConfig()), "standby").steps.at(-1).id).toBe("enable-promoted");
  });

  test("the fence refuses while a unit or the relay port is still alive", () => {
    const host = fakeHost("fx-fence-");
    try {
      const command = commandOf(promoteStandbyPlan(validateConfig(baseConfig())), "fence-primary");
      expect(host.run(command).status).toBe(0);
      host.active("litestream.service");
      expect(host.run(command).stderr).toContain("litestream.service is still active");
      host.active();
      host.health("primary");
      expect(host.run(command).stderr).toContain("still answers on the relay port");
      host.health(null);
      host.stub("systemctl", 'case "$1" in show) exit 1 ;; esac');
      expect(host.run(command).stderr).toContain("SYSTEMD_FAILED");

      const silent = commandOf(promoteStandbyPlan(validateConfig(baseConfig())), "verify-primary-silent");
      host.stub("curl", "printf 0.000000; exit 28");
      expect(host.run(silent).status).toBe(0);
      // Connected, then hung: the host is up.
      host.stub("curl", "printf 0.012345; exit 28");
      expect(host.run(silent).stderr).toContain("PRIMARY_NOT_PROVEN_OFF");
      const standbySilent = commandOf(resumePrimaryPlan(validateConfig(baseConfig())), "verify-standby-silent");
      expect(standbySilent).toContain("198.51.100.20");
      expect(host.run(standbySilent).stderr).toContain("STANDBY_NOT_PROVEN_OFF");
      host.stub("curl", "printf 0.000000; exit 7");
      expect(host.run(standbySilent).status).toBe(0);
    } finally {
      host.remove();
    }
  });

  test("ferryx-replica-compare.sh tells a missing last write from an equal copy and from an unreadable one", () => {
    const host = fakeHost("fx-replica-compare-");
    try {
      const db = host.path("account-store.sqlite3");
      const store = new Database(db, { create: true });
      store.exec("PRAGMA journal_mode = WAL; CREATE TABLE users (email TEXT); INSERT INTO users VALUES ('a')");
      copyFileSync(db, host.path("replica.sqlite3"));
      copyFileSync(`${db}-wal`, host.path("replica.sqlite3-wal"));
      const compare = (exit = 0) => {
        host.stub(
          "litestream",
          `while [ "$1" != -o ]; do shift; done; [ ${exit} -eq 0 ] || exit ${exit}; cp '${host.path("replica.sqlite3")}' "$2"; cp '${host.path("replica.sqlite3-wal")}' "$2-wal"`,
        );
        return spawnSync("bash", [join(SCRIPTS, "relay", "ferryx-replica-compare.sh"), db], { env: host.env, encoding: "utf8" });
      };
      expect(compare().status).toBe(0);
      expect(compare(1).status).toBe(3);
      const wal = readFileSync(`${db}-wal`);
      store.exec("INSERT INTO users VALUES ('b')");
      const behind = compare();
      expect(behind.status).toBe(1);
      expect(behind.stderr).toContain("REPLICA_DIFFERS");
      expect(readFileSync(`${db}-wal`).length).toBeGreaterThan(wal.length);
      store.close();
      writeFileSync(db, "not a database");
      expect(compare().status).toBe(3);
    } finally {
      host.remove();
    }
  });

  test("the new replica generation is recorded before the promoted host starts replicating", async () => {
    const config = validateConfig(baseConfig());
    let persisted = null;
    await expect(
      applyPlan(promoteStandbyPlan(config), config, {
        configPath: "/tmp/ignored.json",
        persistGeneration: (_path, generation) => {
          persisted = generation;
        },
        execute: async (step) => {
          if (step.id === "start-replication") throw new Error("unit failed");
          return REACHABLE;
        },
      }),
    ).rejects.toThrow("unit failed");
    expect(persisted).toBe(2);
  });

  test("each flag is refused where it means nothing", () => {
    const cli = (...args) => spawnSync(process.execPath, [join(SCRIPTS, "relay-failover.mjs"), ...args, "--config", CONFIG], { encoding: "utf8" });
    for (const args of [["promote-standby", ACCEPT_STALE_REPLICA], ["promote-standby", CONFIRM_STANDBY_OFF], ["resume-primary", CONFIRM_POWER_OFF], ["promote-standby", NEW_RELAY], ["demote", "primary", "--relay-bin", "x"], ["promote-standby", "standby"]]) {
      const result = cli(...args);
      expect(result.status).toBe(2);
      expect(result.stderr).toContain("USAGE");
    }
  });

  test("--confirm-power-off is refused outside promote-standby", () => {
    const result = spawnSync(
      process.execPath,
      [join(SCRIPTS, "relay-failover.mjs"), "deploy-standby", CONFIRM_POWER_OFF, "--config", CONFIG],
      { encoding: "utf8" },
    );
    expect(result.status).toBe(2);
    expect(result.stderr).toContain(CONFIRM_POWER_OFF);
  });

  test("the CLI refuses unknown flags and missing --config", () => {
    const missingCfg = spawnSync(process.execPath, [join(SCRIPTS, "relay-failover.mjs"), "deploy-standby"], {
      encoding: "utf8",
    });
    expect(missingCfg.status).toBe(2);
    expect(missingCfg.stderr).toContain("--config");

    const badFlag = spawnSync(
      process.execPath,
      [join(SCRIPTS, "relay-failover.mjs"), "promote-standby", "--force-unfenced", "--config", CONFIG],
      { encoding: "utf8" },
    );
    expect(badFlag.status).toBe(2);
    expect(badFlag.stderr).toContain("USAGE");
  });
});

describe("guards on the hosts", () => {
  test("deploy-standby refuses a target that is or was the primary, whatever the flags", () => {
    const host = fakeHost("ferryx-deploy-target-");
    try {
      const config = validateConfig(configOn(host, "standby"));
      const plan = deployStandbyPlan(config, { relayBin: "/x", newRelay: true });
      const firstChange = plan.steps.findIndex((step) => step.kind === "file" || step.id.includes("install"));
      for (const id of ["verify-primary-role", "verify-standby-target", "verify-standby-dirs", "verify-primary-paths", "verify-binary"]) {
        expect(plan.steps.findIndex((step) => step.id === id)).toBeWithin(0, firstChange);
      }
      const check = () => host.run(commandOf(plan, "verify-standby-target"));
      const marker = host.path("data", "standby.readonly");
      const db = host.path("data", "account-store.sqlite3");

      expect(check().status).toBe(0);
      writeFileSync(db, "accounts");
      expect(check().stderr).toContain("TARGET_IS_PRIMARY: the target has an account database without standby.readonly");
      writeFileSync(marker, "");
      expect(check().status).toBe(0);
      host.health("primary");
      expect(check().stderr).toContain("TARGET_IS_PRIMARY: the target answers role=primary");
      host.health("standby");
      host.active("litestream.service");
      expect(check().stderr).toContain("TARGET_IS_PRIMARY: the target replicates");
      rmSync(marker);
      rmSync(db);
      host.active("ferryx-relay.service");
      expect(check().stderr).toContain("TARGET_IS_PRIMARY: the target runs a relay");
      host.stub("sudo", "exit 1");
      expect(check().stderr).toContain("SUDO_FAILED");
    } finally {
      host.remove();
    }
  });

  test("deploy, demote and dns need the live primary of the current replica generation", () => {
    const host = fakeHost("ferryx-live-primary-");
    try {
      const raw = configOn(host, "primary");
      const config = validateConfig(raw);
      const commands = [
        commandOf(deployStandbyPlan(config), "verify-primary-role"),
        commandOf(demotePlan(config, "standby"), "verify-other-primary"),
        commandOf(dnsPlan(config, "primary"), "verify-dns-target"),
      ];
      const yml = deployStandbyPlan(config).steps.find((step) => step.id === "primary-litestream-config").content;
      const statuses = () => commands.map((command) => host.run(command).status);
      host.health("primary");
      expect(statuses()).toEqual([0, 0, 0]);
      writeFileSync(host.path("etc", "litestream.yml"), yml);
      expect(statuses()).toEqual([0, 0, 0]);
      writeFileSync(host.path("etc", "litestream.yml"), yml.replace("path: account-store\n", "path: account-store/gen-2\n"));
      expect(statuses()).toEqual([1, 1, 1]);
      writeFileSync(host.path("etc", "litestream.yml"), yml);
      host.health("standby");
      expect(statuses()).toEqual([1, 1, 1]);
      host.health("primary");
      writeFileSync(host.path("data", "standby.readonly"), "");
      expect(statuses()).toEqual([1, 1, 1]);
    } finally {
      host.remove();
    }
  });

  test("resume-primary refuses once the standby has been promoted", () => {
    const host = fakeHost("ferryx-resume-");
    try {
      const standby = validateConfig(configOn(host, "standby"));
      const marker = host.path("data", "standby.readonly");
      const check = () => host.run(commandOf(resumePrimaryPlan(standby), "verify-standby-not-promoted"));
      expect(check().stderr).toContain("STANDBY_PROMOTED");
      writeFileSync(marker, "");
      expect(check().status).toBe(0);
      host.active("litestream.service");
      expect(check().stderr).toContain("STANDBY_PROMOTED");
      host.active("ferryx-relay.service");
      host.health("primary");
      expect(check().stderr).toContain("STANDBY_PROMOTED");

      // The marker put back by hand does not hide that the replica generation moved on.
      rmSync(marker);
      const primary = configOn(host, "primary");
      const yml = resumePrimaryPlan(validateConfig(primary)).steps.find((step) => step.id === "standby-litestream-config").content;
      writeFileSync(host.path("etc", "litestream.yml"), yml.replace("/var/lib/ferryx/account-data", primary.primary.dataDir));
      const own = (config) => host.run(commandOf(resumePrimaryPlan(validateConfig(config)), "verify-primary-not-replaced"));
      expect(own(primary).status).toBe(0);
      primary.litestream.generation = 2;
      expect(own(primary).stderr).toContain("STANDBY_PROMOTED");

      // Without the standby, an advanced generation is fine; a foreign or newer replica is not.
      const alone = (config) => host.run(commandOf(resumePrimaryPlan(validateConfig(config)), "verify-primary-replica"));
      expect(alone(primary).status).toBe(0);
      primary.litestream.generation = 1;
      expect(alone(primary).status).toBe(0);
      const own1 = readFileSync(host.path("etc", "litestream.yml"), "utf8");
      const withPath = (path) => writeFileSync(host.path("etc", "litestream.yml"), own1.replace("path: account-store\n", `path: ${path}\n`));
      withPath("account-store/gen-2");
      expect(alone(primary).stderr).toContain("CONFIG_OUTDATED");
      withPath("other-store");
      expect(alone(primary).stderr).toContain("REPLICA_MISMATCH");
      writeFileSync(host.path("etc", "litestream.yml"), own1.replace("bucket: ", "bucket: x"));
      expect(alone(primary).stderr).toContain("REPLICA_MISMATCH");
      writeFileSync(host.path("etc", "litestream.yml"), own1);
      writeFileSync(host.path("data", "standby.readonly"), "");
      expect(alone(primary).stderr).toContain("PRIMARY_IS_STANDBY");
    } finally {
      host.remove();
    }
  });

  test("a wrong path on the primary stops the deployment; --new-relay excuses only the key registry", () => {
    const host = fakeHost("ferryx-primary-paths-");
    try {
      const config = validateConfig(configOn(host, "primary"));
      const check = (options) => host.run(commandOf(deployStandbyPlan(config, options), "verify-primary-paths"));
      for (const name of ["relay", "tls"]) mkdirSync(host.path(name));
      const files = ["data/account-store.sqlite3", "data/account-signing-key.json", "tls/cached_cert", "relay/machine_keys.json"];
      for (const file of files) writeFileSync(host.path(file), "x");
      expect(check().status).toBe(0);
      for (const file of files.slice(0, 3)) {
        renameSync(host.path(file), host.path("aside"));
        expect(check({ newRelay: true }).stderr).toContain("PRIMARY_PATH_WRONG");
        renameSync(host.path("aside"), host.path(file));
      }
      rmSync(host.path("relay/machine_keys.json"));
      const missing = check();
      expect(missing.status).toBe(1);
      expect(missing.stderr).toContain("MACHINE_KEYS_MISSING");
      expect(missing.stderr).toContain(NEW_RELAY);
      expect(check({ newRelay: true }).status).toBe(0);
      expect(host.run(commandOf(deployStandbyPlan(config, { newRelay: true }), "copy-relay-keys")).status).toBe(0);
    } finally {
      host.remove();
    }
  });

  test("symbolic links cannot lead a replaced directory to other data", () => {
    const host = fakeHost("ferryx-replaced-dirs-");
    try {
      const raw = configOn(host, "standby");
      const check = () => host.run(commandOf(promoteStandbyPlan(validateConfig(raw)), "verify-standby-dirs"));
      expect(check().status).toBe(0);
      mkdirSync(host.path("tls"));
      expect(check().status).toBe(0);
      rmSync(host.path("tls"), { recursive: true });
      symlinkSync(host.path("data"), host.path("tls"));
      expect(check().stderr).toContain("is a symbolic link");
      rmSync(host.path("tls"));
      symlinkSync(host.dir, host.path("alias"));
      raw.standby.tlsCacheDir = host.path("alias", "tls");
      expect(check().stderr).toContain("is a symbolic link");
      raw.standby.tlsCacheDir = host.path("tls");
      rmSync(host.path("data"), { recursive: true });
      mkdirSync(host.path("tls", "accounts"), { recursive: true });
      symlinkSync(host.path("tls", "accounts"), host.path("data"));
      expect(check().stderr).toContain("leads into");
    } finally {
      host.remove();
    }
  });

  test("only a Linux binary for the standby's architecture that starts there is installed", () => {
    const host = fakeHost("ferryx-binary-");
    try {
      const binary = host.path("relay-bin");
      const plan = deployStandbyPlan(validateConfig(configOn(host, "standby")), { relayBin: binary });
      expect(plan.steps.some((step) => step.id === "build-relay")).toBe(false);
      expect(commandOf(plan, "copy-binary")).toContain(`scp '${binary}'`);
      expect(commandOf(deployStandbyPlan(validateConfig(baseConfig())), "verify-binary")).toContain("crates/ferryx-relay/target/release/ferryx-relay");
      const elf = (abi, machine) => Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1, abi, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, machine, 0, 1, 0, 0, 0]);
      const check = (bytes, uname) => {
        writeFileSync(binary, bytes);
        host.stub("uname", `echo '${uname}'`);
        return spawnSync("bash", ["-c", commandOf(plan, "verify-binary")], { env: host.env, encoding: "utf8" });
      };
      expect(check(elf(0, 0x3e), "Linux x86_64").status).toBe(0);
      expect(check(elf(3, 0xb7), "Linux aarch64").status).toBe(0);
      expect(check(elf(0, 0xb7), "Linux x86_64").stderr).toContain("BINARY_MISMATCH");
      expect(check(elf(9, 0x3e), "Linux x86_64").stderr).toContain("not a 64-bit Linux executable");
      const machO = Buffer.from("cffaedfe0c00000100000000020000001000000000000000", "hex");
      expect(check(machO, "Linux aarch64").stderr).toContain("not a 64-bit Linux executable");

      const install = commandOf(plan, "install-binary").replaceAll("/tmp/ferryx-relay", binary);
      writeFileSync(binary, "#!/bin/sh\necho 'GLIBC_2.99 not found' >&2\nexit 1\n");
      writeFileSync(host.path("ferryx-relay"), "current");
      expect(host.run(install).stderr).toContain("BINARY_MISMATCH");
      expect(readFileSync(host.path("ferryx-relay"), "utf8")).toBe("current");
      expect(existsSync(host.path("ferryx-relay.new"))).toBe(false);
      writeFileSync(binary, '#!/bin/sh\necho "ferryx-relay: $1: unrecognized argument: $2" >&2\nexit 2\n');
      expect(host.run(install).status).toBe(0);
      expect(readFileSync(host.path("ferryx-relay"), "utf8")).toContain("unrecognized argument");
    } finally {
      host.remove();
    }
  });
});

describe("config validation", () => {
  test("replaced directories hold nothing else", () => {
    const attempt = (field, value) => {
      const config = baseConfig();
      config.standby[field] = value;
      return () => validateConfig(config);
    };
    const never = ["/etc", "/etc/ferryx", "/usr", "/usr/sbin", "/usr/share/ferryx", "/home", "/home/ferryx", "/root", "/var", "/var/lib", "/var/lib/dpkg", "/opt", "/run/ferryx"];
    const overlapping = ["/var/lib/ferryx", "/var/lib/ferryx/account-data", "/var/lib/ferryx/account-data/x", "/var/lib/ferryx/relay", TLS_STAGED_DIR, `${TLS_STAGED_DIR}/x`];
    const unresolved = ["/var/lib/ferryx/tls/../account-data", "/var/lib/ferryx/./x", "/var/lib/ferryx/x/", "/var/lib//ferryx/x"];
    for (const value of [...never, ...overlapping, ...unresolved]) expect(attempt("tlsCacheDir", value)).toThrow("standby.tlsCacheDir");
    expect(attempt("tlsCacheDir", "/srv/ferryx-relay/replaced")).not.toThrow();
    expect(attempt("tlsCacheDir", "/var/lib/ferryx/relay")).toThrow("must not contain standby.relayDataDir");
    // Deployment sets the owner and mode of these two.
    for (const field of ["dataDir", "relayDataDir"]) expect(attempt(field, "/var/lib")).toThrow("system or home directory");
  });

  test("a missing standby host or IP leaves the plan printable but blocked", () => {
    const config = baseConfig();
    config.standby.ssh = null;
    config.standby.ip = null;
    const plan = deployStandbyPlan(validateConfig(config));
    expect(plan.blockedOn).toContain("STANDBY_HOST_MISSING");
    expect(plan.steps.every((step) => typeof step.id === "string")).toBe(true);

    const missingIpOnly = baseConfig();
    missingIpOnly.standby.ip = null;
    expect(deployStandbyPlan(validateConfig(missingIpOnly)).blockedOn).toContain("STANDBY_HOST_MISSING");
    expect(dnsPlan(validateConfig(missingIpOnly), "standby").blockedOn).toContain("STANDBY_HOST_MISSING");
  });

  test("the retired relay hostname is rejected anywhere in the config", () => {
    const config = baseConfig();
    config.standby.directHostname = "relay.checka.cc";
    expect(() => validateConfig(config)).toThrow(FailoverConfigError);
  });

  test("tunnel and load-balancer modes are refused; only dns mode is accepted", () => {
    for (const mode of ["tunnel", "load-balancer"]) {
      const config = baseConfig();
      config.cloudflare.mode = mode;
      expect(() => validateConfig(config)).toThrow("CLOUDFLARE_MODE_UNSUPPORTED");
    }
    const plan = dnsPlan(validateConfig(baseConfig()), "standby");
    expect(plan.mode).toBe("dns");
    expect(plan.steps.find((step) => step.id === "update-dns").body.proxied).toBe(false);
    expect(plan.steps.find((step) => step.id === "update-dns").body.ttl).toBe(60);
  });

  test("rejects invalid paths, ssh targets, versions, regions, TTLs, and unpinned litestream versions", () => {
    const sameRegion = baseConfig();
    sameRegion.litestream.provider = sameRegion.primary.provider;
    sameRegion.litestream.region = sameRegion.primary.region;
    expect(() => validateConfig(sameRegion)).toThrow("different provider or region");

    const shortRetention = baseConfig();
    shortRetention.litestream.retention = "24h";
    expect(() => validateConfig(shortRetention)).toThrow("168h");

    const legacyOrigin = baseConfig();
    legacyOrigin.primary.originAddress = "1.2.3.4";
    expect(() => validateConfig(legacyOrigin)).toThrow("originAddress is obsolete");

    const secretToken = baseConfig();
    secretToken.cloudflare.apiToken = "cf-secret-should-fail";
    expect(() => validateConfig(secretToken)).toThrow("SECRET_IN_CONFIG");

    const badIp = baseConfig();
    badIp.primary.ip = "not-an-ip";
    expect(() => validateConfig(badIp)).toThrow("IPv4");

    const missingRegion = baseConfig();
    delete missingRegion.primary.region;
    expect(() => validateConfig(missingRegion)).toThrow("primary.region");

    const badTtl = baseConfig();
    badTtl.cloudflare.ttl = 120;
    expect(() => validateConfig(badTtl)).toThrow("ttl must be 60");

    const badSsh = baseConfig();
    badSsh.primary.ssh = "-oProxyCommand=evil";
    expect(() => validateConfig(badSsh)).toThrow("primary.ssh");

    const badSshHost = baseConfig();
    badSshHost.primary.ssh = "root@-evil";
    expect(() => validateConfig(badSshHost)).toThrow("primary.ssh");

    const badPath = baseConfig();
    badPath.primary.dataDir = "/var/lib/ferryx bad";
    expect(() => validateConfig(badPath)).toThrow("primary.dataDir");

    const traversalPath = baseConfig();
    traversalPath.primary.dataDir = "/var/lib/../etc";
    expect(() => validateConfig(traversalPath)).toThrow("primary.dataDir");

    for (const path of ["/", "/var/lib/%h", "/var/lib/ferryx/"]) {
      const oddPath = baseConfig();
      oddPath.standby.tlsCacheDir = path;
      expect(() => validateConfig(oddPath)).toThrow("standby.tlsCacheDir");
    }
    const tlsOverData = baseConfig();
    tlsOverData.standby.tlsCacheDir = "/var/lib/ferryx";
    expect(() => validateConfig(tlsOverData)).toThrow("must not contain standby.dataDir");

    const sharedName = baseConfig();
    sharedName.standby.directHostname = sharedName.publicHostname;
    expect(() => validateConfig(sharedName)).toThrow("must differ from publicHostname");

    for (const field of ["ssh", "ip"]) {
      const sameHost = baseConfig();
      sameHost.standby[field] = sameHost.primary[field];
      expect(() => validateConfig(sameHost)).toThrow("must be different hosts");
    }

    const badLsPath = baseConfig();
    badLsPath.litestream.path = "../escape";
    expect(() => validateConfig(badLsPath)).toThrow("litestream.path");

    const yamlBucket = baseConfig();
    yamlBucket.litestream.bucket = "bucket:evil";
    expect(() => validateConfig(yamlBucket)).toThrow("litestream.bucket");

    const badVersion = baseConfig();
    badVersion.litestream.version = "0.3.13;id";
    expect(() => validateConfig(badVersion)).toThrow("litestream.version");

    const unpinned = baseConfig();
    unpinned.litestream.version = "9.9.9";
    expect(() => deployStandbyPlan(validateConfig(unpinned))).toThrow("not pinned");
  });

  test("loadConfig wraps malformed JSON as FailoverConfigError", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-failover-badjson-"));
    try {
      const p = join(dir, "bad.json");
      writeFileSync(p, "{not-valid-json");
      expect(() => loadConfig(p)).toThrow(FailoverConfigError);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("Cloudflare token loading and DNS API execution", () => {
  test("inspectDnsRecords requires exactly one A record and no AAAA or CNAME", () => {
    expect(() => inspectDnsRecords([], "relay.ferryx.dev")).toThrow("DNS_RECORD_SET_INVALID");
    expect(() =>
      inspectDnsRecords(
        [
          { id: "1", type: "A", name: "relay.ferryx.dev", content: "1.1.1.1" },
          { id: "2", type: "A", name: "relay.ferryx.dev", content: "2.2.2.2" },
        ],
        "relay.ferryx.dev",
      ),
    ).toThrow("DNS_RECORD_SET_INVALID");
    expect(() =>
      inspectDnsRecords([{ id: "1", type: "CNAME", name: "relay.ferryx.dev", content: "x.example" }], "relay.ferryx.dev"),
    ).toThrow("DNS_RECORD_SET_INVALID");
    expect(
      inspectDnsRecords(
        [{ id: "1", type: "A", name: "RELAY.FERRYX.DEV", content: "1.1.1.1" }],
        "relay.ferryx.dev",
      ).id,
    ).toBe("1");
  });

  test("reads token from env or file and never leaks it in plans or errors", async () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-failover-cf-"));
    const tokenValue = "super-secret-cf-token-xyz";
    const tokenPath = join(dir, "cf-token");
    writeFileSync(tokenPath, `${tokenValue}\n`, { mode: 0o600 });

    const config = validateConfig({
      ...baseConfig(),
      cloudflare: { mode: "dns", zone: "ferryx.dev", ttl: 60, tokenFile: tokenPath },
    });

    expect(resolveCloudflareToken(config, {})).toBe(tokenValue);
    expect(resolveCloudflareToken(config, { CLOUDFLARE_API_TOKEN: "env-token" })).toBe("env-token");
    expect(JSON.stringify(promoteStandbyPlan(config))).not.toContain(tokenValue);

    const requests = [];
    let failUpdate = false;
    let currentRecords = [
      { id: "rec-123", type: "A", name: "relay.ferryx.dev", content: "198.51.100.10", ttl: 60, proxied: false },
    ];
    const server = Bun.serve({
      port: 0,
      async fetch(req) {
        const url = new URL(req.url);
        const text = await req.text();
        requests.push({
          method: req.method,
          path: url.pathname + url.search,
          auth: req.headers.get("authorization"),
          body: text ? JSON.parse(text) : null,
        });
        if (req.method === "GET") {
          return Response.json({
            success: true,
            result: currentRecords,
          });
        }
        if (failUpdate) {
          return Response.json(
            { success: false, errors: [{ code: 9109, message: `bad token ${tokenValue}` }] },
            { status: 500 },
          );
        }
        const body = JSON.parse(text);
        currentRecords = [{ id: "rec-123", ...body }];
        return Response.json({ success: true, result: { id: "rec-123" } });
      },
    });

    try {
      const env = {
        CLOUDFLARE_API_TOKEN_FILE: tokenPath,
        CLOUDFLARE_ZONE_ID: "zone-abc",
        CLOUDFLARE_API_BASE_URL: `http://127.0.0.1:${server.port}/client/v4`,
      };
      const step = dnsPlan(config, "standby").steps.find((step) => step.id === "update-dns");
      await verifyDnsPreflight(config, { env });
      await applyDnsStep(step, config, { env });
      expect(requests).toHaveLength(4);
      expect(requests[1].method).toBe("GET");
      expect(requests[1].auth).toBe(`Bearer ${tokenValue}`);
      expect(requests[2].method).toBe("PUT");
      expect(requests[2].path).toBe("/client/v4/zones/zone-abc/dns_records/rec-123");
      expect(requests[2].body).toEqual({
        type: "A",
        name: "relay.ferryx.dev",
        content: "198.51.100.20",
        ttl: 60,
        proxied: false,
      });
      expect(requests[3].method).toBe("GET");

      currentRecords = [
        { id: "rec-123", type: "A", name: "relay.ferryx.dev", content: "198.51.100.10", ttl: 60, proxied: false },
        { id: "rec-456", type: "AAAA", name: "relay.ferryx.dev", content: "2001:db8::1", ttl: 60, proxied: false },
      ];
      await expect(verifyDnsPreflight(config, { env })).rejects.toThrow("DNS_RECORD_SET_INVALID");
      await expect(applyDnsStep(step, config, { env })).rejects.toThrow("DNS_RECORD_SET_INVALID");

      currentRecords = [{ id: "rec-123", type: "A", name: "relay.ferryx.dev", content: "198.51.100.10", ttl: 60, proxied: false }];
      failUpdate = true;
      let errMsg = "";
      try {
        await applyDnsStep(step, config, { env });
      } catch (err) {
        errMsg = err.message;
      }
      expect(errMsg).toContain("CLOUDFLARE_UNAVAILABLE");
      expect(errMsg).toContain("HTTP 500");
      expect(errMsg).not.toContain(tokenValue);

      failUpdate = false;
      let postReadCount = 0;
      const origCurrent = currentRecords;
      const badServer = Bun.serve({
        port: 0,
        fetch(req) {
          if (req.method === "GET") {
            postReadCount++;
            return Response.json({ success: true, result: origCurrent });
          }
          return Response.json({ success: true, result: { id: "rec-123" } });
        },
      });
      try {
        await expect(
          applyDnsStep(step, config, {
            env: { ...env, CLOUDFLARE_API_BASE_URL: `http://127.0.0.1:${badServer.port}/client/v4` },
          }),
        ).rejects.toThrow("DNS_VERIFY_FAILED");
        expect(postReadCount).toBe(2);
      } finally {
        badServer.stop(true);
      }

      server.stop(true);
      const unreachable = verifyDnsPreflight(config, { env });
      await expect(unreachable).rejects.toThrow(/CLOUDFLARE_UNAVAILABLE.*Retry when it does.*docs\/relay-failover\.md/);
    } finally {
      server.stop(true);
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
