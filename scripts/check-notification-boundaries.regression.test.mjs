import { afterEach, beforeEach, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { checkNotificationBoundaries } from "./check-notification-boundaries.mjs";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

let sandbox;

function createCleanFixture() {
  const dir = mkdtempSync(join(tmpdir(), "notify-boundaries-reg-"));
  mkdirSync(join(dir, "src-tauri", "src", "notification"), { recursive: true });
  mkdirSync(join(dir, "src-tauri", "src", "ipc"), { recursive: true });
  mkdirSync(join(dir, "src-tauri", "capabilities"), { recursive: true });
  mkdirSync(join(dir, "ui", "src", "mail", "app", "hooks"), { recursive: true });
  mkdirSync(join(dir, "ui", "src", "components"), { recursive: true });
  mkdirSync(join(dir, "crates", "ferryx-notify", "src"), { recursive: true });
  mkdirSync(join(dir, "contracts"), { recursive: true });

  writeFileSync(join(dir, "src-tauri", "Cargo.toml"), '[package]\nname = "ferryx"\n');
  writeFileSync(
    join(dir, "src-tauri", "capabilities", "default.json"),
    JSON.stringify({ identifier: "default", permissions: ["core:default"] }),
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

test("Rule 1 regression: catches braced and aliased notify_rust imports outside notification/", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "braced.rs"),
    "use notify_rust::{Notification};\npub fn leak() { let _ = Notification::new(); }\n",
  );
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "aliased.rs"),
    "use notify_rust as nr;\npub fn leak() { let _ = nr::Notification::new(); }\n",
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]")).length).toBeGreaterThanOrEqual(2);
});

test("Rule 3 regression: catches multiline BroadcastChannel/storage listeners and unprefixed attention localStorage", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "MultilineSync.tsx"),
    [
      "const ch = new BroadcastChannel(",
      '  "ferryx-attention"',
      ");",
      'window.addEventListener("storage", (e) => {',
      '  if (e.key === "attention") syncBadge();',
      "});",
      'localStorage.setItem("ferryx.attention.unread", "3");',
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 3]")).length).toBeGreaterThanOrEqual(3);
});

test("Rule 4 regression: catches new globalThis.Notification(...) outside exempted Mail fallback", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "GlobalNotif.tsx"),
    'export function f() { new globalThis.Notification("hi"); }\n',
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 4]")).length).toBe(1);
});

test("Rule 1 regression: catches NotificationAudioPlayer::new() and ignores braces inside raw strings & nested block comments in #[cfg(test)]", () => {
  writeFileSync(
    join(sandbox, "src-tauri", "src", "ipc", "cfg_brace_trap.rs"),
    [
      "#[cfg(test)]",
      "mod tests {",
      '    const S: &str = r#"{ /* "#;',
      "    /* nested /* { */ } */",
      "    fn test_only() { let _ = NotificationAudioPlayer::new(); }",
      "}",
      "pub fn prod_leak() {",
      "    let _ = NotificationAudioPlayer::new();",
      "}",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 1]")).length).toBe(1);
});

test("Rule 3 & Rule 4 regression: regex literal with /* or quote does not mask following violations", () => {
  writeFileSync(
    join(sandbox, "ui", "src", "components", "RegexMask.tsx"),
    [
      "export function strip(s: string) {",
      "  const x = s.replace(/\\/\\*|['\"]/g, '');",
      '  const ch = new BroadcastChannel("ferryx-attention");',
      '  new Notification("masked?");',
      "  return [x, ch];",
      "}",
    ].join("\n"),
  );
  const violations = checkNotificationBoundaries(sandbox);
  expect(violations.filter((v) => v.startsWith("[Rule 3]")).length).toBe(1);
  expect(violations.filter((v) => v.startsWith("[Rule 4]")).length).toBe(1);
});

test("Rule 5 regression: catches stale extra fields and #[serde(rename)] drift across wire vectors", () => {
  const vectorsPath = join(sandbox, "contracts", "notification-wire-vectors.json");
  const vectors = JSON.parse(readFileSync(vectorsPath, "utf8"));
  vectors.attentionSnapshot.items[0].staleExtra = true;
  vectors.navigationTargets.pop();
  writeFileSync(vectorsPath, JSON.stringify(vectors, null, 2));

  const violations = checkNotificationBoundaries(sandbox);
  expect(
    violations.some((v) =>
      v.includes("attentionSnapshot.items[0] has extra AttentionItem field `staleExtra`"),
    ),
  ).toBe(true);
  expect(
    violations.some((v) =>
      v.includes("navigationTargets missing NavigationTarget variant `supervisorDecision`"),
    ),
  ).toBe(true);
});
