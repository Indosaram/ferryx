// Lightweight Vitest setup for pure-Node unit tests (no jsdom, no @testing-library/react).
import { beforeEach } from "vitest";
import { setAdvancedFeaturesFallbackForTests } from "../lib/advancedFeatures";
import { clearHmrWorkspaceState } from "../state/hmrWorkspaceState";
import { clearWorkspaceSnapshot } from "../state/workspaceSnapshotCache";

// Unit tests must explicitly supply their network responses (fail-closed offline default).
Object.defineProperty(globalThis, "fetch", {
  configurable: true,
  writable: true,
  value: async () => {
    throw new Error("Unexpected network request in unit test: mock fetch explicitly");
  },
});

beforeEach(() => {
  setAdvancedFeaturesFallbackForTests(true);
  clearHmrWorkspaceState();
  clearWorkspaceSnapshot();
});
