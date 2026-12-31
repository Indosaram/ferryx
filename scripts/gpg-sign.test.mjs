import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  GPG_FINGERPRINT_NAME,
  GPG_PUBLIC_KEY_NAME,
  GPG_SIGNED_ARTIFACTS,
  gpgKeyIdFromEnv,
  gpgSignLinuxArtifacts,
  gpgVerifyLinuxArtifacts,
} from "./lib/gpg-sign.mjs";

const GPG_BIN = process.env.GPG_BIN || "gpg";

function gpgAvailable() {
  const probe = spawnSync(GPG_BIN, ["--version"], { encoding: "utf8" });
  return !probe.error && probe.status === 0;
}

/** Generates a throwaway signing key in a fresh GNUPGHOME and returns { home, fpr }. */
function makeKey(t) {
  const home = mkdtempSync(join(tmpdir(), "ferryx-gnupg-test-"));
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const res = spawnSync(
    GPG_BIN,
    [
      "--homedir", home,
      "--batch", "--yes", "--pinentry-mode", "loopback", "--passphrase", "",
      "--quick-generate-key", "Ferryx Test <test@example.invalid>", "ed25519", "sign", "never",
    ],
    { encoding: "utf8" },
  );
  assert.equal(res.status, 0, res.stderr);
  const list = spawnSync(
    GPG_BIN,
    ["--homedir", home, "--batch", "--with-colons", "--list-keys", "Ferryx Test"],
    { encoding: "utf8" },
  );
  assert.equal(list.status, 0, list.stderr);
  const fpr = list.stdout.split("\n").find((l) => l.startsWith("fpr:"))?.split(":")[9];
  assert.ok(fpr, "expected a primary key fingerprint");
  return { home, fpr };
}

test("gpgKeyIdFromEnv requires FERRYX_GPG_KEY_ID", () => {
  assert.throws(() => gpgKeyIdFromEnv({}), /FERRYX_GPG_KEY_ID/);
  assert.equal(gpgKeyIdFromEnv({ FERRYX_GPG_KEY_ID: "  ABC123  " }), "ABC123");
});

test("gpgSignLinuxArtifacts signs AppImage/deb, exports key + fingerprint, verifies", { skip: !gpgAvailable() }, (t) => {
  const { home, fpr } = makeKey(t);
  // Signing reads the keyring via GNUPGHOME from the process env; point it at the throwaway home.
  const prevHome = process.env.GNUPGHOME;
  process.env.GNUPGHOME = home;
  t.after(() => {
    if (prevHome === undefined) delete process.env.GNUPGHOME;
    else process.env.GNUPGHOME = prevHome;
  });

  const publishDir = mkdtempSync(join(tmpdir(), "ferryx-publish-test-"));
  t.after(() => rmSync(publishDir, { recursive: true, force: true }));
  for (const name of GPG_SIGNED_ARTIFACTS) {
    writeFileSync(join(publishDir, name), `fake ${name} bytes\n`);
  }

  const result = gpgSignLinuxArtifacts({ publishDir, env: { FERRYX_GPG_KEY_ID: fpr, GPG_BIN }, gpgBin: GPG_BIN });
  assert.equal(result.fingerprint, fpr);
  assert.deepEqual(result.signed, GPG_SIGNED_ARTIFACTS.map((n) => `${n}.asc`));

  // Public key and fingerprint are published for verification.
  const exported = readFileSync(join(publishDir, GPG_PUBLIC_KEY_NAME), "utf8");
  assert.match(exported, /-----BEGIN PGP PUBLIC KEY BLOCK-----/);
  assert.equal(readFileSync(join(publishDir, GPG_FINGERPRINT_NAME), "utf8"), `${fpr}\n`);

  // Each signed artifact has a detached signature that verifies against the exported key,
  // importing into a separate fresh home the way a user would.
  const userHome = mkdtempSync(join(tmpdir(), "ferryx-gnupg-user-"));
  t.after(() => rmSync(userHome, { recursive: true, force: true }));
  const verified = gpgVerifyLinuxArtifacts({ dir: publishDir, gnupgHome: userHome, gpgBin: GPG_BIN });
  assert.deepEqual(verified, GPG_SIGNED_ARTIFACTS);

  // A tampered artifact must fail verification.
  writeFileSync(join(publishDir, GPG_SIGNED_ARTIFACTS[0]), "tampered bytes\n");
  assert.throws(() => gpgVerifyLinuxArtifacts({ dir: publishDir, gnupgHome: userHome, gpgBin: GPG_BIN }));
});

test("gpgSignLinuxArtifacts refuses when a Linux artifact is missing", { skip: !gpgAvailable() }, (t) => {
  const { home, fpr } = makeKey(t);
  const prevHome = process.env.GNUPGHOME;
  process.env.GNUPGHOME = home;
  t.after(() => {
    if (prevHome === undefined) delete process.env.GNUPGHOME;
    else process.env.GNUPGHOME = prevHome;
  });
  const publishDir = mkdtempSync(join(tmpdir(), "ferryx-publish-test-"));
  t.after(() => rmSync(publishDir, { recursive: true, force: true }));
  // Only one of the two artifacts present.
  writeFileSync(join(publishDir, GPG_SIGNED_ARTIFACTS[0]), "bytes\n");
  assert.throws(
    () => gpgSignLinuxArtifacts({ publishDir, env: { FERRYX_GPG_KEY_ID: fpr }, gpgBin: GPG_BIN }),
    /missing/,
  );
});
