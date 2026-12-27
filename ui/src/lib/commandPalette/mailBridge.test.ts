// @vitest-environment node
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  getMailPaletteBridgeSnapshot,
  publishMailPaletteBridge,
  registerMailPaletteBridge,
  subscribeMailPaletteBridge,
  unregisterMailPaletteBridge,
} from "./mailBridge";

describe("mailBridge", () => {
  afterEach(() => {
    publishMailPaletteBridge(null);
  });

  it("publishes, notifies subscribers, and clears on unmount", () => {
    const listener = vi.fn();
    const unsub = subscribeMailPaletteBridge(listener);
    const handler = vi.fn();

    publishMailPaletteBridge({
      commands: [{ id: "new-email", label: "New Email", category: "compose", handler }],
    });
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getMailPaletteBridgeSnapshot()?.commands).toHaveLength(1);

    publishMailPaletteBridge(null);
    expect(listener).toHaveBeenCalledTimes(2);
    expect(getMailPaletteBridgeSnapshot()).toBeNull();
    unsub();
  });

  it("keeps desktop-mode Mail commands intact when a secondary split Mail pane mounts and unmounts", () => {
    const modeToken = Symbol("desktop-mode");
    const splitToken = Symbol("split");
    const modeCmd = { id: "mode-cmd", label: "Mode Cmd", category: "compose", handler: vi.fn() };
    const splitCmd = { id: "split-cmd", label: "Split Cmd", category: "compose", handler: vi.fn() };

    registerMailPaletteBridge(modeToken, { commands: [modeCmd] }, 2);
    expect(getMailPaletteBridgeSnapshot()?.commands[0]?.id).toBe("mode-cmd");

    registerMailPaletteBridge(splitToken, { commands: [splitCmd] }, 1);
    expect(getMailPaletteBridgeSnapshot()?.commands[0]?.id).toBe("mode-cmd");

    unregisterMailPaletteBridge(splitToken);
    expect(getMailPaletteBridgeSnapshot()?.commands[0]?.id).toBe("mode-cmd");

    unregisterMailPaletteBridge(modeToken);
    expect(getMailPaletteBridgeSnapshot()).toBeNull();
  });
});
