#!/usr/bin/env bun
// Creates one provisioning profile per Ferryx mobile target in the Apple developer portal, saves
// them and checks their entitlements. It never revokes, deletes or changes anything there.
//
//   bun native-app/scripts/sign/create-profiles.mjs --kind <adhoc|store|development> --out <new directory>
//
// The directory holds signing material: keep it outside the repository. ASC_API_KEY_JSON names the
// App Store Connect key file (key_id, issuer_id, key), default ~/private_keys/asc_api_key.json.
// AdHoc and development profiles hold every enabled iPhone and iPad. The certificate is the
// newest one of the right type whose private key is in this Mac's keychain.
// Run it again after any capability or App Group change: that makes the older profiles invalid.
import { execFileSync } from "node:child_process";
import { createHash, createPrivateKey, sign } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { checkPaths } from "./check-profiles.mjs";
import { PROFILE_KINDS, SIGN_TARGETS } from "./targets.mjs";

const API = "https://api.appstoreconnect.apple.com/v1/";

function connect(keyFile) {
  const { key_id: kid, issuer_id: iss, key } = JSON.parse(readFileSync(keyFile, "utf8"));
  const privateKey = createPrivateKey(key);
  const encode = value => Buffer.from(JSON.stringify(value)).toString("base64url");
  const iat = Math.floor(Date.now() / 1000);
  const unsigned = `${encode({ alg: "ES256", kid, typ: "JWT" })}.${encode({ iss, iat, exp: iat + 900, aud: "appstoreconnect-v1" })}`;
  const signature = sign("sha256", Buffer.from(unsigned), { key: privateKey, dsaEncoding: "ieee-p1363" });
  const token = `${unsigned}.${signature.toString("base64url")}`;

  const request = async (url, data) => {
    const response = await fetch(new URL(url, API), {
      method: data ? "POST" : "GET",
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: data && JSON.stringify({ data }),
    });
    const body = await response.json();
    if (!response.ok) throw new Error(`${url}: HTTP ${response.status} ${body.errors?.map(error => error.detail).join("; ")}`);
    return body;
  };
  const list = async url => {
    const items = [];
    for (let next = url; next; ) {
      const page = await request(next);
      items.push(...page.data);
      next = page.links?.next;
    }
    return items;
  };
  return { request, list };
}

function localIdentities() {
  const output = execFileSync("/usr/bin/security", ["find-identity", "-v", "-p", "codesigning"], { encoding: "utf8" });
  return new Set(output.match(/\b[0-9A-F]{40}\b/g));
}

async function findCertificate(api, types) {
  const local = localIdentities();
  const usable = (await api.list("certificates?limit=200"))
    .filter(({ attributes }) => types.includes(attributes.certificateType))
    .filter(({ attributes }) =>
      local.has(createHash("sha1").update(Buffer.from(attributes.certificateContent, "base64")).digest("hex").toUpperCase()),
    )
    .sort((a, b) => Date.parse(b.attributes.expirationDate) - Date.parse(a.attributes.expirationDate));
  if (!usable.length) throw new Error(`no ${types.join(" or ")} certificate has its private key in this keychain`);
  return usable[0];
}

async function findBundleId(api, target) {
  // The filter also returns identifiers that only start with the value.
  const found = (await api.list(`bundleIds?filter[identifier]=${target.bundleId}&limit=200`)).find(
    ({ attributes }) => attributes.identifier === target.bundleId,
  );
  if (!found) throw new Error(`App ID ${target.bundleId} is not registered`);
  const enabled = (await api.list(`bundleIds/${found.id}/bundleIdCapabilities`)).map(({ attributes }) => attributes.capabilityType);
  for (const capability of ["APP_GROUPS", ...(target.push ? ["PUSH_NOTIFICATIONS"] : [])]) {
    if (!enabled.includes(capability)) throw new Error(`App ID ${target.bundleId} lacks the ${capability} capability`);
  }
  return found;
}

const { values } = parseArgs({ options: { kind: { type: "string" }, out: { type: "string" } } });
const kind = PROFILE_KINDS[values.kind];
if (!kind || !values.out) {
  console.error(`usage: create-profiles.mjs --kind <${Object.keys(PROFILE_KINDS).join("|")}> --out <new directory>`);
  process.exit(2);
}

const api = connect(process.env.ASC_API_KEY_JSON ?? path.join(homedir(), "private_keys/asc_api_key.json"));
const certificate = await findCertificate(api, kind.certificateTypes);
const devices = kind.devices
  ? (await api.list("devices?filter[status]=ENABLED&limit=200")).filter(({ attributes }) => ["IPHONE", "IPAD"].includes(attributes.deviceClass))
  : [];
if (kind.devices && !devices.length) throw new Error("no enabled iPhone or iPad is registered");
// Look every target up first, so a missing one stops the run before any profile exists.
const bundleIds = [];
for (const target of SIGN_TARGETS) bundleIds.push(await findBundleId(api, target));

mkdirSync(path.dirname(path.resolve(values.out)), { recursive: true, mode: 0o700 });
mkdirSync(values.out, { mode: 0o700 });
const stamp = new Date().toISOString().replace(/\D/g, "").slice(0, 14);
console.log(`certificate ${certificate.id} (${certificate.attributes.certificateType}), ${devices.length} devices`);
for (const [index, target] of SIGN_TARGETS.entries()) {
  const { data } = await api.request("profiles", {
    type: "profiles",
    attributes: { name: `Ferryx ${target.name} ${kind.label} ${stamp}`, profileType: kind.profileType },
    relationships: {
      bundleId: { data: { type: "bundleIds", id: bundleIds[index].id } },
      certificates: { data: [{ type: "certificates", id: certificate.id }] },
      ...(kind.devices && { devices: { data: devices.map(({ id }) => ({ type: "devices", id })) } }),
    },
  });
  writeFileSync(path.join(values.out, `${target.bundleId}.mobileprovision`), Buffer.from(data.attributes.profileContent, "base64"), {
    mode: 0o600,
    flag: "wx",
  });
  console.log(`created ${data.id} "${data.attributes.name}"`);
}
process.exit(checkPaths([values.out]) ? 0 : 1);
