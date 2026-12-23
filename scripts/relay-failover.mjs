#!/usr/bin/env bun
// Warm-standby relay operations for relay.ferryx.dev: deploy, promote, demote, and DNS failover.
//
// Every command prints its plan and changes nothing unless `--apply` is given. The plan is a
// pure function of the config file, so `scripts/relay-failover.test.mjs` pins it against a
// fixture. Secrets (object-store keys, Cloudflare API token) are never part of a plan, argv, or
// log: hosts read object-store credentials from private EnvironmentFiles, and the Cloudflare API
// token is read from CLOUDFLARE_API_TOKEN, CLOUDFLARE_API_TOKEN_FILE, or cloudflare.tokenFile.
//
// Invariant: exactly one host writes the account database. The standby carries the marker
// `<dataDir>/standby.readonly`, which makes ferryx-relay refuse every account write with
// ACCOUNT_STORE_READ_ONLY, and it runs no Litestream replicator. The standby serves its own
// direct hostname via the `standby.conf` drop-in, while the primary's ACME TLS cache is
// staged root-only at `/var/lib/ferryx-relay-tls-staged` and installed only at promotion.
//
// `promote-standby` follows D13 strictly:
//   1. fence the old primary (stop relay + replicator and verify both are inactive; a failed or
//      unconfirmed fence stops everything, while `--confirm-power-off` counts as a fence after
//      confirming the old primary is powered off in the provider console),
//   2. stop the restore timer and standby relay,
//   3. run the final Litestream restore while `standby.readonly` is still present,
//   4. remove `standby.readonly`,
//   5. bump the supervisor lease epoch,
//   6. install the staged TLS cache and remove `standby.conf`,
//   7. start Litestream replication and `ferryx-relay.service`,
//   8. verify HTTPS `/healthz` answers `role=primary` using `curl --resolve`,
//   9. update the Cloudflare DNS-only A record (TTL 60).
//
// Usage:
//   bun scripts/relay-failover.mjs deploy-standby  --config <file> [--apply]
//   bun scripts/relay-failover.mjs promote-standby --config <file> [--apply] [--confirm-power-off]
//   bun scripts/relay-failover.mjs demote <primary|standby> --config <file> [--apply]
//   bun scripts/relay-failover.mjs dns    <primary|standby> --config <file> [--apply]
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { isIPv4 } from "node:net";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const TEMPLATES = join(HERE, "relay");
export const RETIRED_HOSTNAME = "relay.checka.cc";
export const STANDBY_MARKER = "standby.readonly";
export const DB_FILENAME = "account-store.sqlite3";
export const TLS_STAGED_DIR = "/var/lib/ferryx-relay-tls-staged";
export const DEFAULT_RETENTION = "168h";
export const DEFAULT_CLOUDFLARE_API_BASE = "https://api.cloudflare.com/client/v4";
const HOST_PLACEHOLDER = "<standby-ssh-host>";
const IP_PLACEHOLDER = "<standby-ip>";
/** The operator's confirmation that the old primary is powered off in the provider console. */
export const CONFIRM_POWER_OFF = "--confirm-power-off";

export class FailoverConfigError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.code = code;
  }
}

function requireString(value, field) {
  if (typeof value !== "string" || value.trim() === "") {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a non-empty string`);
  }
  return value;
}

function requireAbsolute(value, field) {
  requireString(value, field);
  if (!value.startsWith("/")) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be an absolute path`);
  }
  return value;
}

function requireHostname(value, field) {
  requireString(value, field);
  if (/\s|:\/\/|\//.test(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a bare hostname`);
  }
  return value;
}

function requireIPv4(value, field) {
  requireString(value, field);
  if (!isIPv4(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be an IPv4 address`);
  }
  return value;
}

function requireRetention(value, field) {
  requireString(value, field);
  const match = value.trim().match(/^(\d+)h$/);
  if (!match || Number(match[1]) < 168) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a duration >= 168h (7 days)`);
  }
  return value.trim();
}

/** Validates a parsed config and fills defaults. Throws FailoverConfigError. */
export function validateConfig(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    throw new FailoverConfigError("CONFIG_INVALID", "config must be a JSON object");
  }
  if (raw.schemaVersion !== 1) throw new FailoverConfigError("CONFIG_INVALID", "schemaVersion must be 1");
  if (JSON.stringify(raw).includes(RETIRED_HOSTNAME)) {
    throw new FailoverConfigError("RETIRED_HOSTNAME", `${RETIRED_HOSTNAME} is retired and must not appear in the config`);
  }
  requireHostname(raw.publicHostname, "publicHostname");
  if (!["commercial", "selfhost"].includes(raw.deploymentMode)) {
    throw new FailoverConfigError("CONFIG_INVALID", "deploymentMode must be commercial or selfhost");
  }
  const port = raw.port ?? 443;
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new FailoverConfigError("CONFIG_INVALID", "port must be 1..65535");
  }
  for (const role of ["primary", "standby"]) {
    const host = raw[role];
    if (!host || typeof host !== "object" || Array.isArray(host)) {
      throw new FailoverConfigError("CONFIG_INVALID", `${role} is required`);
    }
    requireString(host.name, `${role}.name`);
    requireString(host.user, `${role}.user`);
    for (const field of ["binary", "dataDir", "relayDataDir", "tlsCacheDir", "uiDistDir"]) {
      requireAbsolute(host[field], `${role}.${field}`);
    }
    requireHostname(host.directHostname, `${role}.directHostname`);
    if (host.originAddress !== undefined && host.originAddress !== null) {
      throw new FailoverConfigError("CONFIG_INVALID", `${role}.originAddress is obsolete; use ${role}.ip for direct TLS DNS failover`);
    }
    if (host.ssh !== null && host.ssh !== undefined) requireString(host.ssh, `${role}.ssh`);
    if (host.ip !== null && host.ip !== undefined) requireIPv4(host.ip, `${role}.ip`);
    if (host.provider !== undefined && host.provider !== null) requireString(host.provider, `${role}.provider`);
    if (host.region !== undefined && host.region !== null) requireString(host.region, `${role}.region`);
  }
  requireString(raw.primary.ssh, "primary.ssh");
  requireIPv4(raw.primary.ip, "primary.ip");
  if (raw.standby.ssh && !raw.standby.ip) {
    requireIPv4(raw.standby.ip, "standby.ip");
  }
  if (raw.primary.dataDir === raw.standby.dataDir && raw.primary.ssh === raw.standby.ssh) {
    throw new FailoverConfigError("CONFIG_INVALID", "primary and standby must be different hosts");
  }

  const ls = raw.litestream ?? {};
  if (!ls || typeof ls !== "object" || Array.isArray(ls)) {
    throw new FailoverConfigError("CONFIG_INVALID", "litestream is required");
  }
  for (const secretKey of ["accessKeyId", "secretAccessKey", "access_key_id", "secret_access_key"]) {
    if (secretKey in ls) {
      throw new FailoverConfigError("SECRET_IN_CONFIG", `litestream.${secretKey} must stay in /etc/ferryx/litestream.env, never in config`);
    }
  }
  for (const field of ["version", "bucket", "path", "endpoint", "region"]) {
    requireString(ls[field], `litestream.${field}`);
  }
  if (!ls.endpoint.startsWith("https://")) {
    throw new FailoverConfigError("CONFIG_INVALID", "litestream.endpoint must be an https:// URL");
  }
  if (ls.provider !== undefined && ls.provider !== null) requireString(ls.provider, "litestream.provider");
  if (raw.primary.region && ls.region) {
    const sameProvider = !raw.primary.provider || !ls.provider || raw.primary.provider === ls.provider;
    if (sameProvider && raw.primary.region === ls.region) {
      throw new FailoverConfigError(
        "CONFIG_INVALID",
        "litestream storage must be in a different provider or region from primary",
      );
    }
  }
  const retention = requireRetention(ls.retention ?? DEFAULT_RETENTION, "litestream.retention");

  const cf = raw.cloudflare ?? {};
  if (!cf || typeof cf !== "object" || Array.isArray(cf)) {
    throw new FailoverConfigError("CONFIG_INVALID", "cloudflare is required");
  }
  for (const secretKey of ["token", "apiToken", "api_token"]) {
    if (secretKey in cf) {
      throw new FailoverConfigError("SECRET_IN_CONFIG", `cloudflare.${secretKey} must come from env or tokenFile, never in config`);
    }
  }
  if (cf.mode !== "dns") {
    throw new FailoverConfigError(
      "CLOUDFLARE_MODE_UNSUPPORTED",
      "only cloudflare.mode=dns (DNS-only A record, TTL 60) is supported for direct TLS failover",
    );
  }
  requireHostname(cf.zone, "cloudflare.zone");
  const ttl = cf.ttl ?? 60;
  if (!Number.isInteger(ttl) || ttl < 60 || ttl > 86400) {
    throw new FailoverConfigError("CONFIG_INVALID", "cloudflare.ttl must be an integer 60..86400");
  }
  if (cf.tokenFile !== undefined && cf.tokenFile !== null) {
    requireAbsolute(cf.tokenFile, "cloudflare.tokenFile");
  }
  if (cf.zoneId !== undefined && cf.zoneId !== null) {
    requireString(cf.zoneId, "cloudflare.zoneId");
  }

  return {
    ...raw,
    port,
    litestream: { ...ls, retention },
    cloudflare: { ttl, ...cf },
  };
}

export function loadConfig(path) {
  let rawText;
  try {
    rawText = readFileSync(path, "utf8");
  } catch (error) {
    throw new FailoverConfigError("CONFIG_INVALID", `cannot read config ${path}: ${error.message}`);
  }
  let parsed;
  try {
    parsed = JSON.parse(rawText);
  } catch (error) {
    throw new FailoverConfigError("CONFIG_INVALID", `malformed JSON in ${path}: ${error.message}`);
  }
  return validateConfig(parsed);
}

function render(templateText, vars) {
  return templateText.replace(/@([A-Z_]+)@/g, (match, key) => {
    if (!(key in vars)) throw new Error(`template variable ${key} has no value`);
    return String(vars[key]);
  });
}

function template(name) {
  return readFileSync(join(TEMPLATES, name), "utf8");
}

function q(value) {
  return `'${String(value).replaceAll("'", `'\\''`)}'`;
}

function hostTarget(config, role) {
  return config[role].ssh ?? (role === "standby" ? HOST_PLACEHOLDER : null);
}

function hostIp(config, role) {
  return config[role].ip ?? (role === "standby" ? IP_PLACEHOLDER : null);
}

function httpsUrl(hostname, port, path) {
  const authority = port === 443 ? hostname : `${hostname}:${port}`;
  return `https://${authority}${path}`;
}

function litestreamYml(config, host) {
  const ls = config.litestream;
  return [
    "# Rendered by scripts/relay-failover.mjs. Credentials come from /etc/ferryx/litestream.env",
    "# (LITESTREAM_ACCESS_KEY_ID, LITESTREAM_SECRET_ACCESS_KEY), never from this file.",
    "dbs:",
    `  - path: ${host.dataDir}/${DB_FILENAME}`,
    "    replicas:",
    "      - type: s3",
    `        bucket: ${ls.bucket}`,
    `        path: ${ls.path}`,
    `        endpoint: ${ls.endpoint}`,
    `        region: ${ls.region}`,
    "        force-path-style: true",
    "        sync-interval: 1s",
    `        retention: ${ls.retention}`,
    "        retention-check-interval: 1h",
    "",
  ].join("\n");
}

function unitVars(config, host) {
  return {
    USER: host.user,
    DEPLOYMENT_MODE: config.deploymentMode,
    PUBLIC_HOSTNAME: config.publicHostname,
    DIRECT_HOSTNAME: host.directHostname,
    DATA_DIR: host.dataDir,
    RELAY_DATA_DIR: host.relayDataDir,
    TLS_CACHE_DIR: host.tlsCacheDir,
    UI_DIST_DIR: host.uiDistDir,
    BINARY: host.binary,
    PORT: config.port,
  };
}

const run = (host, id, description, command, extra = {}) => ({ id, host, kind: "run", description, command, ...extra });
const file = (host, id, path, content, mode = "0644") => ({ id, host, kind: "file", description: `write ${path}`, path, mode, content });
const local = (id, description, command) => ({ id, host: "local", kind: "run", description, command });

function healthCheck(id, host, config, hostname, role) {
  const url = httpsUrl(hostname, config.port, "/healthz");
  return run(
    host,
    id,
    `direct-TLS /healthz on ${hostname} answers role=${role}`,
    `curl -sf --resolve ${q(`${hostname}:${config.port}:127.0.0.1`)} ${q(url)} | grep -q '"role":"${role}"'`,
  );
}

function litestreamInstall(id, host, version) {
  const tarball = `https://github.com/benbjohnson/litestream/releases/download/v${version}/litestream-v${version}-linux-amd64.tar.gz`;
  return run(
    host,
    id,
    `install litestream ${version}`,
    `command -v litestream >/dev/null && litestream version | grep -q ${q(`v${version}`)} || ` +
      `{ curl -fsSL ${tarball} | tar -xz -C /tmp litestream && sudo install -m 0755 /tmp/litestream /usr/local/bin/litestream; }`,
  );
}

function dnsUpdateStep(config, role) {
  const ip = hostIp(config, role);
  return {
    id: "update-dns",
    host: "cloudflare",
    kind: "api",
    description: `point DNS-only A record ${config.publicHostname} -> ${ip} (TTL ${config.cloudflare.ttl})`,
    method: "PUT",
    lookupPath: `/zones/{zone_id}/dns_records?type=A&name=${encodeURIComponent(config.publicHostname)}`,
    path: "/zones/{zone_id}/dns_records/{record_id}",
    createPath: "/zones/{zone_id}/dns_records",
    body: {
      type: "A",
      name: config.publicHostname,
      content: ip,
      ttl: config.cloudflare.ttl,
      proxied: false,
    },
  };
}

function standbyMissingReason(config) {
  if (!config.standby.ssh) return "STANDBY_HOST_MISSING: the owner has not provided the standby's SSH host";
  if (!config.standby.ip) return "STANDBY_HOST_MISSING: the owner has not provided the standby's IP address";
  return null;
}

/** Warm-standby deployment plus Litestream replication on the primary. */
export function deployStandbyPlan(config) {
  const s = config.standby;
  const p = config.primary;
  const sh = hostTarget(config, "standby");
  const ph = hostTarget(config, "primary");
  const vars = unitVars(config, s);
  const marker = `${s.dataDir}/${STANDBY_MARKER}`;
  const pushToStandby = `rsync -a --rsync-path=${q("sudo rsync")} --chown=${q(`${s.user}:${s.user}`)}`;
  const enrollUrl = httpsUrl(s.directHostname, config.port, "/api/account/v1/machines/enroll");
  return {
    command: "deploy-standby",
    publicHostname: config.publicHostname,
    blockedOn: standbyMissingReason(config),
    steps: [
      local("build-relay", "release-profile relay binary", "cd src-tauri && cargo build --release --no-default-features --features server --bin ferryx-relay"),
      run(ph, "primary-secrets-present", "primary has the object-store credentials", "sudo test -s /etc/ferryx/litestream.env"),
      litestreamInstall("primary-install-litestream", ph, config.litestream.version),
      file(ph, "primary-litestream-config", "/etc/litestream.yml", litestreamYml(config, p)),
      file(ph, "primary-litestream-unit", "/etc/systemd/system/litestream.service", render(template("litestream.service"), unitVars(config, p))),
      run(ph, "primary-replicate", "start replicating the primary account database", "sudo systemctl daemon-reload && sudo systemctl enable --now litestream.service"),
      run(ph, "primary-replica-exists", "the replica has a generation", `litestream generations -config /etc/litestream.yml ${q(`${p.dataDir}/${DB_FILENAME}`)} | grep -q .`),
      run(sh, "standby-secrets-present", "standby has the object-store credentials and relay env", "sudo test -s /etc/ferryx/litestream.env && sudo test -s /etc/ferryx/relay.env"),
      run(
        sh,
        "standby-user-and-dirs",
        "service user, private data directories, and root-only TLS staging directory",
        `id -u ${q(s.user)} >/dev/null 2>&1 || sudo useradd -r -s /usr/sbin/nologin -d /var/lib/ferryx ${q(s.user)}; ` +
          `sudo install -d -m 0700 -o ${q(s.user)} -g ${q(s.user)} ${q(s.dataDir)} ${q(s.relayDataDir)} ${q(s.tlsCacheDir)} && ` +
          `sudo install -d -m 0755 -o ${q(s.user)} -g ${q(s.user)} ${q(s.uiDistDir)} && ` +
          `sudo install -d -m 0755 -o root -g root /etc/systemd/system/ferryx-relay.service.d && ` +
          `sudo install -d -m 0700 -o root -g root ${q(TLS_STAGED_DIR)}`,
      ),
      run(sh, "standby-marker", "mark the data directory read-only before any database exists", `sudo -u ${q(s.user)} touch ${q(marker)}`),
      run(ph, "copy-ui", "copy the served remote web client from the primary", `${pushToStandby} --delete ${q(`${p.uiDistDir}/`)} ${q(`${sh}:${s.uiDistDir}/`)}`),
      run(ph, "copy-signing-key", "same account signing key, so grants verify on both hosts", `${pushToStandby} ${q(`${p.dataDir}/account-signing-key.json`)} ${q(`${sh}:${s.dataDir}/account-signing-key.json`)}`),
      run(ph, "copy-relay-keys", "same durable machine key registry", `${pushToStandby} ${q(`${p.relayDataDir}/machine_keys.json`)} ${q(`${sh}:${s.relayDataDir}/machine_keys.json`)}`),
      run(
        ph,
        "copy-tls-cache",
        "stage the primary's canonical TLS cache root-only on the standby; installed only at promotion",
        `sudo rsync -a --rsync-path=${q("sudo rsync")} --chown=root:root --chmod=D0700,F0600 --delete ${q(`${p.tlsCacheDir}/`)} ${q(`${sh}:${TLS_STAGED_DIR}/`)}`,
      ),
      local("copy-binary", "ship the release binary", `scp src-tauri/target/release/ferryx-relay ${q(`${sh}:/tmp/ferryx-relay`)}`),
      run(sh, "install-binary", "install the relay binary", `sudo install -m 0755 /tmp/ferryx-relay ${q(s.binary)}`),
      litestreamInstall("standby-install-litestream", sh, config.litestream.version),
      file(sh, "standby-litestream-config", "/etc/litestream.yml", litestreamYml(config, s)),
      file(sh, "standby-restore-script", "/usr/local/bin/ferryx-standby-restore.sh", template("ferryx-standby-restore.sh"), "0755"),
      file(sh, "standby-relay-unit", "/etc/systemd/system/ferryx-relay.service", render(template("ferryx-relay.service"), vars)),
      file(sh, "standby-relay-dropin", "/etc/systemd/system/ferryx-relay.service.d/standby.conf", render(template("standby.conf"), vars)),
      file(sh, "standby-restore-unit", "/etc/systemd/system/ferryx-standby-restore.service", render(template("ferryx-standby-restore.service"), vars)),
      file(sh, "standby-restore-timer", "/etc/systemd/system/ferryx-standby-restore.timer", template("ferryx-standby-restore.timer")),
      file(sh, "standby-litestream-unit", "/etc/systemd/system/litestream.service", render(template("litestream.service"), vars)),
      run(sh, "standby-first-restore", "restore the primary's database into the read-only data dir", "sudo systemctl daemon-reload && sudo systemctl start ferryx-standby-restore.service"),
      run(
        sh,
        "standby-start",
        "start the relay and the restore timer; the standby never replicates",
        "sudo systemctl disable --now litestream.service && " +
          "sudo systemctl enable --now ferryx-relay.service ferryx-standby-restore.timer",
      ),
      healthCheck("standby-health", sh, config, s.directHostname, "standby"),
      run(
        sh,
        "standby-refuses-writes",
        "an enrollment against the standby gets the typed read-only error",
        `curl -s --resolve ${q(`${s.directHostname}:${config.port}:127.0.0.1`)} -X POST -H 'content-type: application/json' -d '{}' ${q(enrollUrl)} | grep -q ACCOUNT_STORE_READ_ONLY`,
      ),
    ],
  };
}

/**
 * D13 Failover:
 *   fence -> stop -> restore -> remove marker -> bump epoch -> install TLS -> start -> health -> DNS.
 *
 * A failed or unconfirmed fence stops everything; only a confirmed provider power-off
 * (`--confirm-power-off`) counts as a fence when the old primary is unreachable.
 * The DNS-only A record updates only after the promoted relay answers role=primary over TLS
 * via `curl --resolve`.
 */
export function promoteStandbyPlan(config) {
  const s = config.standby;
  const sh = hostTarget(config, "standby");
  const ph = hostTarget(config, "primary");
  return {
    command: "promote-standby",
    publicHostname: config.publicHostname,
    blockedOn: standbyMissingReason(config),
    steps: [
      run(
        ph,
        "fence-primary",
        "stop and verify the old primary's relay and replicator are inactive; if unreachable, power it off in the provider console, confirm it is off, and rerun with --confirm-power-off",
        "sudo systemctl disable --now ferryx-relay.service litestream.service && ! sudo systemctl is-active --quiet ferryx-relay.service && ! sudo systemctl is-active --quiet litestream.service",
        { overridableBy: CONFIRM_POWER_OFF },
      ),
      run(sh, "stop-restore-timer", "stop refreshing from the replica", "sudo systemctl disable --now ferryx-standby-restore.timer"),
      run(sh, "stop-relay", "stop the standby relay before final restore and marker removal", "sudo systemctl stop ferryx-relay.service"),
      run(sh, "final-restore", "restore the newest replicated state while standby.readonly is still present", "sudo systemctl start ferryx-standby-restore.service"),
      run(sh, "remove-marker", "the standby becomes the only writable account database", `sudo rm -f ${q(`${s.dataDir}/${STANDBY_MARKER}`)}`),
      run(
        sh,
        "bump-lease-epoch",
        "every supervisor lease fence and route epoch from here on is above any epoch the old primary issued",
        `sudo -u ${q(s.user)} env FERRYX_ACCOUNT_DATA_DIR=${q(s.dataDir)} ${q(s.binary)} bump-lease-epoch`,
      ),
      run(
        sh,
        "install-tls-cache",
        "install the staged canonical TLS cache and drop standby.conf so the relay serves the public hostname",
        `sudo test -d ${q(TLS_STAGED_DIR)} && ` +
          `sudo rm -rf ${q(s.tlsCacheDir)} && ` +
          `sudo install -d -m 0700 -o ${q(s.user)} -g ${q(s.user)} ${q(s.tlsCacheDir)} && ` +
          `sudo find ${q(TLS_STAGED_DIR)} -mindepth 1 -maxdepth 1 -exec cp -a {} ${q(`${s.tlsCacheDir}/`)} + && ` +
          `sudo chown -R ${q(`${s.user}:${s.user}`)} ${q(s.tlsCacheDir)} && ` +
          `sudo chmod 700 ${q(s.tlsCacheDir)} && ` +
          `sudo rm -f /etc/systemd/system/ferryx-relay.service.d/standby.conf && ` +
          `sudo systemctl daemon-reload`,
      ),
      run(sh, "start-replication", "start Litestream replication and the promoted relay", "sudo systemctl enable --now litestream.service && sudo systemctl start ferryx-relay.service"),
      healthCheck("promoted-health", sh, config, config.publicHostname, "primary"),
      dnsUpdateStep(config, "standby"),
    ],
  };
}

/** Turns a host back into a read-only standby (after a failback, or the old primary rejoining). */
export function demotePlan(config, role) {
  if (!["primary", "standby"].includes(role)) {
    throw new FailoverConfigError("USAGE", "demote takes primary or standby");
  }
  const host = config[role];
  const target = hostTarget(config, role);
  const vars = unitVars(config, host);
  return {
    command: `demote ${role}`,
    publicHostname: config.publicHostname,
    blockedOn: target === HOST_PLACEHOLDER ? "STANDBY_HOST_MISSING: the owner has not provided the standby's SSH host" : null,
    steps: [
      run(target, "stop-replication", "a standby never replicates", "sudo systemctl disable --now litestream.service"),
      run(target, "add-marker", "refuse account writes from here on", `sudo -u ${q(host.user)} touch ${q(`${host.dataDir}/${STANDBY_MARKER}`)}`),
      file(target, "restore-script", "/usr/local/bin/ferryx-standby-restore.sh", template("ferryx-standby-restore.sh"), "0755"),
      file(target, "relay-unit", "/etc/systemd/system/ferryx-relay.service", render(template("ferryx-relay.service"), vars)),
      file(target, "relay-dropin", "/etc/systemd/system/ferryx-relay.service.d/standby.conf", render(template("standby.conf"), vars)),
      file(target, "restore-unit", "/etc/systemd/system/ferryx-standby-restore.service", render(template("ferryx-standby-restore.service"), vars)),
      file(target, "restore-timer", "/etc/systemd/system/ferryx-standby-restore.timer", template("ferryx-standby-restore.timer")),
      run(target, "start-restore", "follow the new primary's replica", "sudo systemctl daemon-reload && sudo systemctl enable --now ferryx-standby-restore.timer && sudo systemctl restart ferryx-relay.service"),
      healthCheck("demoted-health", target, config, host.directHostname, "standby"),
    ],
  };
}

/** Cloudflare DNS-only A record update (TTL 60) pointing `publicHostname` at `primary` or `standby`. */
export function dnsPlan(config, role) {
  if (!["primary", "standby"].includes(role)) {
    throw new FailoverConfigError("USAGE", "dns takes primary or standby");
  }
  return {
    command: `dns ${role}`,
    mode: "dns",
    publicHostname: config.publicHostname,
    blockedOn: role === "standby" ? standbyMissingReason(config) : null,
    steps: [dnsUpdateStep(config, role)],
  };
}

export function planFor(command, config, arg) {
  switch (command) {
    case "deploy-standby":
      return deployStandbyPlan(config);
    case "promote-standby":
      return promoteStandbyPlan(config);
    case "demote":
      return demotePlan(config, arg);
    case "dns":
      return dnsPlan(config, arg);
    default:
      throw new FailoverConfigError("USAGE", `unknown command ${command}`);
  }
}

export function resolveCloudflareToken(config, env = process.env) {
  const inline = env.CLOUDFLARE_API_TOKEN?.trim();
  if (inline) return inline;
  const tokenFile = env.CLOUDFLARE_API_TOKEN_FILE?.trim() || config.cloudflare?.tokenFile;
  if (tokenFile) {
    let raw;
    try {
      raw = readFileSync(tokenFile, "utf8").trim();
    } catch (error) {
      throw new FailoverConfigError("CLOUDFLARE_ENV_MISSING", `cannot read Cloudflare API token file ${tokenFile}: ${error.message}`);
    }
    if (!raw) {
      throw new FailoverConfigError("CLOUDFLARE_ENV_MISSING", `Cloudflare API token file ${tokenFile} is empty`);
    }
    return raw;
  }
  throw new FailoverConfigError(
    "CLOUDFLARE_ENV_MISSING",
    "set CLOUDFLARE_API_TOKEN or CLOUDFLARE_API_TOKEN_FILE (or cloudflare.tokenFile)",
  );
}

export function resolveCloudflareAuth(config, env = process.env) {
  const token = resolveCloudflareToken(config, env);
  const zoneId = env.CLOUDFLARE_ZONE_ID?.trim() || config.cloudflare?.zoneId?.trim();
  if (!zoneId) {
    throw new FailoverConfigError("CLOUDFLARE_ENV_MISSING", "set CLOUDFLARE_ZONE_ID (or cloudflare.zoneId)");
  }
  const apiBase = (env.CLOUDFLARE_API_BASE_URL?.trim() || DEFAULT_CLOUDFLARE_API_BASE).replace(/\/+$/, "");
  return { token, zoneId, apiBase };
}

function redactToken(text, token) {
  return token ? String(text).replaceAll(token, "[REDACTED]") : String(text);
}

async function cfRequest(apiBase, token, method, path, body) {
  const response = await fetch(`${apiBase}${path}`, {
    method,
    headers: {
      authorization: `Bearer ${token}`,
      "content-type": "application/json",
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  let parsed = null;
  const rawText = await response.text();
  try {
    parsed = rawText ? JSON.parse(rawText) : null;
  } catch {
    parsed = rawText;
  }
  if (!response.ok || !parsed?.success) {
    const detail = typeof parsed === "object" && parsed !== null ? JSON.stringify(parsed.errors ?? parsed) : String(parsed);
    throw new Error(`HTTP ${response.status}: ${redactToken(detail, token)}`);
  }
  return parsed;
}

export async function applyDnsStep(step, config, { env = process.env } = {}) {
  const { token, zoneId, apiBase } = resolveCloudflareAuth(config, env);
  const lookupPath = step.lookupPath.replace("{zone_id}", encodeURIComponent(zoneId));
  let listed;
  try {
    listed = await cfRequest(apiBase, token, "GET", lookupPath);
  } catch (error) {
    throw new Error(`${step.id} lookup failed: ${redactToken(error.message, token)}`);
  }
  const existing = Array.isArray(listed.result) ? listed.result[0] : null;
  const method = existing ? step.method : "POST";
  const targetPath = existing
    ? step.path
        .replace("{zone_id}", encodeURIComponent(zoneId))
        .replace("{record_id}", encodeURIComponent(existing.id))
    : step.createPath.replace("{zone_id}", encodeURIComponent(zoneId));
  let updated;
  try {
    updated = await cfRequest(apiBase, token, method, targetPath, step.body);
  } catch (error) {
    throw new Error(`${step.id} update failed: ${redactToken(error.message, token)}`);
  }
  const action = existing ? "updated" : "created";
  console.error(
    `[${step.id}] ${action} A record ${step.body.name} -> ${step.body.content} (ttl=${step.body.ttl}, proxied=${step.body.proxied})`,
  );
  return updated;
}

function exec(cmd, args, { input, allowFailure = false } = {}) {
  return new Promise((resolvePromise, reject) => {
    const child = spawn(cmd, args, { stdio: ["pipe", "pipe", "inherit"] });
    let out = "";
    child.stdout.on("data", (chunk) => {
      out += chunk;
      process.stdout.write(chunk);
    });
    child.on("error", reject);
    child.on("close", (code) => {
      if (code === 0 || allowFailure) resolvePromise({ code, out });
      else reject(new Error(`${cmd} ${args.join(" ")} exited ${code}`));
    });
    child.stdin.end(input ?? "");
  });
}

function execStep(step) {
  const allowFailure = Boolean(step.allowFailure);
  if (step.kind === "file") {
    const script = `sudo install -d $(dirname ${q(step.path)}) && sudo tee ${q(step.path)} >/dev/null && sudo chmod ${step.mode} ${q(step.path)}`;
    return exec("ssh", [step.host, script], { input: step.content, allowFailure });
  }
  if (step.host === "local") return exec("bash", ["-c", step.command], { allowFailure });
  return exec("ssh", [step.host, step.command], { allowFailure });
}

/**
 * Runs a plan step by step and stops at the first failure. A step with `overridableBy`
 * (the old primary's fence) stops the plan on failure too, unless `--confirm-power-off` was
 * given to confirm that the old primary is powered off in the provider console.
 */
export async function applyPlan(
  plan,
  config,
  { confirmPowerOff = false, execute = execStep, executeApi = applyDnsStep } = {},
) {
  if (plan.blockedOn) throw new FailoverConfigError("STANDBY_HOST_MISSING", plan.blockedOn);
  for (const step of plan.steps) {
    console.error(`[${step.id}] ${step.host}: ${step.description}`);
    if (step.kind === "api") {
      await executeApi(step, config);
      continue;
    }
    if (!step.overridableBy) {
      await execute(step);
      continue;
    }
    const { code } = await execute({ ...step, allowFailure: true });
    if (code === 0) continue;
    if (!confirmPowerOff) {
      throw new Error(
        `FENCE_FAILED: ${step.id} exited ${code}; the fence is unconfirmed and the old primary may still serve and write. ` +
          `Power it off in the provider console, confirm it is off, and rerun with ${step.overridableBy}`,
      );
    }
    console.error(`[${step.id}] exited ${code}; confirmed provider power-off counts as a fence (${step.overridableBy})`);
  }
}

export async function main(argv) {
  const args = [...argv];
  let apply = false;
  let confirmPowerOff = false;
  let configPath = null;
  const positional = [];
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--apply") {
      apply = true;
    } else if (arg === CONFIRM_POWER_OFF) {
      confirmPowerOff = true;
    } else if (arg === "--config") {
      const next = args[i + 1];
      if (!next || next.startsWith("--")) {
        throw new FailoverConfigError("USAGE", "--config <file> is required");
      }
      configPath = next;
      i++;
    } else if (arg.startsWith("--")) {
      throw new FailoverConfigError("USAGE", `unrecognized flag ${arg}`);
    } else {
      positional.push(arg);
    }
  }
  if (!configPath) throw new FailoverConfigError("USAGE", "--config <file> is required");
  const config = loadConfig(resolve(configPath));
  const [command, arg, extra] = positional;
  if (!command || extra !== undefined) {
    throw new FailoverConfigError("USAGE", "expected <deploy-standby|promote-standby|demote|dns> [role]");
  }
  if (confirmPowerOff && command !== "promote-standby") {
    throw new FailoverConfigError("USAGE", `${CONFIRM_POWER_OFF} applies only to promote-standby`);
  }
  const plan = planFor(command, config, arg);
  if (!apply) {
    console.log(JSON.stringify({ dryRun: true, ...plan }, null, 2));
    return;
  }
  if (plan.blockedOn) throw new FailoverConfigError("STANDBY_HOST_MISSING", plan.blockedOn);
  if (plan.steps.some((step) => step.kind === "api")) {
    resolveCloudflareAuth(config);
  }
  return applyPlan(plan, config, { confirmPowerOff });
}

if (import.meta.main) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error.message);
    process.exit(error instanceof FailoverConfigError ? 2 : 1);
  });
}
