// What each iOS target of com.ferryx.mobile needs from its provisioning profile.
export const TEAM_ID = "5DUM8WPB4C";
export const APP_GROUP = "group.com.ferryx.mobile";
export const CARPLAY_ENTITLEMENT = "com.apple.developer.carplay-voice-based-conversation";

const APP_KEYCHAIN = `${TEAM_ID}.com.ferryx.mobile`;
const PUSH_SEAL_KEYCHAIN = `${TEAM_ID}.com.ferryx.mobile.push-seal`;

/** Only the app registers for push; the notify extension runs on the app's pushes. */
export const SIGN_TARGETS = [
  { name: "Mobile", bundleId: "com.ferryx.mobile", push: true, keychainGroups: [APP_KEYCHAIN, PUSH_SEAL_KEYCHAIN] },
  { name: "Notify", bundleId: "com.ferryx.mobile.notify", push: false, keychainGroups: [PUSH_SEAL_KEYCHAIN] },
  { name: "Share", bundleId: "com.ferryx.mobile.share", push: false, keychainGroups: [APP_KEYCHAIN] },
  { name: "Activity", bundleId: "com.ferryx.mobile.activity", push: false, keychainGroups: [APP_KEYCHAIN] },
];

export const PROFILE_KINDS = {
  adhoc: { label: "AdHoc", profileType: "IOS_APP_ADHOC", certificateTypes: ["DISTRIBUTION", "IOS_DISTRIBUTION"], devices: true },
  store: { label: "AppStore", profileType: "IOS_APP_STORE", certificateTypes: ["DISTRIBUTION", "IOS_DISTRIBUTION"], devices: false },
  development: { label: "Development", profileType: "IOS_APP_DEVELOPMENT", certificateTypes: ["DEVELOPMENT", "IOS_DEVELOPMENT"], devices: true },
};
