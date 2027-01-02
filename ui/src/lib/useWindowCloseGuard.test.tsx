import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const defaultCapability = JSON.parse(
  readFileSync(resolve(__dirname, "../../../src-tauri/capabilities/default.json"), "utf8"),
) as { permissions?: string[] };
const defaultPermissions = new Set(defaultCapability.permissions ?? []);

type CloseRequestedHandler = (event: { preventDefault: () => void }) => void;
let closeRequestedHandler: CloseRequestedHandler | null = null;
const windowUnlisten = vi.fn();
const windowDestroy = vi.fn(async () => {
  if (!defaultPermissions.has("core:window:allow-destroy")) {
    throw new Error("window.destroy not allowed without core:window:allow-destroy");
  }
});
const onCloseRequested = vi.fn(async (handler: CloseRequestedHandler) => {
  closeRequestedHandler = handler;
  return windowUnlisten;
});

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => true,
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onCloseRequested,
    destroy: windowDestroy,
  }),
}));

import { useWindowCloseGuard } from "./useWindowCloseGuard";

describe("useWindowCloseGuard", () => {
  beforeEach(() => {
    closeRequestedHandler = null;
    onCloseRequested.mockClear();
    windowUnlisten.mockClear();
    windowDestroy.mockClear();
  });

  it("keeps one close listener across rerenders and runs the latest guard from a ref", async () => {
    const first = vi.fn();
    const second = vi.fn();
    const preventDefault = vi.fn();

    const { rerender, unmount } = renderHook(
      ({ guard }: { guard: () => Promise<void> | void }) => {
        useWindowCloseGuard(guard);
      },
      { initialProps: { guard: first } },
    );
    await Promise.resolve();
    expect(onCloseRequested).toHaveBeenCalledTimes(1);
    expect(windowUnlisten).not.toHaveBeenCalled();

    rerender({ guard: second });
    await Promise.resolve();
    expect(onCloseRequested).toHaveBeenCalledTimes(1);
    expect(windowUnlisten).not.toHaveBeenCalled();

    closeRequestedHandler!({ preventDefault });
    await vi.waitFor(() => expect(windowDestroy).toHaveBeenCalledTimes(1));
    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledTimes(1);

    unmount();
    expect(windowUnlisten).toHaveBeenCalledTimes(1);
  });
});
