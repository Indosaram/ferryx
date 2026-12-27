// Fails when a built phone artifact carries a Google desktop client secret. Every such secret
// starts with "GOCSPX-"; the phone's OAuth clients are public and have none.
//   bun scripts/check-release-secrets.mjs <app.apk | app.aab | app.ipa | directory>
// `scripts/tauri.mjs` runs it on every Android build and box-release.sh on the IPA.
import { execFileSync } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

export const SECRET_PREFIX = "GOCSPX-";

/** The files under `root` that contain the prefix. */
export function filesWithClientSecret(root) {
  if (!statSync(root).isDirectory()) return readFileSync(root).includes(SECRET_PREFIX) ? [root] : [];
  return readdirSync(root, { withFileTypes: true })
    .filter(entry => entry.isDirectory() || entry.isFile())
    .flatMap(entry => filesWithClientSecret(path.join(root, entry.name)));
}

/** An APK, AAB or IPA is a zip whose entries are compressed, so it is unpacked first. */
export function scanArtifact(artifact) {
  if (statSync(artifact).isDirectory()) return filesWithClientSecret(artifact);
  const unpacked = mkdtempSync(path.join(tmpdir(), "ferryx-release-scan-"));
  try {
    // Windows has no unzip; its bsdtar reads zip files.
    if (process.platform === "win32") execFileSync("tar", ["-xf", artifact, "-C", unpacked]);
    else execFileSync("unzip", ["-q", artifact, "-d", unpacked]);
    return filesWithClientSecret(unpacked).map(file => path.relative(unpacked, file));
  } finally {
    rmSync(unpacked, { recursive: true, force: true });
  }
}

/**
 * Every APK and AAB under `outputs` with its hits. File times are not consulted: Gradle leaves an
 * up-to-date artifact as it is.
 */
export function scanBuildOutputs(outputs) {
  return readdirSync(outputs, { recursive: true })
    .map(name => path.join(outputs, name))
    .filter(file => /\.(apk|aab)$/.test(file))
    .map(file => ({ file, hits: scanArtifact(file) }));
}

if (import.meta.main) {
  const artifact = process.argv[2];
  if (!artifact) {
    console.error("usage: check-release-secrets.mjs <artifact>");
    process.exit(2);
  }
  const hits = scanArtifact(artifact);
  if (hits.length > 0) {
    console.error(`a Google client secret is in the release: ${hits.join(", ")}`);
    process.exit(1);
  }
  console.log("release scan: no Google client secret");
}
