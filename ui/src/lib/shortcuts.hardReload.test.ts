import { afterEach, describe, expect, it, vi } from "vitest";
import { isHardReloadSupportedPlatform } from "./shortcuts";

describe("isHardReloadSupportedPlatform", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it.each(["darwin", "linux", "win32"])("is true on %s", (platform) => {
    vi.stubGlobal("process", { platform });
    expect(isHardReloadSupportedPlatform()).toBe(true);
  });

  it("is false on a platform without a native cache-bypassing reload", () => {
    vi.stubGlobal("process", { platform: "freebsd" });
    expect(isHardReloadSupportedPlatform()).toBe(false);
  });
});
