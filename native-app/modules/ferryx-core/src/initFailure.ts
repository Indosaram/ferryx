// Apart from the bindings: it has to answer when the Rust library cannot be loaded.
import { NativeModules } from "react-native";

/** Why Rust could not start in this process (Android), or null. Calls into it fail until it can. */
export function rustInitFailure(): string | null {
  return (NativeModules.FerryxStatus as { initFailure?: string } | undefined)?.initFailure ?? null;
}
