import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  CONFIRM_POWER_OFF,
  FailoverConfigError,
  TLS_STAGED_DIR,
  applyDnsStep,
  applyPlan,
  deployStandbyPlan,
  dnsPlan,
  loadConfig,
  promoteStandbyPlan,
  resolveCloudflareToken,
  validateConfig,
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
  });

  test("systemd unit runs --tls-domain, CAP_NET_BIND_SERVICE, no proxy trust header, and installs standby.conf + root TLS staging", () => {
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

    const tlsCopy = plan.steps.find((step) => step.id === "copy-tls-cache");
    expect(tlsCopy.command).toContain("--chown=root:root");
    expect(tlsCopy.command).toContain(`:${TLS_STAGED_DIR}/`);
  });

  test("D13 promotion order: fence, stop, restore, remove marker, bump epoch, install TLS, start, curl --resolve health, DNS", () => {
    const plan = promoteStandbyPlan(validateConfig(baseConfig()));
    const ids = plan.steps.map((step) => step.id);
    expect(ids).toEqual([
      "fence-primary",
      "stop-restore-timer",
      "stop-relay",
      "final-restore",
      "remove-marker",
      "bump-lease-epoch",
      "install-tls-cache",
      "start-replication",
      "promoted-health",
      "update-dns",
    ]);

    const healthStep = plan.steps.find((step) => step.id === "promoted-health");
    expect(healthStep.command).toContain("curl -sf --resolve 'relay.ferryx.dev:443:127.0.0.1'");
    expect(healthStep.command).toContain("https://relay.ferryx.dev/healthz");

    const tlsInstall = plan.steps.find((step) => step.id === "install-tls-cache");
    expect(tlsInstall.command).toContain(TLS_STAGED_DIR);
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

  test("files reach standby's private directories as root and belong to its service user", () => {
    const plan = deployStandbyPlan(validateConfig(baseConfig()));
    for (const id of ["copy-ui", "copy-signing-key", "copy-relay-keys"]) {
      const command = plan.steps.find((step) => step.id === id).command;
      expect(command).toContain("--rsync-path='sudo rsync'");
      expect(command).toContain("--chown='ferryx:ferryx'");
    }
  });
});

describe("fence safety and CLI flags", () => {
  test("a failed fence stops promotion before any later step or DNS call unless --confirm-power-off is given", async () => {
    const config = validateConfig(baseConfig());
    const plan = promoteStandbyPlan(config);
    expect(plan.steps.find((step) => step.id === "fence-primary").overridableBy).toBe(CONFIRM_POWER_OFF);

    const ran = [];
    let dnsCalled = false;
    await expect(
      applyPlan(plan, config, {
        execute: async (step) => {
          ran.push(step.id);
          return { code: step.id === "fence-primary" ? 255 : 0, out: "" };
        },
        executeApi: async () => {
          dnsCalled = true;
        },
      }),
    ).rejects.toThrow("FENCE_FAILED");
    expect(ran).toEqual(["fence-primary"]);
    expect(dnsCalled).toBe(false);

    ran.length = 0;
    await applyPlan(plan, config, {
      confirmPowerOff: true,
      execute: async (step) => {
        ran.push(step.id);
        return { code: step.id === "fence-primary" ? 255 : 0, out: "" };
      },
      executeApi: async () => {
        dnsCalled = true;
      },
    });
    expect(ran).toContain("promoted-health");
    expect(ran.at(-1)).toBe("promoted-health");
    expect(dnsCalled).toBe(true);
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
  test("a missing standby host leaves the plan printable but blocked", () => {
    const config = baseConfig();
    config.standby.ssh = null;
    config.standby.ip = null;
    const plan = deployStandbyPlan(validateConfig(config));
    expect(plan.blockedOn).toContain("STANDBY_HOST_MISSING");
    expect(plan.steps.every((step) => typeof step.id === "string")).toBe(true);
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

  test("rejects same-region same-provider litestream, retention < 168h, obsolete originAddress, and inline secrets", () => {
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
            result: [{ id: "rec-123", type: "A", name: "relay.ferryx.dev", content: "198.51.100.10", ttl: 60, proxied: false }],
          });
        }
        if (failUpdate) {
          return Response.json(
            { success: false, errors: [{ code: 9109, message: `bad token ${tokenValue}` }] },
            { status: 500 },
          );
        }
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
      await applyDnsStep(step, config, { env });
      expect(requests).toHaveLength(2);
      expect(requests[0].method).toBe("GET");
      expect(requests[0].auth).toBe(`Bearer ${tokenValue}`);
      expect(requests[1].method).toBe("PUT");
      expect(requests[1].path).toBe("/client/v4/zones/zone-abc/dns_records/rec-123");
      expect(requests[1].body).toEqual({
        type: "A",
        name: "relay.ferryx.dev",
        content: "198.51.100.20",
        ttl: 60,
        proxied: false,
      });

      failUpdate = true;
      let errMsg = "";
      try {
        await applyDnsStep(step, config, { env });
      } catch (err) {
        errMsg = err.message;
      }
      expect(errMsg).toContain("HTTP 500");
      expect(errMsg).not.toContain(tokenValue);
    } finally {
      server.stop(true);
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
