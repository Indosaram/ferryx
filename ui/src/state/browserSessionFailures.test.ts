import { invoke } from "@tauri-apps/api/core";
import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { createBrowser, ensureBrowser } from "../lib/browserTauri";
import { createBrowserStore } from "./browserStore";
import { markBrowserSessionFailure, useBrowserSessionFailure } from "./browserSessionFailures";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));

const store = createBrowserStore({ storage: null });
const live = (browserId: string) => ({ browserId, sessionSequence: 1 });

beforeEach(() => vi.mocked(invoke).mockReset());

describe("layout session failures", () => {
  it("clears when the id is created or adopted again by any path, a restore included", async () => {
    const { result } = renderHook(() => useBrowserSessionFailure("split-a", store));
    act(() => markBrowserSessionFailure(store, "split-a", "BROWSER_CREATE_FAILED"));
    expect(result.current).toBe("BROWSER_CREATE_FAILED");
    vi.mocked(invoke).mockResolvedValueOnce(live("split-a"));
    await act(async () => { await createBrowser({ browserId: "split-a", url: "https://example.com" }); });
    expect(result.current).toBeNull();

    act(() => markBrowserSessionFailure(store, "split-a", "BROWSER_HOST_UNAVAILABLE"));
    vi.mocked(invoke).mockImplementation(async (command) => (command === "cmd_browser_get_state" ? live("split-a") : undefined));
    await act(async () => { await ensureBrowser({ browserId: "split-a", url: "https://example.com" }); });
    expect(result.current).toBeNull();
  });

  it("keeps a failure reported while the create was still answering, and one whose create failed", async () => {
    const { result } = renderHook(() => useBrowserSessionFailure("split-b", store));
    let answer!: (state: unknown) => void;
    vi.mocked(invoke).mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    const creating = createBrowser({ browserId: "split-b", url: "https://example.com" });
    await vi.waitFor(() => expect(invoke).toHaveBeenCalled());
    act(() => markBrowserSessionFailure(store, "split-b", "BROWSER_CREATE_FAILED"));
    await act(async () => { answer(live("split-b")); await creating; });
    expect(result.current).toBe("BROWSER_CREATE_FAILED");

    vi.mocked(invoke).mockRejectedValueOnce({ code: "BROWSER_CREATE_FAILED", message: "x" });
    await act(async () => { await createBrowser({ browserId: "split-b", url: "https://example.com" }).catch(() => undefined); });
    expect(result.current).toBe("BROWSER_CREATE_FAILED");
  });
});
