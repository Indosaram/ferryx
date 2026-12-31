// Gives the release app its App Group, keychain and push entitlements and adds the three extension
// targets under targets/. `expo prebuild` regenerates ios/, so all of it has to happen here.
const fs = require("node:fs");
const path = require("node:path");
const {
  withAppDelegate,
  withDangerousMod,
  withEntitlementsPlist,
  withPodfileProperties,
  withXcodeProject,
} = require("expo/config-plugins");
const { APP_GROUP, SIGN_TARGETS, TEAM_ID } = require("../../scripts/sign/targets.mjs");

const IOS_MINIMUM = "16.4";
const APP_ID = SIGN_TARGETS[0].bundleId;
const EXTENSIONS = SIGN_TARGETS.slice(1).map(target => ({
  ...target,
  target: `Ferryx${target.name}`,
  directory: target.name.toLowerCase(),
}));

function entitlementsOf({ keychainGroups, push }) {
  return {
    ...(push && { "aps-environment": "development" }),
    "com.apple.security.application-groups": [APP_GROUP],
    "keychain-access-groups": keychainGroups.map(group => group.replace(`${TEAM_ID}.`, "$(AppIdentifierPrefix)")),
  };
}

function entitlementsPlist(entitlements) {
  const strings = values => values.map(value => `\t\t<string>${value}</string>\n`).join("");
  const body = Object.entries(entitlements)
    .map(([key, value]) =>
      Array.isArray(value)
        ? `\t<key>${key}</key>\n\t<array>\n${strings(value)}\t</array>\n`
        : `\t<key>${key}</key>\n\t<string>${value}</string>\n`,
    )
    .join("");
  return `<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0">\n<dict>\n${body}</dict>\n</plist>\n`;
}

const swiftSources = directory => fs.readdirSync(directory).filter(file => file.endsWith(".swift")).sort();

/** Adds one app-extension target that the app embeds. A target that exists is left alone. */
function addExtension(project, extension, { sources, version, buildNumber }) {
  const { target: name, bundleId } = extension;
  if (project.pbxTargetByName(name)) return;
  const objects = project.hash.project.objects;
  // xcode only records that the app depends on the extension when these sections exist.
  objects.PBXTargetDependency ??= {};
  objects.PBXContainerItemProxy ??= {};

  const target = project.addTarget(name, "app_extension", name, bundleId);
  const files = sources.map(file => `${name}/${file}`);
  project.addBuildPhase(files, "PBXSourcesBuildPhase", "Sources", target.uuid);
  project.addBuildPhase([], "PBXFrameworksBuildPhase", "Frameworks", target.uuid);
  project.addBuildPhase([], "PBXResourcesBuildPhase", "Resources", target.uuid);
  const group = project.addPbxGroup([...files, `${name}/Info.plist`, `${name}/${name}.entitlements`], name);
  delete group.pbxGroup.path;
  project.addToPbxGroup(group.uuid, project.getFirstProject().firstProject.mainGroup);

  const list = objects.XCConfigurationList[target.pbxNativeTarget.buildConfigurationList];
  for (const { value } of list.buildConfigurations) {
    Object.assign(objects.XCBuildConfiguration[value].buildSettings, {
      CODE_SIGN_ENTITLEMENTS: `${name}/${name}.entitlements`,
      CURRENT_PROJECT_VERSION: `"${buildNumber}"`,
      DEVELOPMENT_TEAM: TEAM_ID,
      GENERATE_INFOPLIST_FILE: "NO",
      INFOPLIST_FILE: `${name}/Info.plist`,
      IPHONEOS_DEPLOYMENT_TARGET: IOS_MINIMUM,
      MARKETING_VERSION: `"${version}"`,
      PRODUCT_BUNDLE_IDENTIFIER: `"${bundleId}"`,
      SWIFT_VERSION: "5.0",
      TARGETED_DEVICE_FAMILY: '"1,2"',
    });
  }
}

/** The app says in the device log whether it can open the App Group, as the extensions do. */
function logAppGroup(source) {
  if (source.includes("ferryx-app-group")) return source;
  const anchor = /(didFinishLaunchingWithOptions[^{]*\{\n)/;
  if (!anchor.test(source)) throw new Error("AppDelegate has no didFinishLaunchingWithOptions to patch");
  return source.replace(
    anchor,
    `$1    NSLog("ferryx-app-group app available=%d", FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: "${APP_GROUP}") != nil ? 1 : 0)\n`,
  );
}

module.exports = function withFerryxEntitlements(config) {
  config = withPodfileProperties(config, mod => {
    mod.modResults["ios.deploymentTarget"] = IOS_MINIMUM;
    return mod;
  });
  // The development app (.next) has no App Group or push, so it gets none of this.
  if (config.ios?.bundleIdentifier !== APP_ID) return config;

  config = withEntitlementsPlist(config, mod => {
    Object.assign(mod.modResults, entitlementsOf(SIGN_TARGETS[0]));
    return mod;
  });
  config = withAppDelegate(config, mod => {
    mod.modResults.contents = logAppGroup(mod.modResults.contents);
    return mod;
  });
  config = withDangerousMod(config, [
    "ios",
    mod => {
      for (const extension of EXTENSIONS) {
        const destination = path.join(mod.modRequest.platformProjectRoot, extension.target);
        fs.cpSync(path.join(mod.modRequest.projectRoot, "targets", extension.directory), destination, { recursive: true });
        fs.writeFileSync(path.join(destination, `${extension.target}.entitlements`), entitlementsPlist(entitlementsOf(extension)));
      }
      return mod;
    },
  ]);
  return withXcodeProject(config, mod => {
    for (const extension of EXTENSIONS) {
      addExtension(mod.modResults, extension, {
        sources: swiftSources(path.join(mod.modRequest.projectRoot, "targets", extension.directory)),
        version: config.version,
        buildNumber: config.ios.buildNumber ?? "1",
      });
    }
    return mod;
  });
};

Object.assign(module.exports, { EXTENSIONS, addExtension, entitlementsOf, entitlementsPlist, logAppGroup });
