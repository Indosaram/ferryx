import { Platform, Settings } from "react-native";

/** `simctl launch <device> <app> -SpikeScreen Stream -SpikeAuto 1`: a simulator cannot be tapped from a shell. */
export const launchArgument = (name: "SpikeScreen" | "SpikeAuto"): string | undefined =>
  Platform.OS === "ios" ? Settings.get(name) : undefined;
