import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import {
  installMailNoticeBridge, MAIL_NOTICE_PROGUARD, MAIL_NOTICE_TARGET, patchManifestMailNotice,
} from "./android-mail-notice.mjs";

const mobileRoot = path.join(import.meta.dir, "..");

test("installs the notice bridge with its keep rule", () => {
  const gen = mkdtempSync(path.join(tmpdir(), "ferryx-notice-"));
  try {
    installMailNoticeBridge(mobileRoot, gen);
    expect(readFileSync(path.join(gen, MAIL_NOTICE_TARGET), "utf8")).toContain("setAndAllowWhileIdle");
    expect(readFileSync(path.join(gen, MAIL_NOTICE_PROGUARD), "utf8")).toContain("-keep class com.ferryx.mobile.MailNoticeBridge");
  } finally {
    rmSync(gen, { recursive: true, force: true });
  }
});

// ndk_context panics in a process that a push or the periodic job started without the activity.
test("notices reach the bridge without an activity", () => {
  const notices = readFileSync(path.join(mobileRoot, "../crates/ferryx-mobile-ffi/src/mail/notices_android.rs"), "utf8");
  expect(notices).toContain('push::android::with_app_class("com.ferryx.mobile.MailNoticeBridge"');
  expect(notices).not.toContain("ndk_context");
});

test("declares the receiver once, not exported", () => {
  const manifest = '<manifest>\n    <application>\n    </application>\n</manifest>';
  const patched = patchManifestMailNotice(manifest);
  expect(patchManifestMailNotice(patched)).toBe(patched);
  expect(patched).toContain('android:name=".MailNoticeReceiver" android:exported="false"');
  expect(patched.indexOf("RECEIVE_BOOT_COMPLETED")).toBeLessThan(patched.indexOf("<application>"));
});
