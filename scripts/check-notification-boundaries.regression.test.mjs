import { afterEach, beforeEach, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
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
