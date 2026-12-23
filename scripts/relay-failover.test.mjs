import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  CONFIRM_POWER_OFF,
  FailoverConfigError,
  PINNED_LITESTREAM_SHA256,
  TLS_STAGED_DIR,
  applyDnsStep,
  applyPlan,
  backupStatusPlan,
  demotePlan,
  deployStandbyPlan,
  dnsPlan,
  inspectDnsRecords,
  loadConfig,
  promoteStandbyPlan,
  recordPromotedGeneration,
  replicaPathForGeneration,
  resolveCloudflareToken,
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

describe("relay-failover plans and fixtures", () => {
  test.each([
    [["deploy-standby"], "deploy-standby.plan.json"],
    [["promote-standby"], "promote-standby.plan.json"],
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
      "fence-primary",
      "stop-restore-timer",
      "stop-relay",
      "final-restore",
      "remove-marker",
      "bump-lease-epoch",
      "install-tls-cache",
      "promoted-litestream-config",
      "start-replication",
      "promoted-health",
      "update-dns",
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
    const dir = mkdtempSync(join(tmpdir(), "fx-failover-shell-"));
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

      writeFileSync(join(dataDir, "standby.readonly"), "");
      writeFileSync(join(src, "relay.pem"), "CERT-V3-SHOULD-SKIP");
      expect(sync().status).toBe(0);
      expect(readFileSync(join(staged, "relay.pem"), "utf8")).toBe("CERT-V2");
    } finally {
      rmSync(dir, { recursive: true, force: true });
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

      expect(sync().status).toBe(0);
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

  test("backup-status reports the newest replica time and fails when it is old, missing or unreadable", () => {
    const dir = mkdtempSync(join(tmpdir(), "fx-backup-status-"));
    try {
      const litestream = join(dir, "litestream");
      const env = { ...process.env, PATH: `${dir}:${process.env.PATH}` };
      const check = (rows, exit = 0) => {
        writeFileSync(litestream, `#!/bin/sh\ncat <<'EOF'\nname generation lag start end\n${rows.join("\n")}\nEOF\nexit ${exit}\n`);
        chmodSync(litestream, 0o755);
        return spawnSync("bash", [join(SCRIPTS, "relay", "ferryx-backup-status.sh"), "/db"], { env, encoding: "utf8" });
      };
      const at = (secondsAgo) => `${new Date(Date.now() - secondsAgo * 1000).toISOString().slice(0, 19)}Z`;
      const row = (generation, secondsAgo) => `s3 ${generation} 0s ${at(90_000)} ${at(secondsAgo)}`;

      const fresh = check([row("00000000000000aa", 60), row("00000000000000bb", 86_400)]);
      expect(fresh.stderr).toBe("");
      expect(fresh.status).toBe(0);
      expect(Number(fresh.stdout.match(/age_seconds=(\d+)/)[1])).toBeWithin(60, 70);

      const stale = check([row("00000000000000aa", 130)]);
      expect(stale.status).toBe(1);
      expect(stale.stderr).toContain("BACKUP_STALE");
      expect(check([]).stderr).toContain("BACKUP_MISSING");
      expect(check([]).status).toBe(1);
      const failed = check([row("00000000000000aa", 1)], 1);
      expect(failed.status).toBe(1);
      expect(failed.stderr).toContain("BACKUP_CHECK_FAILED");
    } finally {
      rmSync(dir, { recursive: true, force: true });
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
    for (const id of ["copy-ui", "copy-signing-key"]) {
      const command = plan.steps.find((step) => step.id === id).command;
      expect(command).toContain("sudo rsync");
      expect(command).toContain("--rsync-path='sudo rsync'");
      expect(command).toContain("--chown='ferryx:ferryx'");
    }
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

  test("a failed fence stops promotion before any later step or DNS call unless --confirm-power-off is given", async () => {
    const config = validateConfig(baseConfig());
    const plan = promoteStandbyPlan(config);
    expect(plan.steps.find((step) => step.id === "fence-primary").overridableBy).toBe(CONFIRM_POWER_OFF);

    const ran = [];
    let dnsCalled = false;
    let persisted = null;
    await expect(
      applyPlan(plan, config, {
        configPath: "/tmp/ignored.json",
        persistGeneration: (_path, gen) => {
          persisted = gen;
        },
        execute: async (step) => {
          ran.push(step.id);
          return { code: step.id === "fence-primary" ? 255 : 0, out: "" };
        },
        executeApi: async () => {
          dnsCalled = true;
        },
      }),
    ).rejects.toThrow("FENCE_FAILED");
    expect(ran).toEqual(["verify-standby-role", "verify-tls-cache", "fence-primary"]);
    expect(dnsCalled).toBe(false);
    expect(persisted).toBeNull();

    ran.length = 0;
    await applyPlan(plan, config, {
      confirmPowerOff: true,
      configPath: "/tmp/ignored.json",
      persistGeneration: (_path, gen) => {
        persisted = gen;
      },
      execute: async (step) => {
        ran.push(step.id);
        return { code: step.id === "fence-primary" ? 255 : 0, out: "" };
      },
      executeApi: async () => {
        dnsCalled = true;
      },
    });
    expect(ran).toContain("verify-tls-cache");
    expect(ran.indexOf("verify-tls-cache")).toBeLessThan(ran.indexOf("remove-marker"));
    expect(ran.at(-1)).toBe("promoted-health");
    expect(dnsCalled).toBe(true);
    expect(persisted).toBe(2);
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
          return { code: 0, out: "" };
        },
      }),
    ).rejects.toThrow("unit failed");
    expect(persisted).toBe(2);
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

describe("config validation", () => {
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
    expect(plan.steps[0].body.proxied).toBe(false);
    expect(plan.steps[0].body.ttl).toBe(60);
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
      const step = dnsPlan(config, "standby").steps[0];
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
    } finally {
      server.stop(true);
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
