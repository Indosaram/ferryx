import { expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import xcode from "xcode";
import entitlements from "../entitlements/index.js";
import plugin from "./index.js";

const { NOTIFY_SOURCES, addNotifySources, allowRefresh, attachLaunchers, withPushTexts } = plugin;
const root = path.join(import.meta.dir, "../../..");

/** The least an Xcode project holds: an app target, its group and its configurations. */
const PROJECT = `// !$*UTF8*$!
{
	archiveVersion = 1;
	objectVersion = 46;
	objects = {
/* Begin PBXBuildFile section */
		A00000000000000000000008 /* App.swift in Sources */ = {isa = PBXBuildFile; fileRef = A00000000000000000000007 /* App.swift */; };
/* End PBXBuildFile section */
/* Begin PBXFileReference section */
		A00000000000000000000007 /* App.swift */ = {isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = App.swift; sourceTree = "<group>"; };
/* End PBXFileReference section */
/* Begin PBXGroup section */
		A00000000000000000000001 = {isa = PBXGroup; children = (A00000000000000000000002 /* Products */, ); sourceTree = "<group>"; };
		A00000000000000000000002 /* Products */ = {isa = PBXGroup; children = (); name = Products; sourceTree = "<group>"; };
/* End PBXGroup section */
/* Begin PBXNativeTarget section */
		A00000000000000000000003 /* App */ = {isa = PBXNativeTarget; buildConfigurationList = A00000000000000000000005 /* Build configuration list for PBXNativeTarget "App" */; buildPhases = (); buildRules = (); dependencies = (); name = App; productName = App; productType = "com.apple.product-type.application"; };
/* End PBXNativeTarget section */
/* Begin PBXProject section */
		A00000000000000000000004 /* Project object */ = {isa = PBXProject; buildConfigurationList = A00000000000000000000005 /* Build configuration list for PBXProject "App" */; mainGroup = A00000000000000000000001; productRefGroup = A00000000000000000000002 /* Products */; targets = (A00000000000000000000003 /* App */, ); };
/* End PBXProject section */
/* Begin XCBuildConfiguration section */
		A00000000000000000000006 /* Release */ = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = App; }; name = Release; };
/* End XCBuildConfiguration section */
/* Begin XCConfigurationList section */
		A00000000000000000000005 /* Build configuration list for PBXProject "App" */ = {isa = XCConfigurationList; buildConfigurations = (A00000000000000000000006 /* Release */, ); defaultConfigurationIsVisible = 0; defaultConfigurationName = Release; };
/* End XCConfigurationList section */
	};
	rootObject = A00000000000000000000004 /* Project object */;
}
`;

test("the activity attaches the permission and sign-in launchers once, while it is created", () => {
  const source = "class MainActivity : ReactActivity() {\n  override fun onCreate(savedInstanceState: Bundle?) {\n    super.onCreate(null)\n  }\n}\n";
  const patched = attachLaunchers(source);
  expect(patched).toContain("super.onCreate(null)\n    com.ferryx.mobile.PushBridge.attach(this)\n    com.ferryx.mobile.MailAuthBridge.attach(this)\n");
  expect(attachLaunchers(patched)).toBe(patched);
  expect(() => attachLaunchers("class MainActivity")).toThrow("super.onCreate");
});

test("iOS may run the refresh task Rust registers, beside what other features declare", () => {
  const task = readFileSync(path.join(root, "crates/ferryx-mobile-ffi/src/push/mod.rs"), "utf8").match(/REFRESH_TASK_ID: &str = "([^"]+)"/)[1];
  const plist = allowRefresh(allowRefresh({ UIBackgroundModes: ["remote-notification"] }));
  expect(plist).toEqual({ UIBackgroundModes: ["remote-notification", "fetch"], BGTaskSchedulerPermittedIdentifiers: [task] });
});

test("the app holds every text the relay's pushes name", () => {
  const config = withPushTexts({ name: "x", slug: "x", locales: { en: { CFBundleDisplayName: "x" } } });
  expect(config.locales.en.CFBundleDisplayName).toBe("x");
  expect(Object.keys(config.locales.en.ios["Localizable.strings"]).sort()).toEqual(["mail_attention_body", "mail_new_body", "mail_no_subject", "mail_slot_count"]);
});

test("the notify extension compiles the mail alert handler, and a build without extensions is left alone", () => {
  for (const source of NOTIFY_SOURCES) expect(existsSync(source)).toBe(true);
  const file = path.join(mkdtempSync(path.join(tmpdir(), "mail-background-")), "project.pbxproj");
  writeFileSync(file, PROJECT);
  const project = xcode.project(file);
  project.parseSync();
  expect(addNotifySources(project)).toBe(false);
  const notify = entitlements.EXTENSIONS.find(({ target }) => target === "FerryxNotify");
  entitlements.addExtension(project, notify, { sources: ["NotificationService.swift"], version: "1.0.0", buildNumber: "1" });
  expect(addNotifySources(project)).toBe(true);
  addNotifySources(project);
  const target = project.pbxNativeTargetSection()[project.findTargetKey('"FerryxNotify"')];
  const phase = target.buildPhases.map(({ value }) => project.hash.project.objects.PBXSourcesBuildPhase[value]).find(Boolean);
  expect(phase.files.map(({ comment }) => comment.split(" ")[0])).toEqual(["NotificationService.swift", "MailAlert.swift", "MailAlertHandler.swift"]);
});
