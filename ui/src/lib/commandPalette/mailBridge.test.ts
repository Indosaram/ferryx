import { afterEach, describe, expect, it, vi } from "vitest";

import {
  getMailPaletteBridgeSnapshot,
  publishMailPaletteBridge,
  subscribeMailPaletteBridge,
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
});
