import Constants from "expo-constants";

/** True in a build for the people working on the app; app.config.ts turns it off for the stores. */
export function internalBuild(): boolean {
  return Constants.expoConfig?.extra?.internal === true;
}

/** The version and revision of this build, which a relay sees with each session. */
export function clientBuild(): string {
  const build: unknown = Constants.expoConfig?.extra?.build;
  return typeof build === "string" ? build : "dev";
}
