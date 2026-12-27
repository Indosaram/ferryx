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
// `promote-standby` follows D13. Everything that can refuse without stopping anything runs first:
//   1. verify DNS holds exactly one A record, the target is a warm standby, the staged canonical
//      TLS cache is present, and the target's TLS directory is safe to replace,
//   2. probe the old primary over ssh. If it answers, its replica must be current; then it is
//      fenced (relay, replicator, sync jobs) and its last write is proven to be in the replica.
//      Only a host that ssh never reached can be replaced by `--confirm-power-off`, and a replica
//      older than 60 s then needs `--accept-stale-replica`,
//   3. stop the restore timer and standby relay, then run the final Litestream restore while
//      `standby.readonly` is still present,
//   4. remove `standby.readonly` and bump the supervisor lease epoch,
//   5. install the staged TLS cache and remove `standby.conf`,
//   6. switch `/etc/litestream.yml` to the next replica generation, record it in the config,
//      and start Litestream and `ferryx-relay.service`,
//   7. verify HTTPS `/healthz` answers `role=primary` using `curl --resolve`,
//   8. update the Cloudflare DNS-only A record (TTL 60) and read it back.
// Until step 4, `resume-primary` puts the old primary back into service. If the standby itself is lost
// before step 8, `resume-primary --confirm-standby-off` does. The promoted units start at boot only
// after step 8, so a standby that was lost earlier cannot come back as a second primary.
//
// Usage:
//   bun scripts/relay-failover.mjs deploy-standby  --config <file> [--apply] [--relay-bin <file>] [--new-relay]
//   bun scripts/relay-failover.mjs promote-standby --config <file> [--apply] [--confirm-power-off [--accept-stale-replica]]
//   bun scripts/relay-failover.mjs resume-primary  --config <file> [--apply] [--confirm-standby-off]
//   bun scripts/relay-failover.mjs demote <primary|standby> --config <file> [--apply]
//   bun scripts/relay-failover.mjs dns    <primary|standby> --config <file> [--apply]
//   bun scripts/relay-failover.mjs backup-status   --config <file>   (read-only, runs at once)
import { spawn } from "node:child_process";
import { readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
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
const CLOUDFLARE_TIMEOUT_MS = 30_000;
export const DEFAULT_CLOUDFLARE_API_BASE = "https://api.cloudflare.com/client/v4";
export const PINNED_LITESTREAM_VERSION = "0.3.13";
export const PINNED_LITESTREAM_SHA256 = {
  "linux-amd64": "eb75a3de5cab03875cdae9f5f539e6aedadd66607003d9b1e7a9077948818ba0",
  "linux-arm64": "9585f5a508516bd66af2b2376bab4de256a5ef8e2b73ec760559e679628f2d59",
};
const HOST_PLACEHOLDER = "<standby-ssh-host>";
const IP_PLACEHOLDER = "<standby-ip>";
/** The operator's confirmation that the old primary is powered off in the provider console. */
export const CONFIRM_POWER_OFF = "--confirm-power-off";
/** The operator's confirmation that a lost standby is powered off, so the old primary may resume. */
export const CONFIRM_STANDBY_OFF = "--confirm-standby-off";
/** The operator's acceptance of losing writes newer than an unreachable primary's replica. */
export const ACCEPT_STALE_REPLICA = "--accept-stale-replica";
/** States that the primary has never enrolled a machine, so it has no key registry to copy. */
export const NEW_RELAY = "--new-relay";
export const MAX_REPLICA_AGE_SECS = 60;
/** Printed by the old primary itself; nothing else proves that a command ran there. */
export const PROBE_TOKEN = "ferryx-primary-reachable";

export class FailoverConfigError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.code = code;
  }
}

function requireString(value, field) {
  if (typeof value !== "string" || value.trim() === "" || /[\x00-\x1f\x7f]/.test(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a non-empty single-line string`);
  }
  return value;
}

const SHELL_META_RE = /[\s\x00-\x1f\x7f'"`$&|;<>()\\]/;
const YAML_META_RE = /[#*{}\[\]:!?~]/;

/** Paths land in shell commands, systemd units and YAML, so only plain characters are allowed. */
function requireAbsolute(value, field) {
  requireString(value, field);
  if (!/^(\/[A-Za-z0-9._-]+)+$/.test(value) || /\/\.{1,2}(\/|$)/.test(value)) {
    throw new FailoverConfigError(
      "CONFIG_INVALID",
      `${field} must be an absolute path of plain characters without '.' or '..' components`,
    );
  }
  return value;
}

/** System directories that are never the relay's own; nothing the tool replaces may sit inside. */
const RESERVED_TREES = ["/bin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/proc", "/root", "/run", "/sbin", "/sys", "/usr", "/var/run"];
/** Shared parents: a subdirectory can belong to the relay, the directory itself cannot. */
const SHARED_DIRS = ["/data", "/home", "/media", "/mnt", "/opt", "/srv", "/tmp", "/var", "/var/cache", "/var/lib", "/var/log", "/var/spool", "/var/tmp"];
const HOST_PATH_FIELDS = ["binary", "dataDir", "relayDataDir", "tlsCacheDir"];
/** Promotion runs `rm -rf` on these. */
const REPLACED_DIR_FIELDS = ["tlsCacheDir"];

const contains = (outer, inner) => `${inner}/`.startsWith(`${outer}/`);

/** Paths are already free of '.', '..' and trailing slashes here, so text comparison is exact. */
function requireSafeDirectories(host, role) {
  for (const field of ["dataDir", "relayDataDir", ...REPLACED_DIR_FIELDS]) {
    const dir = host[field];
    if (RESERVED_TREES.some((tree) => contains(tree, dir)) || SHARED_DIRS.includes(dir) || /^\/home\/[^/]+$/.test(dir)) {
      throw new FailoverConfigError("CONFIG_INVALID", `${role}.${field} must not be a system or home directory: ${dir}`);
    }
  }
  for (const field of REPLACED_DIR_FIELDS) {
    const dir = host[field];
    if (!/ferryx/i.test(dir)) {
      throw new FailoverConfigError("CONFIG_INVALID", `${role}.${field} is replaced as a whole, so its path must name ferryx: ${dir}`);
    }
    const others = HOST_PATH_FIELDS.filter((other) => other !== field).map((other) => [`${role}.${other}`, host[other]]);
    for (const [name, other] of [...others, ["the staged TLS directory", TLS_STAGED_DIR]]) {
      if (contains(dir, other)) {
        throw new FailoverConfigError("CONFIG_INVALID", `${role}.${field} must not contain ${name}`);
      }
      if (contains(other, dir)) {
        throw new FailoverConfigError("CONFIG_INVALID", `${role}.${field} must not sit inside ${name}`);
      }
    }
  }
}

function requireHostname(value, field) {
  requireString(value, field);
  if (!/^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$/i.test(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a valid hostname`);
  }
  return value;
}

function requireUser(value, field) {
  requireString(value, field);
  if (!/^[a-z_][a-z0-9_-]*[$]?$/i.test(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a valid Unix username`);
  }
  return value;
}

function requireSshTarget(value, field) {
  requireString(value, field);
  if (!/^([A-Za-z_][A-Za-z0-9._-]*@)?[A-Za-z0-9][A-Za-z0-9.:_-]*$/.test(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a plain [user@]host ssh target`);
  }
  return value;
}

function requireSafeToken(value, field) {
  requireString(value, field);
  if (SHELL_META_RE.test(value) || YAML_META_RE.test(value)) {
    throw new FailoverConfigError(
      "CONFIG_INVALID",
      `${field} must not contain whitespace, shell metacharacters, or YAML syntax characters`,
    );
  }
  return value;
}

function requireSemver(value, field) {
  requireString(value, field);
  if (!/^\d+\.\d+\.\d+$/.test(value)) {
    throw new FailoverConfigError("CONFIG_INVALID", `${field} must be a x.y.z version string`);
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
    requireUser(host.user, `${role}.user`);
    for (const field of HOST_PATH_FIELDS) requireAbsolute(host[field], `${role}.${field}`);
    requireSafeDirectories(host, role);
    requireHostname(host.directHostname, `${role}.directHostname`);
    if (host.directHostname.toLowerCase() === raw.publicHostname.toLowerCase()) {
      throw new FailoverConfigError("CONFIG_INVALID", `${role}.directHostname must differ from publicHostname`);
    }
    if (host.originAddress !== undefined && host.originAddress !== null) {
      throw new FailoverConfigError("CONFIG_INVALID", `${role}.originAddress is obsolete; use ${role}.ip for direct TLS DNS failover`);
    }
    if (host.ssh !== null && host.ssh !== undefined && host.ssh !== HOST_PLACEHOLDER) {
      requireSshTarget(host.ssh, `${role}.ssh`);
    }
    if (host.ip !== null && host.ip !== undefined && host.ip !== IP_PLACEHOLDER) {
      requireIPv4(host.ip, `${role}.ip`);
    }
    requireSafeToken(host.provider, `${role}.provider`);
    requireSafeToken(host.region, `${role}.region`);
  }
  requireSshTarget(raw.primary.ssh, "primary.ssh");
  requireIPv4(raw.primary.ip, "primary.ip");
  if (raw.primary.ssh === raw.standby.ssh || raw.primary.ip === raw.standby.ip) {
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
  requireSemver(ls.version, "litestream.version");
  for (const field of ["bucket", "path", "region", "provider"]) {
    requireSafeToken(ls[field], `litestream.${field}`);
  }
  if (ls.path.startsWith("/") || /(^|\/)\.\.(\/|$)/.test(ls.path)) {
    throw new FailoverConfigError("CONFIG_INVALID", "litestream.path must be a relative path without '..'");
  }
  requireString(ls.endpoint, "litestream.endpoint");
  if (!ls.endpoint.startsWith("https://") || SHELL_META_RE.test(ls.endpoint)) {
    throw new FailoverConfigError("CONFIG_INVALID", "litestream.endpoint must be an https:// URL without whitespace");
  }
  try {
    const parsedUrl = new URL(ls.endpoint);
    if (parsedUrl.protocol !== "https:") throw new Error("not https");
  } catch {
    throw new FailoverConfigError("CONFIG_INVALID", "litestream.endpoint must be a valid https:// URL");
  }
  if (raw.primary.provider === ls.provider && raw.primary.region === ls.region) {
    throw new FailoverConfigError(
      "CONFIG_INVALID",
      "litestream storage must be in a different provider or region from primary",
    );
  }
  const retention = requireRetention(ls.retention ?? DEFAULT_RETENTION, "litestream.retention");
  const generation = ls.generation ?? 1;
  if (!Number.isInteger(generation) || generation < 1) {
    throw new FailoverConfigError("CONFIG_INVALID", "litestream.generation must be a positive integer");
  }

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
  if (ttl !== 60) {
    throw new FailoverConfigError("CONFIG_INVALID", "cloudflare.ttl must be 60");
  }
  if (cf.tokenFile !== undefined && cf.tokenFile !== null) {
    requireAbsolute(cf.tokenFile, "cloudflare.tokenFile");
  }
  if (cf.zoneId !== undefined && cf.zoneId !== null) {
    requireSafeToken(cf.zoneId, "cloudflare.zoneId");
  }

  return {
    ...raw,
    port,
    litestream: { ...ls, retention, generation },
    cloudflare: { ...cf, ttl },
  };
}

export function replicaPathForGeneration(basePath, generation = 1) {
  const clean = String(basePath).replace(/\/+$/, "");
  return generation <= 1 ? clean : `${clean}/gen-${generation}`;
}

export function recordPromotedGeneration(configPath, nextGeneration) {
  const abs = resolve(configPath);
  const parsed = JSON.parse(readFileSync(abs, "utf8"));
  parsed.litestream = { ...(parsed.litestream ?? {}), generation: nextGeneration };
  const tmp = `${abs}.tmp.${process.pid}.${Date.now()}`;
  try {
    writeFileSync(tmp, `${JSON.stringify(parsed, null, 2)}\n`, { mode: 0o600 });
    renameSync(tmp, abs);
  } catch (error) {
    try {
      rmSync(tmp, { force: true });
    } catch {
      // best effort cleanup
    }
    throw error;
  }
  return parsed;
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

function litestreamYml(config, host, generation = config.litestream.generation) {
  const ls = config.litestream;
  const replicaPath = replicaPathForGeneration(ls.path, generation);
  return [
    "# Rendered by scripts/relay-failover.mjs. Credentials come from /etc/ferryx/litestream.env",
    "# (LITESTREAM_ACCESS_KEY_ID, LITESTREAM_SECRET_ACCESS_KEY), never from this file.",
    "dbs:",
    `  - path: ${host.dataDir}/${DB_FILENAME}`,
    "    replicas:",
    "      - type: s3",
    `        bucket: ${ls.bucket}`,
    `        path: ${replicaPath}`,
    `        endpoint: ${ls.endpoint}`,
    `        region: ${ls.region}`,
    "        force-path-style: true",
    "        sync-interval: 1s",
    `        retention: ${ls.retention}`,
    "        retention-check-interval: 1h",
    "",
  ].join("\n");
}

function unitVars(config, host, extra = {}) {
  return {
    USER: host.user,
    DEPLOYMENT_MODE: config.deploymentMode,
    PUBLIC_HOSTNAME: config.publicHostname,
    DIRECT_HOSTNAME: host.directHostname,
    DATA_DIR: host.dataDir,
    RELAY_DATA_DIR: host.relayDataDir,
    TLS_CACHE_DIR: host.tlsCacheDir,
    BINARY: host.binary,
    PORT: config.port,
    ...extra,
  };
}

const run = (host, id, description, command, extra = {}) => ({ id, host, kind: "run", description, command, ...extra });
const file = (host, id, path, content, mode = "0644") => ({ id, host, kind: "file", description: `write ${path}`, path, mode, content });
const local = (id, description, command) => ({ id, host: "local", kind: "run", description, command });

/** Shell text: ends the step with a typed message. */
const refuse = (code, message) => `{ echo ${q(`${code}: ${message}`)} >&2; exit 1; }`;

/**
 * Every guard starts with this. A guard asks "is it there?", and without it a failing sudo or
 * systemd would answer "no" to a question that was never asked.
 */
const GUARD = `sudo true || ${refuse("SUDO_FAILED", "the ssh login cannot use sudo")}; `;

/** Shell condition: the unit is running or being restarted. */
const UNIT_ACTIVE =
  `unit_active() { state=$(sudo systemctl show -p ActiveState --value "$1") || ${refuse("SYSTEMD_FAILED", "cannot read the unit state")}; ` +
  'case "$state" in inactive|failed) return 1 ;; "") ' +
  `${refuse("SYSTEMD_FAILED", "cannot read the unit state")} ;; esac; }; `;

function localHealth(config, hostname, options = "-sf") {
  return `curl ${options} --max-time 5 --resolve ${q(`${hostname}:${config.port}:127.0.0.1`)} ${q(httpsUrl(hostname, config.port, "/healthz"))}`;
}

/** Shell condition: the host's Litestream config names the replica this failover config names. */
function namesReplica(config, host, fields = "- path|bucket|path|endpoint|region") {
  const lines = litestreamYml(config, host).split("\n").filter((line) => new RegExp(`^ +(${fields}):`).test(line));
  return lines.map((line) => `sudo grep -qxF -- ${q(line)} /etc/litestream.yml`).join(" && ");
}

/** Refuses unless `role`'s host is the one writer that this config describes. */
function verifyLivePrimary(id, config, role) {
  const host = config[role];
  return run(
    hostTarget(config, role),
    id,
    `${role} is the live primary: no standby marker, role=primary, and its Litestream config names the current replica generation`,
    GUARD +
      `if sudo test -e ${q(`${host.dataDir}/${STANDBY_MARKER}`)}; then ${refuse("NOT_LIVE_PRIMARY", `${role} carries ${STANDBY_MARKER}`)}; fi; ` +
      `${localHealth(config, config.publicHostname)} | grep -q '"role":"primary"' || ${refuse("NOT_LIVE_PRIMARY", `${role} does not answer role=primary`)}; ` +
      // Absent only before the first deploy-standby.
      `if sudo test -e /etc/litestream.yml; then ${namesReplica(config, host)} || ${refuse("NOT_LIVE_PRIMARY", `${role} replicates to another path than this config names; it was replaced by a promotion`)}; fi`,
  );
}

/** Host-side half of requireSafeDirectories: links could still lead a replaced directory elsewhere. */
function verifyReplacedDirs(id, target, host) {
  const dirs = REPLACED_DIR_FIELDS.map((field) => q(host[field])).join(" ");
  const others = [...HOST_PATH_FIELDS.filter((field) => !REPLACED_DIR_FIELDS.includes(field)).map((field) => host[field]), TLS_STAGED_DIR];
  return run(
    target,
    id,
    "the directories this tool replaces are real directories, reached without symbolic links, and hold no other configured path",
    GUARD +
      `for dir in ${dirs}; do ` +
      'path="$dir"; while [ "$path" != / ]; do if sudo test -L "$path"; then echo "DIRECTORY_UNSAFE: $path is a symbolic link" >&2; exit 1; fi; path=$(dirname "$path"); done; ' +
      'if sudo test -e "$dir" && ! sudo test -d "$dir"; then echo "DIRECTORY_UNSAFE: $dir is not a directory" >&2; exit 1; fi; ' +
      `for other in ${others.map(q).join(" ")}; do real=$(sudo readlink -f "$other"); [ -n "$real" ] || continue; ` +
      'case "$real/" in "$dir"/*) echo "DIRECTORY_UNSAFE: $other leads into $dir" >&2; exit 1 ;; esac; ' +
      'case "$dir/" in "$real"/*) echo "DIRECTORY_UNSAFE: $dir sits inside $other" >&2; exit 1 ;; esac; done; done',
  );
}

const withReplicaCredentials = (command) => `sudo sh -c ${q(`set -a && . /etc/ferryx/litestream.env && set +a && ${command}`)}`;
const backupStatus = (host, limit = "") => withReplicaCredentials(`/usr/local/bin/ferryx-backup-status.sh ${q(`${host.dataDir}/${DB_FILENAME}`)}${limit}`);

/** Asks whether `role`'s host runs commands over ssh, or whether ssh cannot even connect to it. */
const probe = (config, role) => ({
  id: `probe-${role}`,
  host: hostTarget(config, role),
  kind: "probe",
  role,
  description: `does the ${role} run commands over ssh, or can ssh not even connect to it`,
  command: `echo ${PROBE_TOKEN}`,
});

/** The other half of the proof that `role`'s host is off, seen from the other host. */
function verifySilent(config, role) {
  return run(
    hostTarget(config, role === "primary" ? "standby" : "primary"),
    `verify-${role}-silent`,
    `nothing accepts connections on the unreachable ${role}'s relay port, seen from the other host`,
    // A connect time of zero means that no TCP connection was made; a hung host has one.
    `connected=$(curl -sk -o /dev/null -w '%{time_connect}' --max-time 5 --resolve ${q(`${config.publicHostname}:${config.port}:${hostIp(config, role)}`)} ${q(httpsUrl(config.publicHostname, config.port, "/healthz"))}); ` +
      `[ "$connected" = 0.000000 ] || ${refuse(`${role.toUpperCase()}_NOT_PROVEN_OFF`, `the ${role} still accepts connections on the relay port`)}`,
    { when: `${role}-unreachable` },
  );
}

const bumpLeaseEpoch = (host) => `sudo -u ${q(host.user)} env FERRYX_ACCOUNT_DATA_DIR=${q(host.dataDir)} ${q(host.binary)} bump-lease-epoch`;
const recordGeneration = (generation, extra = {}) => ({
  id: "record-generation",
  host: "local",
  kind: "record",
  description: `record replica generation ${generation} in the failover config before anything replicates to it`,
  generation,
  ...extra,
});

/** Last, after DNS: a host that is lost before the promotion is complete must not start as a primary. */
const enablePromoted = (config) =>
  run(hostTarget(config, "standby"), "enable-promoted", "start the promoted units at boot from now on", "sudo systemctl enable litestream.service ferryx-relay.service");

function healthCheck(id, host, config, hostname, role) {
  const check = `${localHealth(config, hostname)} | grep -q '"role":"${role}"'`;
  return run(
    host,
    id,
    `direct-TLS /healthz on ${hostname} answers role=${role}`,
    `end=$(( $(date +%s) + 60 )); while :; do if ${check}; then exit 0; fi; if [ "$(date +%s)" -ge "$end" ]; then echo ${q(`health check timed out for ${hostname} (expected role=${role})`)} >&2; exit 1; fi; sleep 1; done`,
  );
}

function litestreamInstall(id, host, version) {
  let installCmd;
  if (version === PINNED_LITESTREAM_VERSION) {
    const shaAmd64 = PINNED_LITESTREAM_SHA256["linux-amd64"];
    const shaArm64 = PINNED_LITESTREAM_SHA256["linux-arm64"];
    installCmd =
      `(case "$(uname -m)" in ` +
      `x86_64|amd64) arch=linux-amd64; sha=${q(shaAmd64)} ;; ` +
      `aarch64|arm64) arch=linux-arm64; sha=${q(shaArm64)} ;; ` +
      `*) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;; esac; ` +
      `tgz=$(mktemp /tmp/litestream.XXXXXX.tar.gz); bin=$(mktemp -d /tmp/litestream-bin.XXXXXX); ` +
      `trap 'rm -rf "$tgz" "$bin"' EXIT; ` +
      `curl -fsSL -o "$tgz" "https://github.com/benbjohnson/litestream/releases/download/v${version}/litestream-v${version}-$arch.tar.gz" && ` +
      `echo "$sha  $tgz" | sha256sum -c - && ` +
      `tar -xz -C "$bin" -f "$tgz" litestream && ` +
      `sudo install -m 0755 "$bin/litestream" /usr/local/bin/litestream)`;
  } else {
    throw new FailoverConfigError(
      "CONFIG_INVALID",
      `litestream.version ${version} is not pinned (expected ${PINNED_LITESTREAM_VERSION})`,
    );
  }
  return run(
    host,
    id,
    `install litestream ${version}`,
    `command -v litestream >/dev/null && litestream version | grep -q ${q(`v${version}`)} || ${installCmd}`,
  );
}

/** The jobs a primary uses to push state to its standby; a fenced or demoted host must not run them. */
const STOP_STANDBY_SYNC =
  "for u in ferryx-machine-keys-sync ferryx-tls-stage-sync; do " +
  'sudo systemctl disable --now "$u.timer" 2>/dev/null || true; sudo systemctl stop "$u.service" 2>/dev/null || true; done; ';

/** Copies the primary's machine key registry to the standby once, as the sync timer does. */
const syncMachineKeys = (config) => {
  const { primary: p, standby: s } = config;
  const args = [p.relayDataDir, p.dataDir, hostTarget(config, "standby"), s.dataDir, s.relayDataDir, s.user];
  return `sudo /usr/local/bin/ferryx-machine-keys-sync.sh ${args.map((arg) => q(arg)).join(" ")}`;
};
/** The same for a primary that may have no registry, because no machine has enrolled yet. */
const syncMachineKeysIfAny = (config) =>
  `if sudo test -e ${q(`${config.primary.relayDataDir}/machine_keys.json`)}; then ${syncMachineKeys(config)}; fi`;

function dnsUpdateStep(config, role) {
  const ip = hostIp(config, role);
  return {
    id: "update-dns",
    host: "cloudflare",
    kind: "api",
    description: `point DNS-only A record ${config.publicHostname} -> ${ip} (TTL ${config.cloudflare.ttl})`,
    method: "PUT",
    lookupPath: `/zones/{zone_id}/dns_records?name=${encodeURIComponent(config.publicHostname)}`,
    path: "/zones/{zone_id}/dns_records/{record_id}",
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
  if (!config.standby.ssh || config.standby.ssh === HOST_PLACEHOLDER) {
    return "STANDBY_HOST_MISSING: the owner has not provided the standby's SSH host";
  }
  if (!config.standby.ip || config.standby.ip === IP_PLACEHOLDER) {
    return "STANDBY_HOST_MISSING: the owner has not provided the standby's IP address";
  }
  return null;
}

/** Tools the installed scripts and the promotion call on either host. */
const requireTools = (extra = "") =>
  `for tool in sqlite3 curl tar rsync sha256sum${extra}; do command -v "$tool" >/dev/null || { echo "TOOL_MISSING: install $tool on this host" >&2; exit 1; }; done; `;

/** No flag bypasses this: with the roles not swapped after a failover, the target is the live primary. */
function verifyDeployTarget(config) {
  const s = config.standby;
  const swap = "if a failover made this host the primary, swap primary and standby in the config";
  const answers = [config.publicHostname, s.directHostname].map((name) => `$(${localHealth(config, name, "-skf")} 2>/dev/null)`).join("");
  return run(
    hostTarget(config, "standby"),
    "verify-standby-target",
    "the target is not a primary: it does not answer role=primary, does not replicate, and has no account database or running relay without the standby marker",
    GUARD +
      UNIT_ACTIVE +
      requireTools() +
      `case "${answers}" in *'"role":"primary"'*) ${refuse("TARGET_IS_PRIMARY", `the target answers role=primary; ${swap}`)} ;; esac; ` +
      `if unit_active litestream.service; then ${refuse("TARGET_IS_PRIMARY", `the target replicates an account database; ${swap}`)}; fi; ` +
      `if ! sudo test -e ${q(`${s.dataDir}/${STANDBY_MARKER}`)}; then ` +
      `if sudo test -e ${q(`${s.dataDir}/${DB_FILENAME}`)}; then ${refuse("TARGET_IS_PRIMARY", `the target has an account database without ${STANDBY_MARKER}; ${swap}`)}; fi; ` +
      `if unit_active ferryx-relay.service; then ${refuse("TARGET_IS_PRIMARY", `the target runs a relay without ${STANDBY_MARKER}; ${swap}`)}; fi; fi`,
  );
}

/** A wrong path on the primary must stop the deployment, not become an empty copy on the standby. */
function verifyPrimaryPaths(config, newRelay) {
  const p = config.primary;
  const required = [`${p.dataDir}/${DB_FILENAME}`, `${p.dataDir}/account-signing-key.json`];
  const registry = `${p.relayDataDir}/machine_keys.json`;
  return run(
    hostTarget(config, "primary"),
    "verify-primary-paths",
    "the configured paths hold the running relay's data, and the tools are installed",
    GUARD +
      requireTools(" ssh") +
      `for file in ${required.map(q).join(" ")}; do sudo test -s "$file" || { echo "PRIMARY_PATH_WRONG: $file is missing or empty" >&2; exit 1; }; done; ` +
      `[ -n "$(sudo find ${q(p.tlsCacheDir)} -type f -print -quit)" ] || ${refuse("PRIMARY_PATH_WRONG", `${p.tlsCacheDir} holds no certificate`)}` +
      (newRelay
        ? ""
        : `; sudo test -s ${q(registry)} || ${refuse("MACHINE_KEYS_MISSING", `${registry} is missing or empty; correct primary.relayDataDir, or pass ${NEW_RELAY} if no machine has ever enrolled`)}`),
  );
}

/** The ELF header says what the file is; a macOS or wrong-architecture binary stops here. */
function verifyBinary(binary, target) {
  return local(
    "verify-binary",
    "the relay binary is a Linux executable for the standby's architecture",
    `file=${q(binary)}; header=$(od -An -v -tx1 -N20 "$file" | tr -d ' \\n'); host=$(ssh ${q(target)} 'uname -sm') || exit 1; ` +
      'case "$header" in 7f454c460201010[03]*) ;; *) echo "BINARY_MISMATCH: $file is not a 64-bit Linux executable (the standby is $host)" >&2; exit 1 ;; esac; ' +
      'case "$host/${header:36:4}" in "Linux x86_64/3e00"|"Linux aarch64/b700") ;; ' +
      '*) echo "BINARY_MISMATCH: $file does not run on the standby ($host)" >&2; exit 1 ;; esac',
  );
}

/**
 * Warm-standby deployment plus Litestream replication on the primary. `relayBin` installs a
 * prebuilt Linux binary instead of building one here.
 */
export function deployStandbyPlan(config, { relayBin = null, newRelay = false } = {}) {
  const s = config.standby;
  const p = config.primary;
  const sh = hostTarget(config, "standby");
  const ph = hostTarget(config, "primary");
  const vars = unitVars(config, s);
  const primarySyncVars = unitVars(config, p, {
    STANDBY_SSH: sh,
    STANDBY_DATA_DIR: s.dataDir,
    STANDBY_RELAY_DATA_DIR: s.relayDataDir,
    STANDBY_USER: s.user,
    TLS_STAGED_DIR,
  });
  const marker = `${s.dataDir}/${STANDBY_MARKER}`;
  const pushToStandby = `sudo rsync -a --rsync-path=${q("sudo rsync")} --chown=${q(`${s.user}:${s.user}`)}`;
  const enrollUrl = httpsUrl(s.directHostname, config.port, "/api/account/v1/machines/enroll");
  const binary = relayBin ?? "crates/ferryx-relay/target/release/ferryx-relay";
  return {
    command: "deploy-standby",
    publicHostname: config.publicHostname,
    blockedOn: standbyMissingReason(config),
    steps: [
      verifyDeployTarget(config),
      verifyLivePrimary("verify-primary-role", config, "primary"),
      verifyReplacedDirs("verify-standby-dirs", sh, s),
      verifyPrimaryPaths(config, newRelay),
      run(ph, "primary-secrets-present", "primary has the object-store credentials", "sudo test -s /etc/ferryx/litestream.env"),
      run(sh, "standby-secrets-present", "standby has the object-store credentials and relay env", "sudo test -s /etc/ferryx/litestream.env && sudo test -s /etc/ferryx/relay.env"),
      ...(relayBin
        ? []
        : [local("build-relay", "release-profile relay binary", "cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --bin ferryx-relay")]),
      verifyBinary(binary, sh),
      litestreamInstall("primary-install-litestream", ph, config.litestream.version),
      file(ph, "primary-litestream-config", "/etc/litestream.yml", litestreamYml(config, p)),
      file(ph, "primary-litestream-unit", "/etc/systemd/system/litestream.service", render(template("litestream.service"), unitVars(config, p))),
      file(ph, "primary-backup-status-script", "/usr/local/bin/ferryx-backup-status.sh", template("ferryx-backup-status.sh"), "0755"),
      file(ph, "primary-replica-compare-script", "/usr/local/bin/ferryx-replica-compare.sh", template("ferryx-replica-compare.sh"), "0755"),
      file(ph, "primary-backup-status-unit", "/etc/systemd/system/ferryx-backup-status.service", render(template("ferryx-backup-status.service"), primarySyncVars)),
      file(ph, "primary-backup-status-timer", "/etc/systemd/system/ferryx-backup-status.timer", template("ferryx-backup-status.timer")),
      file(ph, "primary-machine-keys-sync-script", "/usr/local/bin/ferryx-machine-keys-sync.sh", template("ferryx-machine-keys-sync.sh"), "0755"),
      file(ph, "primary-machine-keys-sync-unit", "/etc/systemd/system/ferryx-machine-keys-sync.service", render(template("ferryx-machine-keys-sync.service"), primarySyncVars)),
      file(ph, "primary-machine-keys-sync-timer", "/etc/systemd/system/ferryx-machine-keys-sync.timer", template("ferryx-machine-keys-sync.timer")),
      file(ph, "primary-tls-stage-sync-script", "/usr/local/bin/ferryx-tls-stage-sync.sh", template("ferryx-tls-stage-sync.sh"), "0755"),
      file(ph, "primary-tls-stage-sync-unit", "/etc/systemd/system/ferryx-tls-stage-sync.service", render(template("ferryx-tls-stage-sync.service"), primarySyncVars)),
      file(ph, "primary-tls-stage-sync-timer", "/etc/systemd/system/ferryx-tls-stage-sync.timer", template("ferryx-tls-stage-sync.timer")),
      run(ph, "primary-replicate", "start replicating the primary account database", "sudo systemctl daemon-reload && sudo systemctl enable litestream.service ferryx-backup-status.timer && sudo systemctl restart litestream.service ferryx-backup-status.timer"),
      run(
        ph,
        "primary-replica-exists",
        "the replica has a generation",
        withReplicaCredentials(`end=$(( $(date +%s) + 60 )); while :; do if out=$(litestream generations -config /etc/litestream.yml ${q(`${p.dataDir}/${DB_FILENAME}`)} 2>&1) && printf '%s\\n' "$out" | grep -qE '^[[:space:]]*[^[:space:]]+[[:space:]]+[0-9a-f]{8,}'; then exit 0; fi; if [ "$(date +%s)" -ge "$end" ]; then echo "no litestream generation found: $out" >&2; exit 1; fi; sleep 1; done`),
      ),
      run(
        sh,
        "standby-user-and-dirs",
        "service user, private data directories, and root-only TLS staging directory",
        `id -u ${q(s.user)} >/dev/null 2>&1 || sudo useradd -r -s /usr/sbin/nologin -d /var/lib/ferryx ${q(s.user)}; ` +
          `sudo install -d -m 0700 -o ${q(s.user)} -g ${q(s.user)} ${q(s.dataDir)} ${q(s.relayDataDir)} ${q(s.tlsCacheDir)} && ` +
          `sudo install -d -m 0755 -o root -g root /etc/systemd/system/ferryx-relay.service.d && ` +
          `sudo install -d -m 0700 -o root -g root ${q(TLS_STAGED_DIR)}`,
      ),
      run(sh, "standby-marker", "mark the data directory read-only before any database exists", `sudo -u ${q(s.user)} touch ${q(marker)}`),
      run(ph, "copy-signing-key", "same account signing key, so grants verify on both hosts", `${pushToStandby} ${q(`${p.dataDir}/account-signing-key.json`)} ${q(`${sh}:${s.dataDir}/account-signing-key.json`)}`),
      run(
        ph,
        "copy-relay-keys",
        newRelay ? "same durable machine key registry; a new relay may not have one yet" : "same durable machine key registry",
        newRelay ? syncMachineKeysIfAny(config) : syncMachineKeys(config),
      ),
      run(
        ph,
        "copy-tls-cache",
        "stage the primary's canonical TLS cache atomically as root-only 0700 on the standby; installed only at promotion",
        `sudo /usr/local/bin/ferryx-tls-stage-sync.sh ${q(p.tlsCacheDir)} ${q(p.dataDir)} ${q(sh)} ${q(TLS_STAGED_DIR)}`,
      ),
      run(
        ph,
        "primary-sync-timers",
        "enable scheduled 60s machine_keys.json atomic sync and periodic staged TLS cache refresh",
        "sudo systemctl daemon-reload && sudo systemctl enable ferryx-machine-keys-sync.timer ferryx-tls-stage-sync.timer && sudo systemctl restart ferryx-machine-keys-sync.timer ferryx-tls-stage-sync.timer",
      ),
      local("copy-binary", "ship the release binary", `scp ${q(binary)} ${q(`${sh}:/tmp/ferryx-relay`)}`),
      run(
        sh,
        "install-binary",
        "install the relay binary once it has proven to start on this host",
        // An unknown argument makes the binary answer without touching any store.
        `sudo install -m 0755 /tmp/ferryx-relay ${q(`${s.binary}.new`)} && ` +
          `case "$(${q(`${s.binary}.new`)} bump-lease-epoch --probe 2>&1)" in *'unrecognized argument: --probe'*) ;; *) sudo rm -f ${q(`${s.binary}.new`)}; ${refuse("BINARY_MISMATCH", "the relay binary does not start on this host")} ;; esac && ` +
          `sudo mv -f ${q(`${s.binary}.new`)} ${q(s.binary)}`,
      ),
      litestreamInstall("standby-install-litestream", sh, config.litestream.version),
      file(sh, "standby-litestream-config", "/etc/litestream.yml", litestreamYml(config, s)),
      file(sh, "standby-restore-script", "/usr/local/bin/ferryx-standby-restore.sh", template("ferryx-standby-restore.sh"), "0755"),
      file(sh, "standby-backup-status-script", "/usr/local/bin/ferryx-backup-status.sh", template("ferryx-backup-status.sh"), "0755"),
      file(sh, "standby-replica-compare-script", "/usr/local/bin/ferryx-replica-compare.sh", template("ferryx-replica-compare.sh"), "0755"),
      file(sh, "standby-relay-unit", "/etc/systemd/system/ferryx-relay.service", render(template("ferryx-relay.service"), vars)),
      file(sh, "standby-relay-dropin", "/etc/systemd/system/ferryx-relay.service.d/standby.conf", render(template("standby.conf"), vars)),
      file(sh, "standby-restore-unit", "/etc/systemd/system/ferryx-standby-restore.service", render(template("ferryx-standby-restore.service"), vars)),
      file(sh, "standby-restore-timer", "/etc/systemd/system/ferryx-standby-restore.timer", template("ferryx-standby-restore.timer")),
      file(sh, "standby-backup-status-unit", "/etc/systemd/system/ferryx-backup-status.service", render(template("ferryx-backup-status.service"), vars)),
      file(sh, "standby-backup-status-timer", "/etc/systemd/system/ferryx-backup-status.timer", template("ferryx-backup-status.timer")),
      file(sh, "standby-litestream-unit", "/etc/systemd/system/litestream.service", render(template("litestream.service"), vars)),
      run(sh, "standby-first-restore", "restore the primary's database into the read-only data dir", "sudo systemctl daemon-reload && sudo systemctl start ferryx-standby-restore.service"),
      run(
        sh,
        "standby-start",
        "start the relay, the restore timer, and backup-status timer; the standby never replicates",
        "sudo systemctl disable --now litestream.service && " +
          "sudo systemctl enable ferryx-relay.service ferryx-standby-restore.timer ferryx-backup-status.timer && " +
          "sudo systemctl restart ferryx-relay.service ferryx-standby-restore.timer ferryx-backup-status.timer",
      ),
      healthCheck("standby-health", sh, config, s.directHostname, "standby"),
      run(
        sh,
        "standby-refuses-writes",
        "an enrollment against the standby gets the typed read-only error",
        `curl -s --max-time 5 --resolve ${q(`${s.directHostname}:${config.port}:127.0.0.1`)} -X POST -H 'content-type: application/json' -d '{}' ${q(enrollUrl)} | grep -q ACCOUNT_STORE_READ_ONLY`,
      ),
    ],
  };
}

/**
 * D13 Failover:
 *   verify standby role, staged TLS and TLS target -> probe the old primary ->
 *   (answers) verify replication -> copy the machine keys -> fence -> prove its last write is
 *   replicated -> copy the machine keys again, or
 *   (never connected) confirm it is silent -> read the replica's age ->
 *   stop -> restore -> remove marker -> bump epoch -> install TLS -> advance replica
 *   generation -> start -> health -> DNS -> start at boot.
 *
 * Steps with `when` run only for that answer of the probe (see applyPlan).
 * Advancing to a new Litestream replica generation (`gen-N+1`) ensures an un-disabled old
 * primary that boots later after `--confirm-power-off` can never write into the live replica.
 * The DNS-only A record updates only after the promoted relay answers role=primary over TLS
 * via `curl --resolve`.
 */
export function promoteStandbyPlan(config) {
  const s = config.standby;
  const p = config.primary;
  const sh = hostTarget(config, "standby");
  const ph = hostTarget(config, "primary");
  const whenReachable = { when: "primary-reachable" };
  const whenUnreachable = { when: "primary-unreachable" };
  const standbyMarker = `${s.dataDir}/${STANDBY_MARKER}`;
  const nextGeneration = config.litestream.generation + 1;
  const nextReplicaPath = replicaPathForGeneration(config.litestream.path, nextGeneration);
  return {
    command: "promote-standby",
    publicHostname: config.publicHostname,
    blockedOn: standbyMissingReason(config),
    nextReplicaGeneration: nextGeneration,
    nextReplicaPath,
    steps: [
      run(
        sh,
        "verify-standby-role",
        "confirm the promotion target is a warm standby (not already role=primary; swap primary and standby in config before failback)",
        `sudo test -f ${q(standbyMarker)} || { echo "promotion target is missing ${STANDBY_MARKER}; swap primary and standby in config before failback" >&2; exit 1; }; ` +
          `if body=$(${localHealth(config, s.directHostname)} 2>/dev/null); then echo "$body" | grep -q '"role":"standby"' || { echo "promotion target is not role=standby ($body); swap primary and standby in config before failback" >&2; exit 1; }; elif sudo systemctl is-active --quiet ferryx-relay.service; then echo "promotion target relay is active but /healthz failed" >&2; exit 1; fi`,
      ),
      run(
        sh,
        "verify-tls-cache",
        "verify the staged canonical TLS cache exists and is non-empty before anything is stopped",
        `sudo test -d ${q(TLS_STAGED_DIR)} && found=$(sudo find ${q(TLS_STAGED_DIR)} -mindepth 1 -maxdepth 1 -print -quit) && [ -n "$found" ]`,
      ),
      verifyReplacedDirs("verify-standby-dirs", sh, s),
      // An interrupted promotion can leave the next generation's path here.
      file(sh, "standby-litestream-config", "/etc/litestream.yml", litestreamYml(config, s)),
      probe(config, "primary"),
      run(
        ph,
        "verify-replication",
        "the old primary replicates to the replica this config names, and is at most 30 s behind, before anything is stopped",
        GUARD +
          requireTools() +
          `if sudo test -e ${q(`${p.dataDir}/${STANDBY_MARKER}`)}; then ${refuse("PRIMARY_IS_STANDBY", "the configured primary is a standby; swap primary and standby in the config")}; fi; ` +
          `${namesReplica(config, p)} || ${refuse("REPLICA_MISMATCH", "the primary's /etc/litestream.yml names another replica than this config")}; ` +
          backupStatus(p, " 30"),
        whenReachable,
      ),
      run(
        ph,
        "sync-machine-keys",
        "copy the machine key registry to the standby, so that a copy that cannot work stops the promotion before anything is stopped",
        GUARD + syncMachineKeysIfAny(config),
        whenReachable,
      ),
      run(
        ph,
        "fence-primary",
        "stop the old primary's relay, then its replicator so the last writes are shipped, and verify that both are stopped and nothing answers on the relay port",
        GUARD +
          UNIT_ACTIVE +
          STOP_STANDBY_SYNC +
          "sudo systemctl disable --now ferryx-relay.service && sudo systemctl disable --now litestream.service || exit 1; " +
          'for unit in ferryx-relay.service litestream.service; do if unit_active "$unit"; then echo "$unit is still $state" >&2; exit 1; fi; done; ' +
          `${localHealth(config, config.publicHostname, "-sk -o /dev/null")}; [ $? -eq 7 ] || { echo "something still answers on the relay port" >&2; exit 1; }`,
        whenReachable,
      ),
      run(
        ph,
        "prove-last-write",
        "restore the replica on the stopped primary and compare it with the stopped database",
        withReplicaCredentials(`/usr/local/bin/ferryx-replica-compare.sh ${q(`${p.dataDir}/${DB_FILENAME}`)}`),
        whenReachable,
      ),
      run(
        ph,
        "final-machine-keys",
        "copy the stopped relay's machine key registry, with every key it accepted since the last copy, while the standby still carries its marker",
        GUARD + syncMachineKeysIfAny(config),
        whenReachable,
      ),
      verifySilent(config, "primary"),
      run(sh, "replica-age", "how old the newest replicated write is", backupStatus(s), whenUnreachable),
      run(sh, "stop-restore-timer", "stop refreshing from the replica", "sudo systemctl disable --now ferryx-standby-restore.timer"),
      run(sh, "stop-relay", "stop the standby relay before final restore and marker removal, and keep it from starting at boot", "sudo systemctl disable --now ferryx-relay.service"),
      run(
        sh,
        "final-restore",
        "stop any in-flight restore job, then restore the newest replicated state while standby.readonly is still present",
        "sudo systemctl stop ferryx-standby-restore.service && sudo systemctl start ferryx-standby-restore.service && " +
          `sudo test -s ${q(`${s.dataDir}/${DB_FILENAME}`)}`,
      ),
      run(sh, "remove-marker", "the standby becomes the only writable account database", `sudo rm -f ${q(standbyMarker)}`),
      run(
        sh,
        "bump-lease-epoch",
        "every supervisor lease fence and route epoch from here on is above any epoch the old primary issued",
        bumpLeaseEpoch(s),
      ),
      run(
        sh,
        "install-tls-cache",
        "install the staged canonical TLS cache and drop standby.conf so the relay serves the public hostname",
        `sudo test -d ${q(TLS_STAGED_DIR)} && ` +
          `sudo rm -rf ${q(s.tlsCacheDir)} && ` +
          `sudo install -d -m 0700 -o ${q(s.user)} -g ${q(s.user)} ${q(s.tlsCacheDir)} && ` +
          `sudo cp -a ${q(`${TLS_STAGED_DIR}/.`)} ${q(`${s.tlsCacheDir}/`)} && ` +
          `sudo chown -R ${q(`${s.user}:${s.user}`)} ${q(s.tlsCacheDir)} && ` +
          `sudo chmod 700 ${q(s.tlsCacheDir)} && ` +
          `sudo rm -f /etc/systemd/system/ferryx-relay.service.d/standby.conf && ` +
          `sudo systemctl daemon-reload`,
      ),
      file(sh, "promoted-litestream-config", "/etc/litestream.yml", litestreamYml(config, s, nextGeneration)),
      recordGeneration(nextGeneration),
      run(
        sh,
        "start-replication",
        `start Litestream replication on generation ${nextGeneration} (${nextReplicaPath}) and the promoted relay`,
        "sudo systemctl restart litestream.service ferryx-relay.service",
      ),
      healthCheck("promoted-health", sh, config, config.publicHostname, "primary"),
      dnsUpdateStep(config, "standby"),
      enablePromoted(config),
    ],
  };
}

/**
 * Cancels a promotion that stopped after the fence: the old primary serves and replicates again.
 * A standby that answers is always asked. It refuses once it lost its marker or the replica generation
 * moved on, because from then on it may hold writes that the old primary does not have.
 *
 * A standby that is proven off (see classifyProbe) and confirmed with `--confirm-standby-off` cannot
 * be asked. DNS then shows that no client was sent to it. The old primary continues on a replica
 * generation that nobody has used (the next one may have reached the standby without being
 * recorded), and in a lease epoch above the one the standby may have started.
 */
export function resumePrimaryPlan(config) {
  const s = config.standby;
  const p = config.primary;
  const sh = hostTarget(config, "standby");
  const ph = hostTarget(config, "primary");
  const promoted = "the standby has been promoted; finish the promotion instead";
  const whenAnswers = { when: "standby-reachable" };
  const whenLost = { when: "standby-unreachable" };
  const unusedGeneration = config.litestream.generation + 2;
  const notDemoted = `if sudo test -e ${q(`${p.dataDir}/${STANDBY_MARKER}`)}; then ${refuse("PRIMARY_IS_STANDBY", "the configured primary is a standby; swap primary and standby in the config if their roles changed")}; fi; `;
  const replicaPattern = replicaPathForGeneration(config.litestream.path).replace(/[.+^]/g, "\\$&");
  return {
    command: "resume-primary",
    publicHostname: config.publicHostname,
    blockedOn: standbyMissingReason(config),
    steps: [
      probe(config, "standby"),
      run(
        sh,
        "verify-standby-not-promoted",
        "the standby still carries its marker, does not replicate and does not answer role=primary",
        GUARD +
          UNIT_ACTIVE +
          `sudo test -f ${q(`${s.dataDir}/${STANDBY_MARKER}`)} || ${refuse("STANDBY_PROMOTED", promoted)}; ` +
          `if unit_active litestream.service; then ${refuse("STANDBY_PROMOTED", promoted)}; fi; ` +
          `case "$(${localHealth(config, config.publicHostname, "-skf")} 2>/dev/null)$(${localHealth(config, s.directHostname, "-skf")} 2>/dev/null)" in *'"role":"primary"'*) ${refuse("STANDBY_PROMOTED", promoted)} ;; esac`,
        whenAnswers,
      ),
      verifySilent(config, "standby"),
      {
        id: "verify-dns-primary",
        host: "cloudflare",
        kind: "dns-check",
        description: `${config.publicHostname} still points at the old primary (${p.ip}), so no client was sent to the standby`,
        address: p.ip,
        ...whenLost,
      },
      run(
        ph,
        "verify-primary-not-replaced",
        "the old primary was never demoted and still names the current replica generation",
        GUARD +
          notDemoted +
          `${namesReplica(config, p)} || ${refuse("STANDBY_PROMOTED", "the replica generation moved on; finish the promotion instead")}`,
        whenAnswers,
      ),
      run(
        ph,
        "verify-primary-replica",
        "the old primary was never demoted and replicates to this config's replica, in no newer generation than the config knows",
        GUARD +
          notDemoted +
          `${namesReplica(config, p, "- path|bucket|endpoint|region")} || ${refuse("REPLICA_MISMATCH", "the primary's /etc/litestream.yml names another replica than this config")}; ` +
          `found=$(sudo sed -nE ${q(`s#^        path: ${replicaPattern}(/gen-([0-9]+))?$#generation \\2#p`)} /etc/litestream.yml); ` +
          `[ -n "$found" ] || ${refuse("REPLICA_MISMATCH", "the primary's /etc/litestream.yml names another replica path than this config")}; ` +
          `found=\${found#generation }; [ "\${found:-1}" -le ${config.litestream.generation} ] || ${refuse("CONFIG_OUTDATED", "the primary already uses a newer replica generation than this config names; use the current failover config")}`,
        whenLost,
      ),
      run(
        ph,
        "raise-lease-epoch",
        "stop the relay and its replicator if they run, and raise the lease epoch twice: the standby may have raised its own copy once",
        `sudo systemctl stop ferryx-relay.service litestream.service && ${bumpLeaseEpoch(p)} && ${bumpLeaseEpoch(p)}`,
        whenLost,
      ),
      recordGeneration(unusedGeneration, whenLost),
      { ...file(ph, "resumed-litestream-config", "/etc/litestream.yml", litestreamYml(config, p, unusedGeneration)), ...whenLost },
      run(
        ph,
        "resume-primary",
        "enable and start the relay, its replicator and the sync timers again",
        "sudo systemctl enable --now litestream.service ferryx-relay.service ferryx-machine-keys-sync.timer ferryx-tls-stage-sync.timer",
      ),
      healthCheck("resumed-health", ph, config, config.publicHostname, "primary"),
      { ...file(sh, "standby-litestream-config", "/etc/litestream.yml", litestreamYml(config, s)), ...whenAnswers },
      { ...file(sh, "standby-relay-dropin", "/etc/systemd/system/ferryx-relay.service.d/standby.conf", render(template("standby.conf"), unitVars(config, s))), ...whenAnswers },
      run(
        sh,
        "resume-standby",
        "the standby serves its own hostname and follows the replica again",
        "sudo systemctl daemon-reload && sudo systemctl enable ferryx-relay.service ferryx-standby-restore.timer && sudo systemctl restart ferryx-relay.service ferryx-standby-restore.timer",
        whenAnswers,
      ),
      { ...healthCheck("standby-health", sh, config, s.directHostname, "standby"), ...whenAnswers },
    ],
  };
}

/**
 * Turns a host back into a read-only standby (after a failback, or the old primary rejoining).
 * Its database is replaced by the replica, so the other host must be the live primary first.
 */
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
    blockedOn: standbyMissingReason(config),
    steps: [
      verifyLivePrimary("verify-other-primary", config, role === "primary" ? "standby" : "primary"),
      run(
        target,
        "stop-replication",
        "a standby never replicates or pushes standby state",
        `${STOP_STANDBY_SYNC}sudo systemctl disable --now litestream.service`,
      ),
      run(target, "add-marker", "refuse account writes from here on", `sudo -u ${q(host.user)} touch ${q(`${host.dataDir}/${STANDBY_MARKER}`)}`),
      file(target, "demote-litestream-config", "/etc/litestream.yml", litestreamYml(config, host)),
      file(target, "restore-script", "/usr/local/bin/ferryx-standby-restore.sh", template("ferryx-standby-restore.sh"), "0755"),
      file(target, "backup-status-script", "/usr/local/bin/ferryx-backup-status.sh", template("ferryx-backup-status.sh"), "0755"),
      file(target, "replica-compare-script", "/usr/local/bin/ferryx-replica-compare.sh", template("ferryx-replica-compare.sh"), "0755"),
      file(target, "relay-unit", "/etc/systemd/system/ferryx-relay.service", render(template("ferryx-relay.service"), vars)),
      file(target, "relay-dropin", "/etc/systemd/system/ferryx-relay.service.d/standby.conf", render(template("standby.conf"), vars)),
      file(target, "restore-unit", "/etc/systemd/system/ferryx-standby-restore.service", render(template("ferryx-standby-restore.service"), vars)),
      file(target, "restore-timer", "/etc/systemd/system/ferryx-standby-restore.timer", template("ferryx-standby-restore.timer")),
      file(target, "backup-status-unit", "/etc/systemd/system/ferryx-backup-status.service", render(template("ferryx-backup-status.service"), vars)),
      file(target, "backup-status-timer", "/etc/systemd/system/ferryx-backup-status.timer", template("ferryx-backup-status.timer")),
      run(
        target,
        "start-restore",
        "follow the new primary's replica",
        "sudo systemctl daemon-reload && sudo systemctl enable ferryx-relay.service ferryx-standby-restore.timer ferryx-backup-status.timer && sudo systemctl restart ferryx-relay.service ferryx-standby-restore.timer ferryx-backup-status.timer",
      ),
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
    steps: [
      verifyLivePrimary("verify-dns-target", config, role),
      dnsUpdateStep(config, role),
      // Also finishes a promotion that stopped after its relay started.
      ...(role === "standby" ? [enablePromoted(config)] : []),
    ],
  };
}

/** Read-only: runs the primary's own check, the one its systemd timer runs. */
export function backupStatusPlan(config) {
  return {
    command: "backup-status",
    publicHostname: config.publicHostname,
    blockedOn: null,
    steps: [
      run(
        hostTarget(config, "primary"),
        "backup-status",
        "report the newest Litestream replica time; fails when it is missing or more than 120 s behind the database",
        backupStatus(config.primary),
      ),
    ],
  };
}

export function planFor(command, config, arg, deployOptions) {
  if (arg !== undefined && !["demote", "dns"].includes(command)) {
    throw new FailoverConfigError("USAGE", `${command} takes no argument`);
  }
  switch (command) {
    case "deploy-standby":
      return deployStandbyPlan(config, deployOptions);
    case "promote-standby":
      return promoteStandbyPlan(config);
    case "resume-primary":
      return resumePrimaryPlan(config);
    case "demote":
      return demotePlan(config, arg);
    case "dns":
      return dnsPlan(config, arg);
    case "backup-status":
      return backupStatusPlan(config);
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

const cloudflareUnavailable = (reason) =>
  new Error(
    `CLOUDFLARE_UNAVAILABLE: the Cloudflare API did not answer the request (${reason}). Retry when it does; "Cloudflare cannot be reached" in docs/relay-failover.md covers a long outage`,
  );

async function cfRequest(apiBase, token, method, path, body) {
  let response;
  let rawText;
  try {
    response = await fetch(`${apiBase}${path}`, {
      method,
      headers: {
        authorization: `Bearer ${token}`,
        "content-type": "application/json",
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(CLOUDFLARE_TIMEOUT_MS),
    });
    rawText = await response.text();
  } catch (error) {
    throw cloudflareUnavailable(redactToken(error.message, token));
  }
  let parsed = null;
  try {
    parsed = rawText ? JSON.parse(rawText) : null;
  } catch {
    parsed = rawText;
  }
  if (!response.ok || !parsed?.success) {
    const detail = typeof parsed === "object" && parsed !== null ? JSON.stringify(parsed.errors ?? parsed) : String(parsed);
    const failure = `HTTP ${response.status}: ${redactToken(detail, token)}`;
    throw response.status >= 500 ? cloudflareUnavailable(failure) : new Error(failure);
  }
  return parsed;
}

export function inspectDnsRecords(records, hostname) {
  const target = hostname.toLowerCase();
  const matching = (Array.isArray(records) ? records : []).filter((r) => r && typeof r.name === "string" && r.name.toLowerCase() === target);
  const aRecords = matching.filter((r) => r.type === "A");
  const aaaaRecords = matching.filter((r) => r.type === "AAAA");
  const cnameRecords = matching.filter((r) => r.type === "CNAME");
  if (cnameRecords.length > 0 || aaaaRecords.length > 0 || aRecords.length !== 1) {
    throw new Error(
      `DNS_RECORD_SET_INVALID: expected exactly one A record and no AAAA/CNAME for ${hostname}, ` +
        `got A=${aRecords.length} AAAA=${aaaaRecords.length} CNAME=${cnameRecords.length}`,
    );
  }
  return aRecords[0];
}

export async function verifyDnsPreflight(config, { env = process.env } = {}) {
  const { token, zoneId, apiBase } = resolveCloudflareAuth(config, env);
  const lookupPath = `/zones/${encodeURIComponent(zoneId)}/dns_records?name=${encodeURIComponent(config.publicHostname)}`;
  let listed;
  try {
    listed = await cfRequest(apiBase, token, "GET", lookupPath);
  } catch (error) {
    throw new Error(`preflight-dns lookup failed: ${redactToken(error.message, token)}`);
  }
  return inspectDnsRecords(listed.result, config.publicHostname);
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
  const existing = inspectDnsRecords(listed.result, step.body.name);
  const targetPath = step.path
    .replace("{zone_id}", encodeURIComponent(zoneId))
    .replace("{record_id}", encodeURIComponent(existing.id));
  let updated;
  try {
    updated = await cfRequest(apiBase, token, step.method, targetPath, step.body);
  } catch (error) {
    throw new Error(`${step.id} update failed: ${redactToken(error.message, token)}`);
  }
  let verifiedList;
  try {
    verifiedList = await cfRequest(apiBase, token, "GET", lookupPath);
  } catch (error) {
    throw new Error(`${step.id} read-back verify failed: ${redactToken(error.message, token)}`);
  }
  const verified = inspectDnsRecords(verifiedList.result, step.body.name);
  if (verified.content !== step.body.content || verified.ttl !== step.body.ttl || Boolean(verified.proxied) !== step.body.proxied) {
    throw new Error(
      `DNS_VERIFY_FAILED: read-back for ${step.body.name} returned content=${verified.content} ttl=${verified.ttl} proxied=${verified.proxied}`,
    );
  }
  console.error(
    `[${step.id}] updated A record ${step.body.name} -> ${step.body.content} (ttl=${step.body.ttl}, proxied=${step.body.proxied})`,
  );
  return updated;
}

function exec(cmd, args, { input } = {}) {
  return new Promise((resolvePromise, reject) => {
    const child = spawn(cmd, args, { stdio: ["pipe", "pipe", "inherit"] });
    let out = "";
    child.stdout.on("data", (chunk) => {
      out += chunk;
      process.stdout.write(chunk);
    });
    child.on("error", reject);
    child.on("close", (code) => {
      if (code === 0) resolvePromise({ code, out });
      else reject(new Error(`${cmd} ${args[0]} exited ${code}`));
    });
    child.stdin.end(input ?? "");
  });
}

function execStep(step) {
  if (step.kind === "probe") return execProbe(step);
  if (step.kind === "file") {
    const script = `sudo install -d $(dirname ${q(step.path)}) && sudo tee ${q(step.path)} >/dev/null && sudo chmod ${step.mode} ${q(step.path)}`;
    return exec("ssh", [step.host, script], { input: step.content });
  }
  if (step.host === "local") return exec("bash", ["-c", step.command]);
  return exec("ssh", [step.host, step.command]);
}

/**
 * Its own connection attempt, never a multiplexed one that may outlive the host. `-v` makes ssh
 * say how far it got: exit code 255 alone also means a lost connection or a remote exit 255.
 */
function execProbe(step) {
  return new Promise((resolvePromise, reject) => {
    const options = ["-v", "-o", "ControlMaster=no", "-o", "ControlPath=none", "-o", "ConnectTimeout=10"];
    const child = spawn("ssh", [...options, step.host, step.command], {
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, LC_ALL: "C" },
    });
    let out = "";
    let err = "";
    child.stdout.on("data", (chunk) => (out += chunk));
    child.stderr.on("data", (chunk) => (err += chunk));
    child.on("error", reject);
    child.on("close", (code) => resolvePromise({ code, out, err }));
  });
}

/**
 * "reachable": the host ran the command. "unreachable": every connection attempt ended without
 * any answer from the host. Everything else is "unproven": a refused connection, a failed login or
 * host key, a dropped session or a proxy all leave open that the host is up and serving.
 */
export function classifyProbe({ code, out = "", err = "" }) {
  if (out.split("\n").some((line) => line.trim() === PROBE_TOKEN)) return "reachable";
  if (code !== 255 || /connection established|proxy|permission denied|host key/i.test(err)) return "unproven";
  const attempts = [...err.matchAll(/connect to (?:address|host) .* port \d+: (.*)/g)].map((match) => match[1].trim());
  const silent = /^(connection timed out|operation timed out|no route to host|network is unreachable|host is down)$/i;
  return attempts.length > 0 && attempts.every((reason) => silent.test(reason)) ? "unreachable" : "unproven";
}

/** Decides what a probe allows; `commands` holds the exact command lines to print. */
function acceptProbe(role, result, confirmed, commands) {
  const answer = classifyProbe(result);
  const primary = role === "primary";
  const name = primary ? "the old primary" : "the standby";
  const flag = primary ? CONFIRM_POWER_OFF : CONFIRM_STANDBY_OFF;
  const retry = primary ? commands.promotePoweredOff : commands.resumeLost;
  if (answer === "reachable") {
    if (confirmed) console.error(`${name} answers over ssh, so ${flag} does not apply; it will be ${primary ? "fenced" : "asked"}`);
    return answer;
  }
  const said = result.err?.split("\n").filter((line) => line && !line.startsWith("debug") && !line.startsWith("OpenSSH_")).join("; ");
  if (answer === "unproven") {
    throw new Error(
      `${role.toUpperCase()}_NOT_PROVEN_OFF: ssh to ${name} failed (exit ${result.code}), but not by failing to connect: ${said}. ` +
        `The host may still serve and write, so ${flag} is not accepted. Restore ssh access and rerun, or power the host off, confirm it is off, and run: ${retry}`,
    );
  }
  if (!confirmed) {
    throw new Error(
      `${primary ? "FENCE_FAILED" : "STANDBY_UNREACHABLE"}: ${name} cannot be reached (${said}); it may still serve and write. ` +
        `Power it off in the provider console, confirm it is off, and run: ${retry}`,
    );
  }
  console.error(`${name} cannot be reached (${said}); the confirmed provider power-off counts as its fence`);
  return answer;
}

function acceptReplicaAge({ out = "" }, acceptStaleReplica, commands) {
  const [, at, seconds] = out.match(/\bnewest_replica_at=(\S+) age_seconds=(\d+)/) ?? [];
  if (at === undefined) throw new Error("REPLICA_AGE_UNKNOWN: the standby did not report the replica's age");
  const age = Number(seconds);
  const loss = `the newest replicated write is from ${at} (${age} s ago). Compare that time with when the outage began: writes the old primary accepted in between are lost`;
  console.error(loss);
  if (age > MAX_REPLICA_AGE_SECS && !acceptStaleReplica) {
    throw new Error(
      `REPLICA_TOO_OLD: ${loss}. The limit is ${MAX_REPLICA_AGE_SECS} s, counted from now, so the outage itself and idle time count too. ` +
        `Nothing was promoted. Start the old primary to keep its writes, or accept the loss with: ${commands.promoteStale}`,
    );
  }
}

/** DNS is the only record of whether clients were sent to a standby that cannot be asked. */
function acceptDnsRecord(step, record, config) {
  if (record.content === step.address) return;
  const seen = record.content === config.standby.ip ? "the standby, so it may have accepted writes that the old primary does not have" : "neither host";
  throw new Error(
    `DNS_NOT_AT_PRIMARY: ${config.publicHostname} points at ${record.content}, ${seen}. Nothing was started. Follow the manual procedure "The standby was lost after DNS moved" in docs/relay-failover.md`,
  );
}

/** The command lines that failure messages name, for this config file. */
function commandLines(config, configPath, { confirmPowerOff = false, acceptStaleReplica = false } = {}) {
  const file = configPath ?? "<file>";
  const line = (args) => `bun scripts/relay-failover.mjs ${args} --config ${/^[\w./<>-]+$/.test(file) ? file : q(file)} --apply`;
  const s = config.standby;
  const onStandby = (command) => `ssh ${hostTarget(config, "standby")} ${q(command)}`;
  const flags = `${confirmPowerOff ? ` ${CONFIRM_POWER_OFF}` : ""}${acceptStaleReplica ? ` ${ACCEPT_STALE_REPLICA}` : ""}`;
  return {
    promote: line(`promote-standby${flags}`),
    promotePoweredOff: line(`promote-standby ${CONFIRM_POWER_OFF}`),
    promoteStale: line(`promote-standby ${CONFIRM_POWER_OFF} ${ACCEPT_STALE_REPLICA}`),
    resume: line("resume-primary"),
    resumeLost: line(`resume-primary ${CONFIRM_STANDBY_OFF}`),
    demoteStandby: line("demote standby"),
    dnsStandby: line("dns standby"),
    putMarkerBack: onStandby(`sudo -u ${s.user} touch ${s.dataDir}/${STANDBY_MARKER}`),
    startPromoted: onStandby("sudo systemctl restart litestream.service ferryx-relay.service"),
  };
}

/** What to run after `step` failed, or null when nothing was stopped and the step says it all. */
function recoveryAdvice(plan, step, error, otherHostOff, commands) {
  const at = (id) => plan.steps.findIndex((other) => other.id === id);
  const index = plan.steps.indexOf(step);
  if (step.id === "verify-primary-silent") return `Power the old primary off, confirm it is off in the provider console, and run: ${commands.promotePoweredOff}`;
  if (step.id === "verify-standby-silent") {
    return `The old primary has to be up for this check. Power the standby off, confirm it is off in the provider console, and run: ${commands.resumeLost}`;
  }
  if (plan.command === "promote-standby") {
    if (index < at("fence-primary") || step.when === "primary-unreachable") return null;
    const startFirst = otherHostOff ? "start the old primary, then run" : "run";
    const lost = `If the standby is lost, power it off, confirm it is off in the provider console, and ${startFirst}: ${commands.resumeLost}`;
    const cancel = `to put the old primary back into service, ${startFirst}: ${commands.resume}`;
    if (index < at("remove-marker")) {
      return `The standby was not promoted and the old primary may be stopped. Fix the cause and rerun: ${commands.promote} . Or, ${cancel} . ${lost}`;
    }
    if (index < at("start-replication")) {
      return `The promoted relay has not started. Put the marker back: ${commands.putMarkerBack} . Then fix the cause and rerun: ${commands.promote} . Or, ${cancel} . ${lost}`;
    }
    if (index < at("update-dns")) {
      return `The standby is the writer now, so do not rerun. Fix the cause there, start it: ${commands.startPromoted} . Then finish: ${commands.dnsStandby} . ${lost}`;
    }
    return (
      "The standby is the writer now, so do not rerun. If its host was restarted since, start its units first, because they do not start at boot yet: " +
      `${commands.startPromoted} . Then finish: ${commands.dnsStandby} . ${lost}`
    );
  }
  if (plan.command === "resume-primary") {
    const giveUp = `If the standby cannot be used, power it off, confirm it is off, and run: ${commands.resumeLost}`;
    if (step.id === "verify-standby-not-promoted") {
      return (
        `First run: ${commands.demoteStandby} . It makes the standby follow the old primary, and refuses if the old primary does not serve. ` +
        `If it refuses and the promotion stopped at start-replication or later, finish the promotion: ${commands.startPromoted} , then: ${commands.dnsStandby} . ` +
        `If it stopped earlier, put the marker back: ${commands.putMarkerBack} , then: ${commands.resume} . ${giveUp}`
      );
    }
    if (step.id === "verify-primary-not-replaced") return giveUp;
    const again = otherHostOff ? commands.resumeLost : commands.resume;
    // This refusal names the manual procedure; pointing DNS back by hand would only hide the writes.
    if (step.kind !== "probe" && !error.message.startsWith("DNS_NOT_AT_PRIMARY")) return `Fix the cause and rerun: ${again}`;
  }
  return null;
}

/**
 * Runs a plan step by step and stops at the first failure. A probe decides which steps with `when`
 * run. A failure names the exact commands that continue or cancel from that step.
 */
export async function applyPlan(
  plan,
  config,
  {
    confirmPowerOff = false,
    confirmStandbyOff = false,
    acceptStaleReplica = false,
    execute = execStep,
    executeApi = applyDnsStep,
    readDns = verifyDnsPreflight,
    preflightDns = null,
    configPath = null,
    persistGeneration = recordPromotedGeneration,
  } = {},
) {
  if (plan.blockedOn) throw new FailoverConfigError("STANDBY_HOST_MISSING", plan.blockedOn);
  if (preflightDns && plan.steps.some((step) => step.kind === "api")) {
    await preflightDns(config);
  }
  const commands = commandLines(config, configPath, { confirmPowerOff, acceptStaleReplica });
  let answer = null;
  for (const step of plan.steps) {
    if (step.when && step.when !== answer) continue;
    console.error(`[${step.id}] ${step.host}: ${step.description}`);
    try {
      if (step.kind === "api") {
        await executeApi(step, config);
      } else if (step.kind === "dns-check") {
        acceptDnsRecord(step, await readDns(config), config);
      } else if (step.kind === "record") {
        // Recorded before a replicator starts, so a failure after this point can never lead a
        // later promotion back to a replica path that is already in use.
        if (configPath) persistGeneration(configPath, step.generation);
      } else {
        const result = await execute(step);
        if (step.kind === "probe") {
          const confirmed = step.role === "primary" ? confirmPowerOff : confirmStandbyOff;
          answer = `${step.role}-${acceptProbe(step.role, result, confirmed, commands)}`;
        }
        if (step.id === "replica-age") acceptReplicaAge(result, acceptStaleReplica, commands);
      }
    } catch (error) {
      const advice = recoveryAdvice(plan, step, error, answer?.endsWith("-unreachable"), commands);
      if (!advice) throw error;
      const code =
        step.id === "fence-primary"
          ? "FENCE_FAILED: the old primary answers over ssh but could not be stopped"
          : plan.command === "promote-standby"
            ? "PROMOTION_STOPPED"
            : "RESUME_STOPPED";
      throw new Error(`${code}: ${step.id}: ${error.message}. ${advice}`);
    }
  }
  if (answer === "standby-unreachable") {
    console.error(`the old primary serves again. When the standby returns it starts nothing as a primary; make it a standby again with: ${commands.demoteStandby}`);
  }
}

export async function main(argv) {
  const args = [...argv];
  let apply = false;
  let confirmPowerOff = false;
  let confirmStandbyOff = false;
  let acceptStaleReplica = false;
  let newRelay = false;
  let relayBin = null;
  let configPath = null;
  const positional = [];
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--apply") {
      apply = true;
    } else if (arg === CONFIRM_POWER_OFF) {
      confirmPowerOff = true;
    } else if (arg === CONFIRM_STANDBY_OFF) {
      confirmStandbyOff = true;
    } else if (arg === ACCEPT_STALE_REPLICA) {
      acceptStaleReplica = true;
    } else if (arg === NEW_RELAY) {
      newRelay = true;
    } else if (arg === "--config" || arg === "--relay-bin") {
      const next = args[i + 1];
      if (!next || next.startsWith("--")) {
        throw new FailoverConfigError("USAGE", `${arg} <file> is required`);
      }
      if (arg === "--config") configPath = next;
      else relayBin = resolve(next);
      i++;
    } else if (arg.startsWith("--")) {
      throw new FailoverConfigError("USAGE", `unrecognized flag ${arg}`);
    } else {
      positional.push(arg);
    }
  }
  if (!configPath) throw new FailoverConfigError("USAGE", "--config <file> is required");
  const resolvedConfigPath = resolve(configPath);
  const config = loadConfig(resolvedConfigPath);
  const [command, arg, extra] = positional;
  if (!command || extra !== undefined) {
    throw new FailoverConfigError("USAGE", "expected <deploy-standby|promote-standby|resume-primary|demote|dns|backup-status> [role]");
  }
  if (confirmPowerOff && command !== "promote-standby") {
    throw new FailoverConfigError("USAGE", `${CONFIRM_POWER_OFF} applies only to promote-standby`);
  }
  if (confirmStandbyOff && command !== "resume-primary") {
    throw new FailoverConfigError("USAGE", `${CONFIRM_STANDBY_OFF} applies only to resume-primary`);
  }
  if (acceptStaleReplica && !confirmPowerOff) {
    throw new FailoverConfigError("USAGE", `${ACCEPT_STALE_REPLICA} applies only together with ${CONFIRM_POWER_OFF}`);
  }
  if ((newRelay || relayBin) && command !== "deploy-standby") {
    throw new FailoverConfigError("USAGE", `${NEW_RELAY} and --relay-bin apply only to deploy-standby`);
  }
  const plan = planFor(command, config, arg, { relayBin, newRelay });
  if (!apply && command !== "backup-status") {
    console.log(JSON.stringify({ dryRun: true, ...plan }, null, 2));
    return;
  }
  if (plan.blockedOn) throw new FailoverConfigError("STANDBY_HOST_MISSING", plan.blockedOn);
  if (plan.steps.some((step) => step.kind === "api")) {
    resolveCloudflareAuth(config);
  }
  return applyPlan(plan, config, {
    confirmPowerOff,
    confirmStandbyOff,
    acceptStaleReplica,
    configPath: resolvedConfigPath,
    preflightDns: command === "promote-standby" ? verifyDnsPreflight : null,
  });
}

if (import.meta.main) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error.message);
    process.exit(error instanceof FailoverConfigError ? 2 : 1);
  });
}
