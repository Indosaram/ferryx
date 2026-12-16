// Stages a daemon and a PTY keeper into the macOS app layout, for QA harnesses that run a keeper
// beside a daemon in a temp runtime.
//
// The keeper is retired: no release ships it, and the daemon adopts any keeper still running at
// startup and installs none. Harnesses that still exercise keeper-owned sessions start a keeper
// binary themselves; this module only lays the bytes out where those harnesses expect them, with a
// `keeper.json` that records the version, protocol and sha256 of the staged copy.
import { createHash } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, join, resolve } from "node:path";

/** The keeper crate, relative to the repository root. */
export const KEEPER_CRATE_REL = "crates/ferryx-ptykeeper";
/** The app crate, relative to the repository root: the value its `CARGO_PKG_VERSION` compiles to. */
export const APP_CRATE_REL = "src-tauri";
/** Binary name inside a generation directory (`ferryx_ptykeeper::install::BINARY_NAME`). */
export const KEEPER_BINARY_NAME = "ferryx-ptykeeper";
/** Manifest written beside the binary; its schema changes only incompatibly. */
export const KEEPER_MANIFEST_NAME = "keeper.json";
export const KEEPER_MANIFEST_SCHEMA = "ferryx-keeper-bundle/v1";
/** Where the keeper payload lives inside a macOS app bundle (`Contents/Resources/keeper`). */
export const KEEPER_RESOURCE_DIR = "keeper";

/** Typed refusal: `code` leads the message so a build failure names what is missing. */
export class KeeperBundleError extends Error {
  constructor(code, message, detail = {}) {
    super(`${code}: ${message}`);
    this.name = "KeeperBundleError";
    this.code = code;
    this.detail = detail;
  }
}

function sha256(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

/**
 * The generation name must be a three-component version (`looks_like_version` in the keeper crate).
 *
 * A name that is not a version is not retained or ordered like one, and the daemon refuses it, so a
 * bundle that recorded one could never be installed. Caught here, at packaging, not at the user's
 * first upgrade.
 */
function requireGenerationVersion(version) {
  if (typeof version !== "string" || !/^\d+\.\d+\.\d+/.test(version)) {
    throw new KeeperBundleError(
      "KEEPER_VERSION_UNREADABLE",
      `generation name ${JSON.stringify(version ?? null)} is not a three-component version, so it would be refused at install time`,
    );
  }
}

/**
 * `version = "x.y.z"` from the crate's `[package]` table.
 *
 * Read as text rather than through a TOML parser: the release scripts already depend on the build
 * toolchain alone, and the crate file's `[package]` table sits above its first dependency table.
 */
function packageVersion(manifestPath, missingCode) {
  if (!existsSync(manifestPath)) {
    throw new KeeperBundleError(missingCode, `no crate manifest at ${manifestPath}`);
  }
  const text = readFileSync(manifestPath, "utf8");
  const start = text.indexOf("[package]");
  if (start < 0) throw new KeeperBundleError("KEEPER_VERSION_UNREADABLE", `${manifestPath} has no [package] table`);
  const section = text.slice(start + "[package]".length).split(/\n\[/)[0];
  const version = /^\s*version\s*=\s*"([^"]+)"/m.exec(section)?.[1];
  if (!version) throw new KeeperBundleError("KEEPER_VERSION_UNREADABLE", `${manifestPath} has no package version`);
  return version;
}

export function keeperCrateVersion(sourceDir) {
  return packageVersion(join(sourceDir, KEEPER_CRATE_REL, "Cargo.toml"), "KEEPER_CRATE_MISSING");
}

/**
 * `version = "x.y.z"` from the app crate's `[package]` table.
 *
 * This is the string `env!("CARGO_PKG_VERSION")` expands to, which is what
 * `daemon::keeper_launchd::keeper_generation_version()` installs the generation under. The bundled
 * `keeper.json` names the same generation, so the two must be the same value or the daemon installs
 * under one name while the manifest describes another.
 */
export function appCrateVersion(sourceDir) {
  return packageVersion(join(sourceDir, APP_CRATE_REL, "Cargo.toml"), "KEEPER_APP_CRATE_MISSING");
}

/**
 * `PROTOCOL_MAJOR` / `PROTOCOL_MINOR` from the keeper library.
 *
 * The daemon is the side that must understand every keeper generation it may meet, so a bundle that
 * cannot state the protocol it speaks cannot be checked for compatibility by an installer.
 */
export function keeperProtocol(sourceDir) {
  const libPath = join(sourceDir, KEEPER_CRATE_REL, "src", "lib.rs");
  if (!existsSync(libPath)) {
    throw new KeeperBundleError("KEEPER_PROTOCOL_UNREADABLE", `no keeper library at ${libPath}`);
  }
  const text = readFileSync(libPath, "utf8");
  const major = /pub const PROTOCOL_MAJOR:\s*u16\s*=\s*(\d+);/.exec(text)?.[1];
  const minor = /pub const PROTOCOL_MINOR:\s*u16\s*=\s*(\d+);/.exec(text)?.[1];
  if (major === undefined) {
    throw new KeeperBundleError("KEEPER_PROTOCOL_UNREADABLE", `${libPath} declares no PROTOCOL_MAJOR`);
  }
  return { major: Number(major), minor: minor === undefined ? 0 : Number(minor) };
}

/**
 * Places `slices` (one per architecture) at `destDir/ferryx-ptykeeper` and records `keeper.json`.
 *
 * Exactly one slice is staged; multi-architecture payloads are rejected.
 * The digest is taken from the final file, not from a slice, so it describes the bytes that are
 * installed into `~/.ferryx/keeper/<version>/`.
 */
export function stageKeeper({ destDir, slices, version, crateVersion, protocol, triples = [] }) {
  if (!slices || slices.length === 0) {
    throw new KeeperBundleError("KEEPER_NO_SLICES", "no keeper slice to stage");
  }
  requireGenerationVersion(version);
  mkdirSync(destDir, { recursive: true });
  const binary = join(destDir, KEEPER_BINARY_NAME);
  if (slices.length !== 1) {
    throw new KeeperBundleError("KEEPER_MULTIPLE_SLICES", "expected exactly one keeper slice");
  }
  copyFileSync(slices[0], binary);
  chmodSync(binary, 0o755);
  const bytes = readFileSync(binary);
  const manifest = {
    schema: KEEPER_MANIFEST_SCHEMA,
    version,
    crateVersion: crateVersion ?? null,
    binary: KEEPER_BINARY_NAME,
    protocolMajor: protocol.major,
    protocolMinor: protocol.minor,
    sha256: sha256(bytes),
    bytes: bytes.length,
    architectures: triples.map((triple) => triple.split("-")[0]),
  };
  writeFileSync(join(destDir, KEEPER_MANIFEST_NAME), `${JSON.stringify(manifest, null, 2)}\n`);
  return { dir: destDir, binary, manifest };
}

/**
 * The directory name the daemon requires of its own executable's parent.
 *
 * `keeper_startup::bundle_keeper_dir` takes `current_exe().parent()`, refuses anything not named
 * `MacOS`, and only then looks at `../Resources/keeper`. The name is therefore load-bearing: a
 * harness that stages a daemon one directory up gets `PayloadAbsent` from a layout that looks
 * correct to a human.
 */
export const MACOS_DIR = "MacOS";
/** The bundle container directory (`Ferryx.app`). */
export const BUNDLE_CONTENTS_DIR = "Contents";
/** The app executable's name inside `Contents/MacOS` (`src-tauri/Cargo.toml`'s `[[bin]]` name). */
export const DAEMON_BINARY_NAME = "ferryx";

/**
 * The keeper payload directory a daemon at `daemonPath` will read, or `null` when its parent is not
 * `MacOS`.
 *
 * This is the one place the `Contents/MacOS/<exe>` -> `Contents/Resources/keeper` relationship is
 * written down on the JavaScript side, so a harness that stages a bundle and a harness that reports
 * why a payload could not be found cannot disagree about where it should have been.
 */
export function keeperPayloadDirFor(daemonPath) {
  if (typeof daemonPath !== "string" || daemonPath.length === 0) return null;
  const macosDir = dirname(resolve(daemonPath));
  if (basename(macosDir) !== MACOS_DIR) return null;
  return join(dirname(macosDir), "Resources", KEEPER_RESOURCE_DIR);
}

/**
 * Whether `daemonPath` is already laid out the way `bundle_keeper_dir` requires, with the payload
 * present.
 *
 * Used to short-circuit staging: a caller that hands in an already-bundled daemon (the release
 * bundle itself, or a second call in the same run) must not have it copied somewhere else, because
 * the copy would then be the executable under test while the caller's own path is not.
 */
export function isBundledDaemon({ daemonPath }) {
  const payloadDir = keeperPayloadDirFor(daemonPath);
  if (payloadDir === null) return false;
  return existsSync(join(payloadDir, KEEPER_BINARY_NAME));
}

/**
 * Builds the minimal macOS app bundle a daemon needs in order to install its keeper payload.
 *
 * `ensure_keeper` -> `bundle_keeper_dir(current_exe())` reads the *executable's own path* and has no
 * environment override, so a `cargo` output at `target/debug/ferryx` can never activate keeper
 * ownership however it is configured: it answers `PayloadAbsent` and `start_production` aborts before
 * the install, before the routing flag is written, and before any session could be supervised. The
 * only way to exercise the real code path is to put the real bytes where the code looks.
 *
 * Nothing is rebuilt or patched. The daemon and the keeper are byte copies of the builds under test,
 * which keeps the gate's daemon-digest binding honest (`write_chain_evidence` hashes the executable it
 * was handed) and leaves a copied Mach-O's embedded signature intact. What the layout changes is only
 * *where* the daemon looks.
 *
 * `keeper.json` is written by `stageKeeper` from the bytes it just copied, so the digest and version
 * describe the file on disk rather than the file the caller believed it passed.
 */
export function stageAppBundle({
  appPath,
  daemonBinary,
  keeperBinary,
  executableName = DAEMON_BINARY_NAME,
  sourceDir = null,
  version = null,
  crateVersion = null,
  protocol = null,
  triples = [],
}) {
  if (typeof appPath !== "string" || appPath.length === 0) {
    throw new KeeperBundleError("KEEPER_BUNDLE_NO_PATH", "no app bundle path was given");
  }
  for (const [label, value] of [
    ["daemon", daemonBinary],
    ["keeper", keeperBinary],
  ]) {
    if (typeof value !== "string" || value.length === 0) {
      throw new KeeperBundleError("KEEPER_BUNDLE_NO_SOURCE", `no ${label} binary was given to stage`);
    }
    if (!existsSync(value)) {
      throw new KeeperBundleError("KEEPER_BUNDLE_SOURCE_MISSING", `the ${label} binary ${value} does not exist`);
    }
  }
  // The generation name must come from the daemon under test, never from a caller's belief: a bundle
  // labelled with another version installs a generation no shipped daemon ever writes.
  const generation = version ?? (sourceDir !== null ? appCrateVersion(sourceDir) : null);
  requireGenerationVersion(generation);
  const stagedCrateVersion = crateVersion ?? (sourceDir !== null ? keeperCrateVersion(sourceDir) : null);
  const stagedProtocol = protocol ?? (sourceDir !== null ? keeperProtocol(sourceDir) : null);
  if (stagedProtocol === null) {
    throw new KeeperBundleError(
      "KEEPER_PROTOCOL_UNREADABLE",
      "no protocol was given and no source directory was named to read it from",
    );
  }

  const contents = join(appPath, BUNDLE_CONTENTS_DIR);
  const macosDir = join(contents, MACOS_DIR);
  const payloadDir = join(contents, "Resources", KEEPER_RESOURCE_DIR);
  mkdirSync(macosDir, { recursive: true });
  mkdirSync(payloadDir, { recursive: true });

  const daemon = join(macosDir, executableName);
  copyFileSync(daemonBinary, daemon);
  // A copy keeps the bytes but not necessarily the mode; an unexecutable daemon would fail with a
  // message about a missing file, hiding the real cause.
  chmodSync(daemon, 0o755);

  const staged = stageKeeper({
    destDir: payloadDir,
    slices: [keeperBinary],
    version: generation,
    crateVersion: stagedCrateVersion,
    protocol: stagedProtocol,
    triples,
  });

  return {
    appPath,
    contents,
    macosDir,
    daemon,
    payloadDir,
    keeper: staged.binary,
    manifest: staged.manifest,
    manifestPath: join(payloadDir, KEEPER_MANIFEST_NAME),
    daemonSha256: sha256(readFileSync(daemon)),
    keeperSha256: staged.manifest.sha256,
  };
}
