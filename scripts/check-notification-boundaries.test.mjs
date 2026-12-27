import { afterEach, beforeEach, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { checkNotificationBoundaries } from "./check-notification-boundaries.mjs";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const SCRIPT_PATH = join(REPO_ROOT, "scripts", "check-notification-boundaries.mjs");

let sandbox;

function createCleanFixture() {
  const dir = mkdtempSync(join(tmpdir(), "notify-boundaries-"));
  mkdirSync(join(dir, "src-tauri", "src", "notification"), { recursive: true });
  mkdirSync(join(dir, "src-tauri", "src", "ipc"), { recursive: true });
  mkdirSync(join(dir, "src-tauri", "capabilities"), { recursive: true });
  mkdirSync(join(dir, "ui", "src", "mail", "app", "hooks"), { recursive: true });
  mkdirSync(join(dir, "ui", "src", "components"), { recursive: true });
  mkdirSync(join(dir, "crates", "ferryx-notify", "src"), { recursive: true });
  mkdirSync(join(dir, "contracts"), { recursive: true });

  writeFileSync(
    join(dir, "src-tauri", "Cargo.toml"),
    '[package]\nname = "ferryx"\n# tauri-plugin-notification comment is ignored\n',
  );
  writeFileSync(
    join(dir, "src-tauri", "capabilities", "default.json"),
    JSON.stringify({ identifier: "default", permissions: ["core:default"] }),
  );
  writeFileSync(
    join(dir, "src-tauri", "src", "notification", "actor.rs"),
    "use objc2_user_notifications::UNUserNotificationCenter;\n",
  );
  writeFileSync(
    join(dir, "src-tauri", "src", "ipc", "ok.rs"),
    "pub fn ok() {}\n#[cfg(test)]\nmod tests { fn t() { let _ = stringify!(UNUserNotificationCenter); } }\n",
  );
  writeFileSync(
    join(dir, "ui", "src", "mail", "app", "hooks", "useNotifications.ts"),
    'export function notify(t: string) { new Notification(t); }\n',
  );
  writeFileSync(
    join(dir, "ui", "src", "components", "Ok.tsx"),
    "export function Ok() { return null; }\n",
  );
  cpSync(
    join(REPO_ROOT, "crates", "ferryx-notify", "src", "model.rs"),
    join(dir, "crates", "ferryx-notify", "src", "model.rs"),
  );
  cpSync(
    join(REPO_ROOT, "contracts", "notification-wire-vectors.json"),
    join(dir, "contracts", "notification-wire-vectors.json"),
  );

  return dir;
}

beforeEach(() => {
  sandbox = createCleanFixture();
});

afterEach(() => {
  if (sandbox) rmSync(sandbox, { recursive: true, force: true });
});

test(
  "clean repository exits 0 with zero boundary violations",
  () => {
    const proc = Bun.spawnSync(["bun", SCRIPT_PATH], {
      cwd: REPO_ROOT,
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(proc.exitCode).toBe(0);
    expect(checkNotificationBoundaries(sandbox)).toEqual([]);
  },
  60_000,
);

test("Rule 1: rejects OS notification calls outside src-tauri/src/notification/", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "bad_adapter.rs"),
    [
      "pub fn leak() {",
      "    let _ = UNUserNotificationCenter::currentNotificationCenter();",
      '    let _ = notify_rust::Notification::new();',
      "    let _ = apply_dock_badge_label(None);",
      "    let _ = NotificationAudioPlayer::play();",
      "}",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.length).toBe(4);
  expect(violations.every((v) => v.startsWith("[Rule 1]"))).toBe(true);

  const proc = Bun.spawnSync(["bun", SCRIPT_PATH, sandbox], {
    stdout: "pipe",
    stderr: "pipe",
  });
  expect(proc.exitCode).not.toBe(0);
});

test("Rule 2: rejects tauri-plugin-notification in Cargo.toml, Rust src, and capabilities", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "Cargo.toml"),
    '[dependencies]\ntauri-plugin-notification = "2"\n',
  );
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "bad_plugin.rs"),
    "pub fn f() { let _ = tauri_plugin_notification::init(); }\n",
  );
  writeFileSync(
    join(sandbox, "src-tauri", "capabilities", "default.json"),
    JSON.stringify({ permissions: ["notification:default"] }),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 2]")).length).toBe(3);
});

test("Rule 3: rejects BroadcastChannel, localStorage attention sync, and legacy ferryx:// channels", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "BadSync.tsx"),
    [
      'const ch = new BroadcastChannel("ferryx-attention-sync");',
      'localStorage.setItem("ferryx.window-badge", "1");',
      'const ev = "ferryx://window-attention";',
      'const ev2 = "ferryx://window-sessions";',
      'const ev3 = "ferryx://window-badge";',
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 3]")).length).toBe(5);
});

test("Rule 4: rejects raw Notification API and legacy dispatch IPC outside exempted Mail fallback", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "BadNotif.tsx"),
    [
      'export function Bad() { new Notification("hi"); return null; }',
      'export function BadIpc() { return invoke("cmd_notification_dispatch"); }',
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 4]")).length).toBe(2);
});

test("Rule 5: rejects NotificationSettings or AttentionItem field missing from wire vectors", () => {
  const vectorsPath = join(sandbox, "contracts", "notification-wire-vectors.json");
  const vectors = JSON.parse(readFileSync(vectorsPath, "utf8"));
  delete vectors.notificationSettings.includeMailInDockBadge;
  delete vectors.attentionSnapshot.items[0].bannerShown;
  writeFileSync(vectorsPath, JSON.stringify(vectors, null, 2));

  const violations = checkNotificationBoundaries(sandbox);
  expect(violations).toEqual([
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.items[0] missing AttentionItem field `bannerShown`",
    "[Rule 5] contracts/notification-wire-vectors.json missing NotificationSettings field `includeMailInDockBadge`",
  ]);
});

test("Rule 1: catches braced/aliased notify_rust, post-#[cfg(test)] code, and crates/ leakage", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "post_cfg_leak.rs"),
    [
      "#[cfg(test)]",
      "mod tests {",
      "    fn ok() { let _ = UNUserNotificationCenter::currentNotificationCenter(); }",
      "}",
      "pub fn leak_after_test() {",
      "    let _ = UNUserNotificationCenter::currentNotificationCenter();",
      "}",
    ].join("\n"),
  );
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "braced.rs"),
    "use notify_rust::{Notification};\n",
  );
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "aliased.rs"),
    "use notify_rust as nr;\n",
  );
  mkdirSync(join(sandbox, "crates", "other-crate", "src"), { recursive: true });
  writeFileSync(
    join(sandbox, "crates", "other-crate", "src", "lib.rs"),
    "pub fn f() { let _ = notify_rust::Notification::new(); }\n",
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]")).length).toBe(4);
});

test("Rule 3 & Rule 4: catches multiline sync listeners, ferryx.attention.*, and globalThis/self Notification", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "MultilineAndGlobal.tsx"),
    [
      "const ch = new BroadcastChannel(",
      '  "ferryx-attention"',
      ");",
      'window.addEventListener("storage", (e) => {',
      '  if (e.key === "attention") syncBadge();',
      "});",
      'localStorage.setItem("ferryx.attention.unread", "3");',
      'new globalThis.Notification("hi");',
      'new self.Notification("hi");',
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 3]")).length).toBe(3);
  expect(violations.filter((v) => v.startsWith("[Rule 4]")).length).toBe(2);
});

test("Rule 1 & Rule 2: checks crates/ferryx-notify/ production files instead of exempting the crate", () => {
  writeFileSync(
    join(sandbox, "crates", "ferryx-notify", "src", "leak.rs"),
    [
      "pub fn bad_os() { let _ = notify_rust::Notification::new(); }",
      "pub fn bad_plugin() { let _ = tauri_plugin_notification::init(); }",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]")).length).toBe(1);
  expect(violations.filter((v) => v.startsWith("[Rule 2]")).length).toBe(1);
});

test("Rule 1: single-line #[cfg(test)] items do not swallow next prod function and single-line #[cfg(test)] mod tests { does not false-positive", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "single_line_cfg.rs"),
    [
      "#[cfg(test)] use crate::test_support::helper;",
      "pub fn leak_after_single_line_use() {",
      "    let _ = UNUserNotificationCenter::currentNotificationCenter();",
      "}",
      "#[cfg(test)] mod tests {",
      "    fn ok() { let _ = notify_rust::Notification::new(); }",
      "}",
      "#[cfg(test)] mod inline_tests { fn ok() { let _ = apply_dock_badge_label(None); } }",
      "pub fn leak_after_inline_mod() {",
      "    let _ = NotificationAudioPlayer::play();",
      "}",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]"))).toEqual([
    "[Rule 1] src-tauri/src/ipc/single_line_cfg.rs:10: forbidden OS notification call `NotificationAudioPlayer` outside src-tauri/src/notification/ or crates/ferryx-desktop-notify/src/: let _ = NotificationAudioPlayer::play();",
    "[Rule 1] src-tauri/src/ipc/single_line_cfg.rs:3: forbidden OS notification call `UNUserNotificationCenter` outside src-tauri/src/notification/ or crates/ferryx-desktop-notify/src/: let _ = UNUserNotificationCenter::currentNotificationCenter();",
  ]);
});

test("Rule 1: catches any NotificationAudioPlayer reference outside notification/ (not only ::play)", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "audio_leak.rs"),
    [
      "use crate::notification::audio::NotificationAudioPlayer;",
      "pub fn leak() { let _ = NotificationAudioPlayer::new(); }",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]")).length).toBe(2);
});

test("Rule 1: raw strings and nested block comments inside #[cfg(test)] never desync braceDepth", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "raw_and_nested.rs"),
    [
      "#[cfg(test)]",
      "mod tests {",
      "    fn ok() {",
      '        let a = r#"',
      "            {{{{",
      '        "#;',
      '        let b = r"{{{";',
      "        /* outer { /* inner {{{ */ still outer { } } } */",
      "        let _ = UNUserNotificationCenter::currentNotificationCenter();",
      "    }",
      "}",
      "pub fn leak_after_complex_test_mod() {",
      "    let _ = NotificationAudioPlayer::new();",
      "}",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]"))).toEqual([
    "[Rule 1] src-tauri/src/ipc/raw_and_nested.rs:13: forbidden OS notification call `NotificationAudioPlayer` outside src-tauri/src/notification/ or crates/ferryx-desktop-notify/src/: let _ = NotificationAudioPlayer::new();",
  ]);
});

test("Rule 4: JS/TS regex literals containing /* or quotes never swallow later violations", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "RegexFollowedByLeak.tsx"),
    [
      "export function parse(input: string) {",
      "  const a = input.replace(/\\/\\*/g, '');",
      "  const b = /[/*]/.test(input);",
      "  const c = /foo'bar/.test(input);",
      '  new Notification("leaked after regex");',
      "  return a && b && c;",
      "}",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 4]")).length).toBe(1);
});

test("Rule 5: checks AttentionSnapshot, AttentionCounts, NavigationTarget, AttentionKey, #[serde(rename)], and rejects extra/stale fields", () => {
  const vectorsPath = join(sandbox, "contracts", "notification-wire-vectors.json");
  const vectors = JSON.parse(readFileSync(vectorsPath, "utf8"));
  vectors.notificationSettings.staleLegacyField = true;
  vectors.attentionSnapshot.extraSnapshotField = 1;
  delete vectors.attentionSnapshot.counts.mailBadge;
  vectors.attentionSnapshot.counts.staleCount = 9;
  vectors.attentionSnapshot.items[0].key.extraKeyField = "x";
  vectors.navigationTargets[0].staleTargetField = "y";
  writeFileSync(vectorsPath, JSON.stringify(vectors, null, 2));

  const violations = checkNotificationBoundaries(sandbox);
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json has extra NotificationSettings field `staleLegacyField`",
  );
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot has extra AttentionSnapshot field `extraSnapshotField`",
  );
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.counts missing AttentionCounts field `mailBadge`",
  );
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.counts has extra AttentionCounts field `staleCount`",
  );
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.items[0].key has extra AttentionKey.session field `extraKeyField`",
  );
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json navigationTargets[0] has extra NavigationTarget.session field `staleTargetField`",
  );
});

test("Rule 5: honors #[serde(rename = \"...\")] on Rust fields", () => {
  const modelPath = join(sandbox, "crates", "ferryx-notify", "src", "model.rs");
  const model = readFileSync(modelPath, "utf8").replace(
    "    pub mail_badge: u32,",
    '    #[serde(rename = "mailUnreadBadge")]\n    pub mail_badge: u32,',
  );
  writeFileSync(modelPath, model);

  const violations = checkNotificationBoundaries(sandbox);
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.counts missing AttentionCounts field `mailUnreadBadge`",
  );
  expect(violations).toContain(
    "[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.counts has extra AttentionCounts field `mailBadge`",
  );
});

test("Rule 3: catches window/globalThis/self-qualified BroadcastChannel attention sync", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "QualifiedBroadcast.tsx"),
    [
      'const a = new window.BroadcastChannel("ferryx-attention");',
      'const b = new globalThis.BroadcastChannel("ferryx-badge");',
      'const c = new self.BroadcastChannel("window-sessions");',
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 3]")).length).toBe(3);
});
