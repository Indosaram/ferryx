import { describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { installAndroidExtensions, installPushBridge, MAIL_WORK_PROGUARD, PUSH_BRIDGE_TARGET, WORK_DEPENDENCY } from "./android-patches.mjs";
import { MAIL_FILTERING_ENTITLEMENT, patchMailFilteringEntitlements, patchMailFilteringInfoPlist, patchProjectYml } from "./ios-patches.mjs";

const mobileRoot = fileURLToPath(new URL("..", import.meta.url));
const read = file => readFileSync(path.join(mobileRoot, file), "utf8");

describe("mail alerts", () => {
  test("filtering is added to the notify extension only by its patch, once", () => {
    const entitlements = read("ios-templates/extensions/notify/FerryxNotify.entitlements");
    expect(entitlements).not.toContain(MAIL_FILTERING_ENTITLEMENT);
    const patched = patchMailFilteringEntitlements(entitlements);
    expect(patched).toContain(`<key>${MAIL_FILTERING_ENTITLEMENT}</key>`);
    expect(patchMailFilteringEntitlements(patched)).toBe(patched);
    const plist = patchMailFilteringInfoPlist(read("ios-templates/extensions/notify/Info.plist"));
    expect(plist).toContain("<key>FerryxMailFiltering</key>");
    expect(patchMailFilteringInfoPlist(plist)).toBe(plist);
    expect(() => patchMailFilteringEntitlements("")).toThrow(/entitlements/);
  });

  test("the app's localized alert strings are a source of the app target, once", () => {
    const yml = "targets:\n  app:\n    sources:\n      - path: LaunchScreen.storyboard\n    info:\n      properties:\n        LSRequiresIPhoneOS: true\n    settings:\n      base:\n        A: 1\n";
    const patched = patchProjectYml(patchProjectYml(yml), "ABCDE12345");
    expect(patched.match(/- path: MailStrings\n/g)).toHaveLength(1);
    for (const language of ["en", "ko"]) {
      expect(read(`ios-templates/MailStrings/${language}.lproj/Localizable.strings`)).toContain('"mail_no_subject"');
    }
  });

  test("the sync work and periodic job are installed without Firebase", () => {
    const gen = mkdtempSync(path.join(tmpdir(), "ferryx-mail-work-"));
    try {
      installPushBridge(mobileRoot, gen);
      const installed = installAndroidExtensions(mobileRoot, gen, { fcm: false });
      for (const name of ["MailPolicy", "MailSyncWork", "MailPeriodicWork"]) {
        expect(installed).toContain(path.join(gen, `app/src/main/java/com/ferryx/mobile/${name}.kt`));
      }
      for (const directory of ["values", "values-ko"]) {
        expect(existsSync(path.join(gen, "app/src/main/res", directory, "mail_strings.xml"))).toBe(true);
      }
      expect(existsSync(path.join(gen, PUSH_BRIDGE_TARGET))).toBe(true);
      expect(readFileSync(path.join(gen, MAIL_WORK_PROGUARD), "utf8")).toContain("com.ferryx.mobile.MailPeriodicWork");
      expect(WORK_DEPENDENCY.startsWith("androidx.work:")).toBe(true);
    } finally {
      rmSync(gen, { recursive: true, force: true });
    }
  });
});
