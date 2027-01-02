import { describe, expect, test } from "bun:test";
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { crc32, deflateRawSync } from "node:zlib";
import { differences, fingerprint } from "./config-check.mjs";
import { deviceSizes, findSecrets, hasCrashQa, inspect, overBudget, scan, sizeOf } from "./inspect.mjs";
import { fetchFile, relayHostId, remoteScript } from "./release.mjs";
import { shrinkImages } from "./shrink-images.mjs";
import { keyFor, signingCommand } from "./sign-android.mjs";
import { buildNumber, fromVersion } from "./version-code.mjs";
import budgets from "./size-budget.json";
import published from "./published.json";

const temporary = () => mkdtempSync(path.join(tmpdir(), "ferryx-release-test-"));
// Assembled at run time, so that this file does not itself hold anything a scanner reports.
const fakeSecret = ["GOCSPX", "plantedfakevalue123456"].join("-");

/** Compressed entries, as an APK or AAB holds them; build hosts have no zip tool. */
function zipWith(files) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const [name, content] of files) {
    const data = deflateRawSync(content);
    const entry = Buffer.from(name);
    const sizes = Buffer.alloc(12);
    sizes.writeUInt32LE(crc32(content), 0);
    sizes.writeUInt32LE(data.length, 4);
    sizes.writeUInt32LE(content.length, 8);
    const lengths = Buffer.alloc(4);
    lengths.writeUInt16LE(entry.length, 0);
    const header = Buffer.from([0x50, 0x4b, 3, 4, 20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0]);
    locals.push(Buffer.concat([header, sizes, lengths, entry, data]));
    const position = Buffer.alloc(4);
    position.writeUInt32LE(offset, 0);
    centrals.push(Buffer.concat([
      Buffer.from([0x50, 0x4b, 1, 2, 20, 0, 20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0]), sizes, lengths, Buffer.alloc(10), position, entry,
    ]));
    offset += locals.at(-1).length;
  }
  const central = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(files.length, 8);
  end.writeUInt16LE(files.length, 10);
  end.writeUInt32LE(central.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, central, end]);
}
const zipOf = (name, content) => zipWith([[name, content]]);

describe("build number", () => {
  const rows = [{ buildNumber: 1004046 }, { buildNumber: 2000003 }];

  test("is above every published build", () => {
    expect(buildNumber({ version: "2.0.0", published: rows })).toBe(2000004);
    expect(buildNumber({ version: "2.1.0", published: rows })).toBe(fromVersion("2.1.0"));
  });

  test("is above the builds recorded in published.json", () => {
    const highest = Math.max(...published.builds.map(build => build.buildNumber));
    expect(buildNumber({ version: "2.0.0", published: published.builds })).toBeGreaterThan(highest);
  });

  test("refuses a number that is not higher", () => {
    for (const requested of ["2000003", "1004046"]) {
      expect(() => buildNumber({ version: "2.0.0", published: rows, requested })).toThrow("not above the published build 2000003");
    }
    expect(() => buildNumber({ version: "2.0.0", published: rows, requested: "1.5" })).toThrow("positive integer");
  });
});

describe("inspection of an artifact", () => {
  test("finds a secret inside a compressed archive entry", () => {
    const root = temporary();
    try {
      const bundle = Buffer.from(`\u0000${"x".repeat(4096)}${fakeSecret}\u0000`);
      writeFileSync(path.join(root, "app.apk"), zipOf("assets/index.android.bundle", bundle));
      expect(scan(path.join(root, "app.apk"))).toEqual(["Google client secret in assets/index.android.bundle"]);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("finds key material and key files, not the bare PEM header a library carries", () => {
    const header = ["-----BEGIN", "PRIVATE KEY-----"].join(" ");
    expect(findSecrets("lib/libcrypto.so", Buffer.from(`${header}\u0000`))).toEqual([]);
    expect(findSecrets("assets/a", Buffer.from(`${header}\n${"A".repeat(64)}`))).toEqual(["private key"]);
    expect(findSecrets("assets/release.keystore", Buffer.from("x"))).toEqual(["forbidden file"]);
  });

  test("fails an artifact over its budget and accepts one at it", () => {
    const root = temporary();
    try {
      writeFileSync(path.join(root, "a"), "12345");
      expect(sizeOf(root)).toBe(5);
      expect(overBudget(5, { small: 5 }, "small")).toBeUndefined();
      expect(overBudget(6, { small: 5 }, "small")).toContain("1 over its budget");
      expect(() => overBudget(1, {}, "missing")).toThrow("no budget");
      const big = path.join(root, "big");
      writeFileSync(big, Buffer.alloc(budgets["android-aab"] + 1));
      expect(inspect(big, "android-aab").findings).toHaveLength(1);
      expect(() => execFileSync("bun", [path.join(import.meta.dir, "inspect.mjs"), big, "--budget", "android-aab"], { stdio: "ignore" })).toThrow();
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});

describe("what one phone gets from an app bundle", () => {
  const arm = Buffer.from("a".repeat(5000));
  const intel = Buffer.from("b".repeat(9000));
  const code = Buffer.from("c".repeat(3000));
  const bundle = zipWith([
    ["base/lib/arm64-v8a/libx.so", arm],
    ["base/lib/x86_64/libx.so", intel],
    ["base/dex/classes.dex", code],
    ["BUNDLE-METADATA/com.android.tools/mapping.txt", Buffer.alloc(100000)],
    ["BundleConfig.pb", Buffer.from("config")],
  ]);

  test("is the shared files and the libraries of its own ABI", () => {
    const shared = deflateRawSync(code).length;
    expect(deviceSizes(bundle)).toEqual({
      "arm64-v8a": { download: shared + deflateRawSync(arm).length, installed: 8000 },
      x86_64: { download: shared + deflateRawSync(intel).length, installed: 12000 },
    });
  });

  test("is budgeted for every ABI the bundle has", () => {
    for (const abi of Object.keys(deviceSizes(bundle))) {
      expect(budgets[`android-${abi}-download`]).toBeGreaterThan(0);
      expect(budgets[`android-${abi}-installed`]).toBeGreaterThan(0);
    }
  });
});

describe("a crash QA build", () => {
  test("is known by its receiver, in either string encoding", () => {
    const root = temporary();
    try {
      for (const [file, mark] of [["a.aab", Buffer.from("com.ferryx.crash.qa.CrashQaReceiver")], ["b.apk", Buffer.from("CrashQaReceiver", "utf16le")]]) {
        writeFileSync(path.join(root, file), zipOf("base/manifest/AndroidManifest.xml", mark));
        expect(hasCrashQa(path.join(root, file))).toBe(true);
      }
      writeFileSync(path.join(root, "c.apk"), zipOf("classes.dex", Buffer.from("com.ferryx.crash.CrashReporter")));
      expect(hasCrashQa(path.join(root, "c.apk"))).toBe(false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("is not signed with the upload key", () => {
    const root = temporary();
    try {
      const artifact = path.join(root, "a.apk");
      writeFileSync(artifact, zipOf("AndroidManifest.xml", Buffer.from("CrashQaReceiver")));
      const signed = spawnSync("bun", [path.join(import.meta.dir, "sign-android.mjs"), "--key", "upload", "--out", path.join(root, "s.apk"), artifact], { encoding: "utf8" });
      expect([signed.status, signed.stderr]).toEqual([1, expect.stringContaining("crash QA build")]);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("is refused for the release variant before anything is built", () => {
    const release = spawnSync("bun", [path.join(import.meta.dir, "release.mjs"), "android", "--variant", "release", "--crash-qa"], { encoding: "utf8" });
    expect([release.status, release.stderr]).toEqual([2, expect.stringContaining("--crash-qa is not for the release variant")]);
    for (const platform of ["android", "ios"]) {
      const build = spawnSync("bash", [path.join(import.meta.dir, "../build-release.sh"), platform], {
        encoding: "utf8",
        env: { ...process.env, FERRYX_CRASH_QA: "1", FERRYX_APP_VARIANT: "release" },
      });
      expect([build.status, build.stderr]).toEqual([2, expect.stringContaining("crash and push QA are not for the release variant")]);
    }
  });
});

test("two prebuild trees are compared file by file", () => {
  const root = temporary();
  try {
    writeFileSync(path.join(root, "a"), "1");
    const first = fingerprint(root);
    expect(differences(first, fingerprint(root))).toEqual([]);
    writeFileSync(path.join(root, "a"), "2");
    writeFileSync(path.join(root, "b"), "");
    expect(differences(first, fingerprint(root))).toEqual(["a", "b"]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("an Xcode project may differ in the object ids it drew, not in how they are used", () => {
  const root = temporary();
  const [a, b, c] = ["A", "B", "C"].map(digit => digit.repeat(24));
  const project = text => {
    writeFileSync(path.join(root, "project.pbxproj"), text);
    return fingerprint(root);
  };
  try {
    const first = project(`${a} = x; ${b} = { ref = ${a}; };`);
    expect(differences(first, project(`${c} = x; ${a} = { ref = ${c}; };`))).toEqual([]);
    expect(differences(first, project(`${a} = x; ${b} = { ref = ${b}; };`))).toEqual(["project.pbxproj"]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

describe("signing", () => {
  const key = { keystore: "/k.jks", alias: "upload", storePassword: "store-pass", keyPassword: "key-pass" };

  test("never puts a password on a command line", () => {
    for (const artifact of ["app.apk", "app.aab"]) {
      const { args, env } = signingCommand({ artifact, out: "out", key, tools: { apksigner: "apksigner" } });
      expect(args.join(" ")).not.toContain("-pass store-pass");
      expect(args).not.toContain("store-pass");
      expect(args).not.toContain("key-pass");
      expect(Object.values(env)).toEqual(["store-pass", "key-pass"]);
    }
  });

  test("uses only a key that was named", () => {
    expect(() => keyFor(undefined)).toThrow("--key must be one of local, debug, upload");
    expect(keyFor("debug").alias).toBe("androiddebugkey");
  });

  test("reads the upload key beside its properties file", () => {
    const root = temporary();
    try {
      writeFileSync(path.join(root, "keystore.properties"), "storeFile=up.jks\nkeyAlias=upload\nstorePassword=s\n");
      expect(keyFor("upload", { propertiesFile: path.join(root, "keystore.properties") })).toEqual({
        keystore: path.join(root, "up.jks"),
        alias: "upload",
        storePassword: "s",
        keyPassword: "s",
      });
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});

describe("release command", () => {
  test("takes the relay host from the roster", () => {
    const roster = "# hosts\nbox relay https://relay.example/host/954f96e7-aa priority=1\nother ssh-unix other";
    expect(relayHostId(roster, "box")).toBe("954f96e7-aa");
    expect(() => relayHostId(roster, "other")).toThrow("not a relay host");
  });

  test("retries a piece the relay cut short and checks the digest", () => {
    const content = Buffer.from("0123456789");
    const digest = createHash("sha256").update(content).digest("hex");
    let cut = true;
    const exec = script => {
      if (script.startsWith("wc")) return Buffer.from(`10\n${digest} *f`);
      const skip = Number(/skip=(\d+)/.exec(script)[1]);
      const piece = content.subarray(skip * 4, skip * 4 + 4);
      if (skip === 1 && cut) {
        cut = false;
        return piece.subarray(0, 1);
      }
      return piece;
    };
    expect(fetchFile(exec, "f", { chunkBytes: 4 }).toString()).toBe("0123456789");
    expect(() => fetchFile(script => (script.startsWith("wc") ? Buffer.from(`10 ${digest}`) : Buffer.alloc(0)), "f", { chunkBytes: 4 }))
      .toThrow("never arrived whole");
  });

  test("builds the pushed commit and quotes what the caller passes", () => {
    const script = remoteScript({
      platform: "android", commit: "abc123", ref: "ci/x", worktree: "w", environment: { FERRYX_BUILD_NUMBER: "1'; rm -rf /" },
    });
    expect(script).toContain("checkout -q --force --detach abc123");
    expect(script).toContain("export FERRYX_BUILD_NUMBER='1'\\''; rm -rf /'");
    execFileSync("bash", ["-n", "-c", script]);
  });
});

test("the icons that Expo writes become real WebP, and nine patches stay", async () => {
  const res = temporary();
  const icon = readFileSync(path.join(import.meta.dir, "../../assets/icon-foreground.png"));
  for (const file of ["mipmap-hdpi/ic_launcher.webp", "drawable-hdpi/splashscreen_logo.png", "drawable/frame.9.png"]) {
    mkdirSync(path.join(res, path.dirname(file)), { recursive: true });
    writeFileSync(path.join(res, file), icon);
  }
  expect(await shrinkImages(res)).toBeGreaterThan(icon.length);
  expect(readdirSync(path.join(res, "drawable-hdpi"))).toEqual(["splashscreen_logo.webp"]);
  expect(readFileSync(path.join(res, "mipmap-hdpi/ic_launcher.webp")).subarray(8, 12).toString()).toBe("WEBP");
  expect(readFileSync(path.join(res, "drawable/frame.9.png")).equals(icon)).toBe(true);
  rmSync(res, { recursive: true });
});
