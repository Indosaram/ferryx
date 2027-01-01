#!/usr/bin/env bun
// Signs an unsigned APK or AAB on the owner's machine. The key is always named:
//
//   bun scripts/release/sign-android.mjs --key <local | debug | upload> --out <file> <unsigned.apk | unsigned.aab>
//
//   local   a key of this machine only, ~/.config/ferryx/android-local.jks, made on first use
//   debug   ~/.android/debug.keystore, which signed the 1.4.0 on the owner's phone
//   upload  the Play upload key described by --properties (default: mobile/keystore.properties)
//
// Passwords go to the tools through the environment, never on a command line. The signed file is
// verified and scanned for secrets. Needs ANDROID_HOME (or ~/Library/Android/sdk) and a JDK.
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { homedir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { checkAab } from "../../modules/ferryx-core/buildChecks.js";
import { hasCrashQa, scan } from "./inspect.mjs";

export const KEY_NAMES = ["local", "debug", "upload"];
const REPOSITORY = path.join(import.meta.dir, "../../..");

export function properties(text) {
  return Object.fromEntries(
    text.split("\n").flatMap(line => {
      const match = /^\s*([^#=\s]+)\s*=\s*(.*?)\s*$/.exec(line);
      return match ? [[match[1], match[2]]] : [];
    }),
  );
}

export function signingCommand({ artifact, out, key, tools }) {
  const env = { FERRYX_STORE_PASSWORD: key.storePassword, FERRYX_KEY_PASSWORD: key.keyPassword };
  if (artifact.endsWith(".apk")) {
    const args = ["sign", "--ks", key.keystore, "--ks-key-alias", key.alias, "--ks-pass", "env:FERRYX_STORE_PASSWORD"];
    return { program: tools.apksigner, args: [...args, "--key-pass", "env:FERRYX_KEY_PASSWORD", "--v4-signing-enabled", "false", "--out", out, artifact], env };
  }
  if (artifact.endsWith(".aab")) {
    const args = ["-keystore", key.keystore, "-storepass:env", "FERRYX_STORE_PASSWORD", "-keypass:env", "FERRYX_KEY_PASSWORD"];
    return { program: "jarsigner", args: [...args, "-signedjar", out, artifact, key.alias], env };
  }
  throw new Error(`${artifact} is not an .apk or .aab`);
}

function localKey() {
  const directory = path.join(homedir(), ".config/ferryx");
  const keystore = path.join(directory, "android-local.jks");
  const passwordFile = path.join(directory, "android-local.password");
  if (!existsSync(keystore)) {
    mkdirSync(directory, { recursive: true });
    const password = randomBytes(24).toString("base64url");
    writeFileSync(passwordFile, password, { mode: 0o600 });
    execFileSync(
      "keytool",
      ["-genkeypair", "-keystore", keystore, "-storepass:env", "P", "-keypass:env", "P", "-alias", "ferryx-local",
        "-keyalg", "RSA", "-keysize", "3072", "-validity", "10000", "-dname", "CN=Ferryx local build"],
      { env: { ...process.env, P: password }, stdio: ["ignore", "ignore", "inherit"] },
    );
  }
  const password = readFileSync(passwordFile, "utf8");
  return { keystore, alias: "ferryx-local", storePassword: password, keyPassword: password };
}

export function keyFor(name, { propertiesFile } = {}) {
  if (name === "local") return localKey();
  if (name === "debug") {
    const keystore = path.join(homedir(), ".android/debug.keystore");
    // The fixed, public password of every Android debug keystore.
    return { keystore, alias: "androiddebugkey", storePassword: "android", keyPassword: "android" };
  }
  if (name === "upload") {
    const file = propertiesFile ?? path.join(REPOSITORY, "mobile/keystore.properties");
    const { storeFile, keyAlias, storePassword, keyPassword, password } = properties(readFileSync(file, "utf8"));
    if (!storeFile || !keyAlias || !(storePassword ?? password)) throw new Error(`${file} lacks storeFile, keyAlias or storePassword`);
    return {
      keystore: path.resolve(path.dirname(file), storeFile),
      alias: keyAlias,
      storePassword: storePassword ?? password,
      keyPassword: keyPassword ?? storePassword ?? password,
    };
  }
  throw new Error(`--key must be one of ${KEY_NAMES.join(", ")}`);
}

function buildTool(name) {
  const sdk = process.env.ANDROID_HOME ?? path.join(homedir(), "Library/Android/sdk");
  const versions = readdirSync(path.join(sdk, "build-tools")).sort((a, b) => a.localeCompare(b, "en", { numeric: true }));
  return path.join(sdk, "build-tools", versions.at(-1), name);
}

if (import.meta.main) {
  const usage = "usage: sign-android.mjs --key <local | debug | upload> --out <file> [--properties <file>] <unsigned.apk | unsigned.aab>";
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: { key: { type: "string" }, out: { type: "string" }, properties: { type: "string" } },
  });
  if (!KEY_NAMES.includes(values.key) || !values.out || positionals.length !== 1) {
    console.error(usage);
    process.exit(2);
  }
  const [artifact] = positionals;
  // An AAB's manifest is checked here too: it is what the store gets.
  if (artifact.endsWith(".aab")) await checkAab(artifact);
  // A build that can crash and hang on request must not be signed for a store.
  if (values.key === "upload" && hasCrashQa(artifact)) {
    console.error(`FAIL ${artifact} is a crash QA build (CrashQaReceiver): not signed with the upload key`);
    process.exit(1);
  }
  const key = keyFor(values.key, { propertiesFile: values.properties });
  const tools = { apksigner: artifact.endsWith(".apk") ? buildTool("apksigner") : undefined };
  const { program, args, env } = signingCommand({ artifact, out: values.out, key, tools });
  mkdirSync(path.dirname(path.resolve(values.out)), { recursive: true });
  const childEnv = { ...process.env, ...env };
  execFileSync(program, args, { env: childEnv, stdio: ["ignore", "ignore", "inherit"] });
  if (artifact.endsWith(".apk")) {
    const printed = execFileSync(tools.apksigner, ["verify", "--print-certs", values.out], { encoding: "utf8" });
    console.log(printed.split("\n").filter(line => /certificate (DN|SHA-256)/.test(line)).join("\n"));
  } else {
    execFileSync("jarsigner", ["-verify", values.out], { stdio: ["ignore", "ignore", "inherit"] });
    const printed = execFileSync("keytool", ["-printcert", "-jarfile", values.out], { encoding: "utf8" });
    console.log(printed.split("\n").filter(line => /Owner:|SHA256:/.test(line)).join("\n"));
  }
  const findings = scan(values.out);
  for (const finding of findings) console.error(`FAIL ${finding}`);
  if (findings.length) process.exit(1);
  console.log(`sign-android: ${values.out} signed with the ${values.key} key, verified, no secret`);
}
