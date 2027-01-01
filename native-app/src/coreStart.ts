// Loads the Rust core before the app is registered. A failure is kept for the screens to say: it
// must not stop the app from opening.
import { rustInitFailure } from "../modules/ferryx-core/src/initFailure";

/** Why connections cannot work in this process, as a fixed text without paths; null when they can. */
export let coreFailure: string | null = null;

export function startCore(): void {
  coreFailure = rustInitFailure();
  // Loading would throw when Rust did not start (Android).
  if (coreFailure) return;
  try {
    // Loading the module installs its close-before-reload hook, so that no tunnel outlives the
    // JavaScript. It throws when the library or its bindings are missing or do not match.
    require("../modules/ferryx-core/src");
  } catch (error) {
    console.error("The Rust core did not load", error);
    coreFailure = `${error instanceof Error ? error.name : "Error"}: Rust could not start`;
  }
}
