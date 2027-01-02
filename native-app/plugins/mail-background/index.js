// What the mail module (modules/ferryx-mail-background) needs in the generated projects: Android's
// result launchers, iOS's background refresh, the texts of the relay's pushes, and the mail alert
// handler inside the notify extension. Its plugin entry stands before ./plugins/entitlements,
// because mods run from the last plugin to the first and the extension targets must exist.
const fs = require("node:fs");
const path = require("node:path");
const { withInfoPlist, withMainActivity, withXcodeProject } = require("expo/config-plugins");

const ATTACH = ["com.ferryx.mobile.PushBridge.attach(this)", "com.ferryx.mobile.MailAuthBridge.attach(this)"];
/** `REFRESH_TASK_ID` in crates/ferryx-mobile-ffi/src/push/mod.rs. */
const REFRESH_TASK = "com.ferryx.mobile.refresh";
const TEMPLATES = path.join(__dirname, "../../../mobile/ios-templates");
const NOTIFY_TARGET = "FerryxNotify";
const NOTIFY_SOURCES = [
  path.join(TEMPLATES, "extensions/shared/MailAlert.swift"),
  path.join(__dirname, "../../modules/ferryx-mail-background/ios-notify/MailAlertHandler.swift"),
];

/** Android takes result launchers only while the activity is being created. */
function attachLaunchers(source) {
  const missing = ATTACH.filter(call => !source.includes(call));
  if (missing.length === 0) return source;
  const anchor = /super\.onCreate\([^)]*\)/;
  if (!anchor.test(source)) throw new Error("mail-background: MainActivity has no super.onCreate()");
  return source.replace(anchor, found => [found, ...missing].join("\n    "));
}

const withValue = (list, value) => [...new Set([...(list ?? []), value])];

function allowRefresh(plist) {
  plist.UIBackgroundModes = withValue(plist.UIBackgroundModes, "fetch");
  plist.BGTaskSchedulerPermittedIdentifiers = withValue(plist.BGTaskSchedulerPermittedIdentifiers, REFRESH_TASK);
  return plist;
}

/** Compiles the mail alert handler into the notify extension of a project that has one. */
function addNotifySources(project, sources = NOTIFY_SOURCES) {
  const target = project.findTargetKey(NOTIFY_TARGET) ?? project.findTargetKey(`"${NOTIFY_TARGET}"`);
  const group = project.findPBXGroupKey({ name: NOTIFY_TARGET });
  if (!target || !group) return false;
  for (const source of sources) {
    const file = `${NOTIFY_TARGET}/${path.basename(source)}`;
    if (!project.hasFile(file)) project.addSourceFile(file, { target }, group);
  }
  return true;
}

/** The relay's pushes name their texts by key, which iOS looks up in the app itself. */
function pushTexts() {
  const source = fs.readFileSync(path.join(TEMPLATES, "MailStrings/en.lproj/Localizable.strings"), "utf8");
  return Object.fromEntries([...source.matchAll(/^"(.+)" = "(.+)";$/gm)].map(([, key, text]) => [key, text]));
}

function withPushTexts(config) {
  const { ios, ...en } = config.locales?.en ?? {};
  config.locales = { ...config.locales, en: { ...en, ios: { ...ios, "Localizable.strings": { ...ios?.["Localizable.strings"], ...pushTexts() } } } };
  return config;
}

module.exports = function withMailBackground(config) {
  config = withMainActivity(withPushTexts(config), mod => {
    mod.modResults.contents = attachLaunchers(mod.modResults.contents);
    return mod;
  });
  config = withInfoPlist(config, mod => {
    allowRefresh(mod.modResults);
    return mod;
  });
  return withXcodeProject(config, mod => {
    if (addNotifySources(mod.modResults)) {
      const directory = path.join(mod.modRequest.platformProjectRoot, NOTIFY_TARGET);
      for (const source of NOTIFY_SOURCES) fs.copyFileSync(source, path.join(directory, path.basename(source)));
    }
    return mod;
  });
};

Object.assign(module.exports, { NOTIFY_SOURCES, addNotifySources, allowRefresh, attachLaunchers, withPushTexts });
