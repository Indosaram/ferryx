import Constants from "expo-constants";

/** True in a build for the people working on the app; app.config.ts turns it off for the stores. */
export function internalBuild(): boolean {
  return Constants.expoConfig?.extra?.internal === true;
}
