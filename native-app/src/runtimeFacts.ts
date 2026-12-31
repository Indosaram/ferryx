import { NativeModules, Platform } from "react-native";

import { version } from "../package.json";

export type RuntimeFact = { label: string; value: string };

/** What this build runs on, read from the running app rather than from its configuration. */
export function runtimeFacts(): RuntimeFact[] {
  const { major, minor, patch } = Platform.constants.reactNativeVersion;
  const scriptUrl: unknown = NativeModules.SourceCode?.getConstants?.().scriptURL;
  const fromMetro = typeof scriptUrl === "string" && /^https?:/.test(scriptUrl);
  return [
    { label: "Version", value: version },
    { label: "React Native", value: `${major}.${minor}.${patch}` },
    { label: "JavaScript engine", value: "HermesInternal" in globalThis ? "Hermes" : "Other" },
    { label: "Renderer", value: "nativeFabricUIManager" in globalThis ? "Fabric" : "Legacy" },
    { label: "Build", value: __DEV__ ? "Development" : "Release" },
    { label: "Code", value: typeof scriptUrl !== "string" ? "Unknown" : fromMetro ? "Development server" : "Built in" },
  ];
}
