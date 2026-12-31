/**
 * GPG signing of the Linux desktop artifacts (AppImage and deb) with a Ferryx release key held
 * in the owner's local keyring. The Linux packages are built on a remote host and pulled back to
 * this coordinator unsigned; only here, on the owner's machine, is the secret key available, so
 * signing runs locally during `assemble`, before `SHA256SUMS` is computed over the publish dir
 * (which makes the `.asc` signatures, the exported public key and the fingerprint part of the
 * checksummed, minisign-sealed release set).
 *
 * The key is never committed and never read from the repository: it lives in the owner's GnuPG
 * keyring (`~/.gnupg`) and is selected by a key id (fingerprint, long key id or uid) supplied at
 * release time through `FERRYX_GPG_KEY_ID` (or the `--gpg-key-id` option that feeds it). The
 * secret key never leaves the keyring; only detached ASCII-armored signatures and the public key
 * are written. Runs only on the local release coordinator (see
 * docs/releases/LOCAL_RELEASE_RUNBOOK.md).
 */
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

/** Publish-dir file name of the exported ASCII-armored Ferryx release public key. */
export const GPG_PUBLIC_KEY_NAME = "ferryx-release-public.asc";
/** Publish-dir file name recording the full fingerprint of the signing key. */
export const GPG_FINGERPRINT_NAME = "ferryx-release-fingerprint.txt";
/** Publish-dir base names of the Linux artifacts that get a detached GPG signature. */
export const GPG_SIGNED_ARTIFACTS = ["Ferryx_amd64.AppImage", "Ferryx_amd64.deb"];

/**
 * Resolves the GPG key id that selects the Ferryx release key from the owner keyring. Read from
 * `FERRYX_GPG_KEY_ID`; never hardcoded and never stored in the repository. Throws when absent:
 * a release is never published with unsigned Linux packages.
 */
export function gpgKeyIdFromEnv(env = process.env) {
  const keyId = env.FERRYX_GPG_KEY_ID;
  if (!keyId || !keyId.trim()) {
    throw new Error(
      "GPG signing of the Linux AppImage/deb requires FERRYX_GPG_KEY_ID naming the Ferryx release " +
        "key in the owner keyring (a fingerprint, long key id or uid). See the one-time key setup in " +
        "docs/releases/LOCAL_RELEASE_RUNBOOK.md.",
    );
  }
  return keyId.trim();
}

function runGpg(gpgBin, args, { input = null } = {}) {
  const res = spawnSync(gpgBin, ["--batch", "--yes", ...args], {
    input: input == null ? undefined : input,
    encoding: "utf8",
  });
  if (res.error) {
    if (res.error.code === "ENOENT") {
      throw new Error(
        `gpg executable not found (${gpgBin}). Install GnuPG on the release coordinator and retry.`,
      );
    }
    throw new Error(`Failed to run gpg (${gpgBin}): ${res.error.message}`);
  }
  if (res.status !== 0) {
    throw new Error(`gpg ${args[0]} failed (exit ${res.status}): ${(res.stderr || res.stdout).trim()}`);
  }
  return res.stdout;
}

/**
 * Returns the full fingerprint of the primary key for `keyId` in the owner keyring, throwing when
 * the key is not present. This is the value recorded for verification.
 */
export function gpgKeyFingerprint({ keyId, gpgBin = process.env.GPG_BIN || "gpg" }) {
  const out = runGpg(gpgBin, ["--with-colons", "--list-keys", keyId]);
  for (const line of out.split("\n")) {
    const fields = line.split(":");
    if (fields[0] === "fpr" && fields[9]) return fields[9];
  }
  throw new Error(`No public key found in the owner keyring for GPG key id '${keyId}'`);
}

/**
 * Signs `filePath` with a detached ASCII-armored GPG signature at `filePath + ".asc"` using the
 * key `keyId` from the owner keyring, then verifies the signature it just wrote. The secret key
 * stays in the keyring; gpg's own agent/pinentry supplies any passphrase. Returns the signature
 * path.
 */
export function gpgSignFile({ filePath, keyId, gpgBin = process.env.GPG_BIN || "gpg" }) {
  const sigPath = `${filePath}.asc`;
  runGpg(gpgBin, [
    "--armor",
    "--detach-sign",
    "--local-user",
    keyId,
    "--output",
    sigPath,
    filePath,
  ]);
  // Verify what we just wrote so a signing mistake fails the release here, not on a user's machine.
  runGpg(gpgBin, ["--verify", sigPath, filePath]);
  return sigPath;
}

/**
 * Signs every Linux desktop artifact present in `publishDir` (the AppImage and deb), then exports
 * the public key and records the key fingerprint so users can import the key and verify the
 * `.asc` signatures. The exported key and fingerprint are written into the publish dir so they are
 * covered by `SHA256SUMS`. Returns `{ fingerprint, signed: string[] }` with the signature file
 * base names.
 */
export function gpgSignLinuxArtifacts({
  publishDir,
  keyId,
  env = process.env,
  gpgBin = env.GPG_BIN || "gpg",
}) {
  const resolvedKeyId = keyId ?? gpgKeyIdFromEnv(env);
  const fingerprint = gpgKeyFingerprint({ keyId: resolvedKeyId, gpgBin });

  const signed = [];
  for (const name of GPG_SIGNED_ARTIFACTS) {
    const filePath = join(publishDir, name);
    if (!existsSync(filePath)) {
      throw new Error(`GPG signing expected Linux artifact in the publish dir, missing: ${name}`);
    }
    gpgSignFile({ filePath, keyId: resolvedKeyId, gpgBin });
    signed.push(`${name}.asc`);
  }

  const publicKey = runGpg(gpgBin, ["--armor", "--export", fingerprint]);
  writeFileSync(join(publishDir, GPG_PUBLIC_KEY_NAME), publicKey, { mode: 0o644 });
  writeFileSync(join(publishDir, GPG_FINGERPRINT_NAME), `${fingerprint}\n`, { mode: 0o644 });

  return { fingerprint, signed };
}

/**
 * Verifies a Ferryx release's Linux GPG signatures in `dir`: imports the published public key into
 * an isolated home and checks each signed artifact's `.asc`. Used by tests and by operators
 * confirming a downloaded release.
 */
export function gpgVerifyLinuxArtifacts({ dir, gnupgHome, gpgBin = process.env.GPG_BIN || "gpg" }) {
  const homeArgs = gnupgHome ? ["--homedir", gnupgHome] : [];
  const publicKeyPath = join(dir, GPG_PUBLIC_KEY_NAME);
  if (!existsSync(publicKeyPath)) {
    throw new Error(`GPG public key not found in release dir: ${GPG_PUBLIC_KEY_NAME}`);
  }
  runGpg(gpgBin, [...homeArgs, "--import", publicKeyPath]);
  const results = [];
  for (const name of GPG_SIGNED_ARTIFACTS) {
    const filePath = join(dir, name);
    const sigPath = `${filePath}.asc`;
    if (!existsSync(filePath) || !existsSync(sigPath)) {
      throw new Error(`GPG verification expected artifact and signature, missing: ${name} / ${name}.asc`);
    }
    runGpg(gpgBin, [...homeArgs, "--verify", sigPath, filePath]);
    results.push(name);
  }
  return results;
}
