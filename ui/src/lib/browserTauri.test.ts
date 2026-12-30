import { invoke } from "@tauri-apps/api/core";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  captureBrowserStill,
  captureBrowserThumbnail,
  browserAutomationAct,
  browserAutomationSnapshot,
  browserDownloadErrorRegistered,
  browserTabSelectIndex,
  browserWorkspaceSelectIndex,
  closeBrowser,
  createBrowser,
  describeInstalledCookieImportBlock,
  downloadBrowserUrlToFolder,
  extractBrowserCookieImportReason,
  formatBrowserCookieImportError,
  getBrowserCookieImportActionableMessage,
  goBackBrowser,
  goForwardBrowser,
  installBrowserEngineBundledFirst,
  openExternalUrl,
  importInstalledBrowserCookies,
  isBrowserTabShortcutAction,
  reloadBrowser,
  revealDownloadedFile,
  setBrowserBounds,
  setBrowserAppearance,
  setBrowserVisible,
  onBrowserPageFocused,
  onBrowserShortcutRequested,
  requestBrowserShortcut,
  type BrowserPageFocusedPayload,
  type BrowserShortcutRequestedPayload,
} from "./browserTauri";
import { DEFAULT_BROWSER_SETTINGS, saveBrowserSettings, setChromiumEngineAvailable } from "./browserSettings";
import type { BrowserAutomationRequest, BrowserAutomationSnapshot } from "./types";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

// One Tauri event bus shared by every app window: `emit` reaches all of their listeners, while
// `emitTo(target, ...)` reaches listeners scoped to that target label.
const tauriBus = vi.hoisted(() => {
  type RegisteredListener = {
    target?: string;
    handler: (event: { payload: unknown }) => void;
  };
  const listeners = new Map<string, Set<RegisteredListener>>();
  const lastOptions = new Map<string, { target?: string } | undefined>();
  return {
    listeners,
    lastOptions,
    listen: async (
      name: string,
      handler: (event: { payload: unknown }) => void,
      options?: { target?: string },
    ) => {
      lastOptions.set(name, options);
      const set = listeners.get(name) ?? new Set();
      const entry: RegisteredListener = { target: options?.target, handler };
      set.add(entry);
      listeners.set(name, set);
      return () => { set.delete(entry); };
    },
    emit: async (name: string, payload: unknown) => {
      for (const entry of listeners.get(name) ?? []) entry.handler({ payload });
    },
    emitTo: async (target: string, name: string, payload: unknown) => {
      for (const entry of listeners.get(name) ?? []) {
        if (!entry.target || entry.target === target) entry.handler({ payload });
      }
    },
  };
});
vi.mock("@tauri-apps/api/event", () => ({ listen: tauriBus.listen, emit: tauriBus.emit }));

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

describe("browser shortcut requests", () => {
  it("delivers a window's own request to its listeners only, never to another window", async () => {
    const thisWindow = vi.fn<(payload: BrowserShortcutRequestedPayload) => void>();
    const unlisten = await onBrowserShortcutRequested(thisWindow);
    // The second window's onBrowserShortcutRequested subscribes through the shared Tauri bus.
    const otherWindow = vi.fn();
    const unlistenOther = await tauriBus.listen("browser_shortcut_requested", (event) => otherWindow(event.payload));

    requestBrowserShortcut({ browserId: "b-1", action: "sidebar-toggle" });
    expect(thisWindow).toHaveBeenCalledWith({ browserId: "b-1", action: "sidebar-toggle" });
    expect(otherWindow).not.toHaveBeenCalled();

    // Native guest shortcuts still arrive through the Tauri event.
    await tauriBus.emit("browser_shortcut_requested", { browserId: "b-1", action: "reload" });
    expect(thisWindow).toHaveBeenLastCalledWith({ browserId: "b-1", action: "reload" });

    unlisten();
    unlistenOther();
    requestBrowserShortcut({ browserId: "b-1", action: "sidebar-toggle" });
    await tauriBus.emit("browser_shortcut_requested", { browserId: "b-1", action: "reload" });
    expect(thisWindow).toHaveBeenCalledTimes(2);
  });
});

describe("browser page focus", () => {
  afterEach(() => {
    delete (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    window.history.replaceState(null, "", "/");
  });

  it("scopes browser_page_focused to this window and ignores other windows' emitTo events", async () => {
    (globalThis as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    window.history.replaceState(null, "", "/?window=ws-two");

    const listener = vi.fn<(payload: BrowserPageFocusedPayload) => void>();
    const unlisten = await onBrowserPageFocused(listener);
    expect(tauriBus.lastOptions.get("browser_page_focused")).toEqual({ target: "ws-two" });

    await tauriBus.emitTo("main", "browser_page_focused", { browserId: "tab-other" });
    expect(listener).not.toHaveBeenCalled();

    await tauriBus.emitTo("ws-two", "browser_page_focused", { browserId: "tab-2" });
    expect(listener).toHaveBeenCalledTimes(1);
    expect(listener).toHaveBeenCalledWith({ browserId: "tab-2" });

    unlisten();
    await tauriBus.emitTo("ws-two", "browser_page_focused", { browserId: "tab-3" });
    expect(listener).toHaveBeenCalledTimes(1);
  });
});

describe("browser thumbnails", () => {
  it("asks for a page-sized still in device pixels", async () => {
    vi.mocked(invoke).mockResolvedValueOnce("data:image/jpeg;base64,anBn");
    await expect(captureBrowserStill("tab-a", 1600, 1200)).resolves.toBe("data:image/jpeg;base64,anBn");
    expect(invoke).toHaveBeenLastCalledWith("cmd_browser_capture_still", { browserId: "tab-a", width: 1600, height: 1200 });
  });

  it("invokes native thumbnail capture and preserves typed platform refusals", async () => {
    vi.mocked(invoke).mockResolvedValueOnce("data:image/png;base64,cG5n");
    await expect(captureBrowserThumbnail("tab-a")).resolves.toBe("data:image/png;base64,cG5n");
    expect(invoke).toHaveBeenLastCalledWith("cmd_browser_capture_thumbnail", { browserId: "tab-a" });
    const refusal = { code: "UNSUPPORTED", message: "Native capture unavailable" };
    vi.mocked(invoke).mockRejectedValueOnce(refusal);
    await expect(captureBrowserThumbnail("tab-b")).rejects.toBe(refusal);
  });
});

describe("browser appearance", () => {
  it("sends the appearance as one camelCase argument cmd_browser_set_appearance deserializes", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await setBrowserAppearance({ dark: false, system: true, background: "#fafafa" });
    expect(invoke).toHaveBeenLastCalledWith("cmd_browser_set_appearance", {
      appearance: { dark: false, system: true, background: "#fafafa" },
    });
  });
});

describe("browser tab shortcut helpers", () => {
  it("classifies guest-forwarded tab actions", () => {
    expect(isBrowserTabShortcutAction("tab-next")).toBe(true);
    expect(isBrowserTabShortcutAction("tab-previous")).toBe(true);
    expect(isBrowserTabShortcutAction("tab-select-1")).toBe(true);
    expect(isBrowserTabShortcutAction("tab-select-9")).toBe(true);
    expect(isBrowserTabShortcutAction("tab-select-0")).toBe(false);
    expect(isBrowserTabShortcutAction("tab-select-10")).toBe(false);
    expect(isBrowserTabShortcutAction("find")).toBe(false);
  });

  it("maps tab-select actions to zero-based indices", () => {
    expect(browserTabSelectIndex("tab-select-1")).toBe(0);
    expect(browserTabSelectIndex("tab-select-9")).toBe(8);
    expect(browserTabSelectIndex("tab-select-0")).toBeNull();
    expect(browserTabSelectIndex("tab-next")).toBeNull();
    expect(browserTabSelectIndex("find")).toBeNull();
  });

  it("maps workspace-select actions to zero-based indices", () => {
    expect(browserWorkspaceSelectIndex("workspace-select-1")).toBe(0);
    expect(browserWorkspaceSelectIndex("workspace-select-9")).toBe(8);
    expect(browserWorkspaceSelectIndex("workspace-select-0")).toBeNull();
    expect(browserWorkspaceSelectIndex("tab-next")).toBeNull();
  });
});

describe("browser native lifecycle queue", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("serializes Fast Refresh hide/show and close operations for the same child webview", async () => {
    const first = deferred();
    const invoked = deferred();
    vi.mocked(invoke).mockImplementation((command) => {
      if (command === "cmd_browser_set_visible" && vi.mocked(invoke).mock.calls.length === 1) {
        invoked.resolve();
        return first.promise;
      }
      return Promise.resolve();
    });

    const hidePromise = setBrowserVisible("browser-hmr", false);
    const showPromise = setBrowserVisible("browser-hmr", true);
    const closePromise = closeBrowser("browser-hmr");

    await invoked.promise;
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenNthCalledWith(1, "cmd_browser_set_visible", {
      browserId: "browser-hmr",
      visible: false,
    });

    first.resolve();
    await Promise.all([hidePromise, showPromise, closePromise]);

    expect(invoke).toHaveBeenNthCalledWith(2, "cmd_browser_set_visible", {
      browserId: "browser-hmr",
      visible: true,
    });
    expect(invoke).toHaveBeenNthCalledWith(3, "cmd_browser_close", {
      browserId: "browser-hmr",
    });
  });

  it("sends the session a close is for, so the host can keep a newer session of the id", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    await closeBrowser("browser-reborn", 4);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_close", { browserId: "browser-reborn", sessionSequence: 4 });
  });
});

describe("setBrowserBounds retry on WebviewNotFound", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.mocked(invoke).mockReset();
  });
  afterEach(() => vi.useRealTimers());

  it("retries when WebviewNotFound is returned and succeeds once the webview is ready", async () => {
    let callCount = 0;
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === "cmd_browser_set_bounds") {
        callCount++;
        if (callCount < 3) {
          throw { code: "WEBVIEW_NOT_FOUND", message: "Webview not found: browser-1" };
        }
        return undefined;
      }
      return undefined;
    });

    const bounds = { x: 0, y: 50, width: 800, height: 550 };
    const result = setBrowserBounds("browser-1", bounds, 5, 1);
    await vi.runAllTimersAsync();
    await result;

    expect(callCount).toBe(3);
    expect(invoke).toHaveBeenCalledTimes(3);
    expect(invoke).toHaveBeenLastCalledWith("cmd_browser_set_bounds", {
      browserId: "browser-1",
      bounds,
    });
  });

  it("throws after exhausting retries if webview never appears", async () => {
    vi.mocked(invoke).mockImplementation(async () => {
      throw { code: "WEBVIEW_NOT_FOUND", message: "Webview not found: browser-missing" };
    });

    const bounds = { x: 0, y: 50, width: 800, height: 550 };
    const assertion = expect(setBrowserBounds("browser-missing", bounds, 3, 1)).rejects.toMatchObject({
      code: "WEBVIEW_NOT_FOUND",
    });
    await vi.runAllTimersAsync();
    await assertion;

    expect(invoke).toHaveBeenCalledTimes(4); // initial + 3 retries
  });

  it("fails immediately without retrying on other errors", async () => {
    vi.mocked(invoke).mockImplementation(async () => {
      throw { code: "BROWSER_NOT_FOUND", message: "Browser not found: bad-id" };
    });

    const bounds = { x: 0, y: 50, width: 800, height: 550 };
    await expect(setBrowserBounds("bad-id", bounds, 5, 1)).rejects.toMatchObject({
      code: "BROWSER_NOT_FOUND",
    });

    expect(invoke).toHaveBeenCalledTimes(1);
  });
});

describe("browser OS and engine IPC", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("preserves URL query separators at the OS command boundary", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    const url = "https://example.test/?a=1&b=2";
    await openExternalUrl(url);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("cmd_browser_open_external", { url });
  });

  it("targets the selected engine for back and forward", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    await goBackBrowser("browser-focused");
    await goForwardBrowser("browser-focused");
    expect(vi.mocked(invoke).mock.calls).toEqual([
      ["cmd_browser_go_back", { browserId: "browser-focused" }],
      ["cmd_browser_go_forward", { browserId: "browser-focused" }],
    ]);
  });

  it("carries the cache-bypass request on the reload command", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    await reloadBrowser("browser-focused", { ignoreCache: true });
    expect(vi.mocked(invoke).mock.calls).toEqual([
      ["cmd_browser_reload", { browserId: "browser-focused", ignoreCache: true }],
    ]);
  });

  it("asks for a soft reload when the caller requests no cache bypass", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    await reloadBrowser("browser-focused");
    expect(vi.mocked(invoke).mock.calls).toEqual([
      ["cmd_browser_reload", { browserId: "browser-focused", ignoreCache: false }],
    ]);
  });

  it("propagates typed unsupported input instead of reporting keypress success", async () => {
    vi.mocked(invoke).mockRejectedValue({ code: "UNSUPPORTED", message: "native input unavailable" });
    await expect(browserAutomationAct({ browserId: "browser-focused", generation: 1,
      action: { type: "keypress", key: "Backspace" },
    })).rejects.toMatchObject({ code: "UNSUPPORTED" });
  });
});

describe("installBrowserEngineBundledFirst", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("installs the bundled payload first and never downloads", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({ state: "installed", version: "156.2.0-ferryx.3" });
    const status = await installBrowserEngineBundledFirst();
    expect(status).toEqual({ state: "installed", version: "156.2.0-ferryx.3" });
    expect(vi.mocked(invoke).mock.calls).toEqual([["cmd_browser_engine_install_bundled"]]);
  });

  it("reports an already-active engine without a reinstall or a download", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({ state: "installed", version: "156.2.0-ferryx.3" });
    const status = await installBrowserEngineBundledFirst();
    expect(status.state).toBe("installed");
    expect(invoke).toHaveBeenCalledExactlyOnceWith("cmd_browser_engine_install_bundled");
    expect(vi.mocked(invoke).mock.calls.some(([name]) => name === "cmd_browser_engine_install")).toBe(false);
  });

  it("falls back to the on-demand download when the build carries no payload", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce({ state: "notInstalled" })
      .mockResolvedValueOnce({ state: "installed", version: "156.2.0-ferryx.3" });
    const status = await installBrowserEngineBundledFirst();
    expect(status.state).toBe("installed");
    expect(vi.mocked(invoke).mock.calls).toEqual([
      ["cmd_browser_engine_install_bundled"],
      ["cmd_browser_engine_install"],
    ]);
  });

  it("falls back to the on-demand download when the bundled payload fails verification", async () => {
    vi.mocked(invoke)
      .mockRejectedValueOnce({ code: "BROWSER_ENGINE_INSTALL_FAILED", message: "tampered", details: { reason: "checksumMismatch" } })
      .mockResolvedValueOnce({ state: "installed", version: "156.2.0-ferryx.3" });
    const status = await installBrowserEngineBundledFirst();
    expect(status.state).toBe("installed");
    expect(vi.mocked(invoke).mock.calls).toEqual([
      ["cmd_browser_engine_install_bundled"],
      ["cmd_browser_engine_install"],
    ]);
  });

  it("surfaces the on-demand failure when neither path installs", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce({ state: "notInstalled" })
      .mockRejectedValueOnce({ code: "BROWSER_ENGINE_INSTALL_FAILED", message: "no network", details: { reason: "network" } });
    await expect(installBrowserEngineBundledFirst()).rejects.toMatchObject({ code: "BROWSER_ENGINE_INSTALL_FAILED" });
  });
});

describe("browser automation ipc", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("invokes cmd_browser_automation_snapshot with browserId and returns snapshot", async () => {
    const expectedSnapshot: BrowserAutomationSnapshot = {
      browserId: "browser-1",
      generation: 3,
      url: "https://example.com",
      title: "Example Domain",
      elements: [
        {
          reference: "e1",
          role: "link",
          name: "More information...",
          tagName: "a",
        },
      ],
    };

    vi.mocked(invoke).mockResolvedValueOnce(expectedSnapshot);

    const snapshot = await browserAutomationSnapshot("browser-1");

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_automation_snapshot", {
      browserId: "browser-1",
    });
    expect(snapshot).toEqual(expectedSnapshot);
  });

  it("invokes cmd_browser_automation_act with click request", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(undefined);

    const request: BrowserAutomationRequest = {
      browserId: "browser-1",
      generation: 3,
      action: {
        type: "click",
        reference: "e1",
      },
    };

    await browserAutomationAct(request);

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_automation_act", { request });
  });

  it("invokes cmd_browser_automation_act with fill request", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(undefined);

    const request: BrowserAutomationRequest = {
      browserId: "browser-1",
      generation: 3,
      action: {
        type: "fill",
        reference: "e2",
        value: "hello world",
      },
    };

    await browserAutomationAct(request);

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_automation_act", { request });
  });

  it("invokes cmd_browser_automation_act with keypress request", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(undefined);

    const request: BrowserAutomationRequest = {
      browserId: "browser-1",
      generation: 3,
      action: {
        type: "keypress",
        key: "Enter",
      },
    };

    await browserAutomationAct(request);

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_automation_act", { request });
  });

  it("invokes cmd_browser_import_installed_cookies with source and profile", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({ importedCount: 42, skippedCount: 5 });

    const result = await importInstalledBrowserCookies("default", "chrome", "Profile 1");

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_import_installed_cookies", {
      request: {
        profileId: "default",
        source: "chrome",
        sourceProfile: "Profile 1",
      },
    });
    expect(result).toEqual({ importedCount: 42, skippedCount: 5 });
  });

  it("keeps the app-bound refusal from a mixed v10-imported / v20-refused import", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({
      importedCount: 3,
      skippedCount: 2,
      blocked: { reason: "app-bound-key-refused", skippedCount: 2, hresult: "0x8004A007" },
    });

    const result = await importInstalledBrowserCookies("default", "chrome");

    expect(result.importedCount).toBeGreaterThan(0);
    expect(result.blocked).toEqual({
      reason: "app-bound-key-refused",
      skippedCount: 2,
      hresult: "0x8004A007",
    });
    expect(describeInstalledCookieImportBlock(result.blocked)).toBe(
      "app-bound-key-refused (0x8004A007): Chrome refused to release its app-bound cookies to Ferryx, so those were skipped; sign in again on the sites that need them.",
    );
  });

  it("invokes cmd_browser_download_to_folder with the tab and url", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({ id: "d1", status: "completed" });

    await downloadBrowserUrlToFolder("browser-1", "https://e.test/a.zip");

    expect(invoke).toHaveBeenCalledWith("cmd_browser_download_to_folder", {
      browserId: "browser-1",
      url: "https://e.test/a.zip",
    });
  });

  it("reveals a saved download through cmd_path_reveal", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(undefined);

    await revealDownloadedFile("/home/me/Downloads/a.zip");

    expect(invoke).toHaveBeenCalledWith("cmd_path_reveal", { path: "/home/me/Downloads/a.zip" });
  });
});

describe("browserDownloadErrorRegistered", () => {
  it("is true only when the host says the registry took the download", () => {
    expect(browserDownloadErrorRegistered({
      code: "BROWSER_DOWNLOAD_FAILED",
      message: "Browser download failed: server returned HTTP 404",
      details: { downloadRegistered: true, downloadId: "dl-1" },
    })).toBe(true);
  });

  it("is false for a refusal before registration and for errors without the signal", () => {
    expect(browserDownloadErrorRegistered({
      code: "BROWSER_DOWNLOAD_FAILED",
      message: "refused",
      details: { downloadRegistered: false },
    })).toBe(false);
    expect(browserDownloadErrorRegistered({ code: "BROWSER_DOWNLOAD_FAILED", message: "refused" })).toBe(false);
    expect(browserDownloadErrorRegistered({ details: { downloadRegistered: "true" } })).toBe(false);
    expect(browserDownloadErrorRegistered({ details: null })).toBe(false);
    expect(browserDownloadErrorRegistered("BROWSER_DOWNLOAD_FAILED")).toBe(false);
    expect(browserDownloadErrorRegistered(null)).toBe(false);
  });
});

describe("browser cookie import error formatting and reasoning", () => {
  it("formats realistic keychain-denied IPC payload with actionable guidance", () => {
    const error = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      message: "keychain-denied: Keychain access for Chrome Safe Storage failed",
      details: { reason: "keychain-denied" },
    };

    expect(extractBrowserCookieImportReason(error)).toBe("keychain-denied");
    expect(formatBrowserCookieImportError(error)).toBe(
      "keychain-denied: Allow Keychain access in the macOS prompt to import cookies.",
    );
  });

  it("formats realistic no-tab IPC payload with actionable guidance", () => {
    const error = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      message: "open a browser tab using the default profile before importing cookies",
      details: { reason: "no-tab" },
    };

    expect(extractBrowserCookieImportReason(error)).toBe("no-tab");
    expect(formatBrowserCookieImportError(error)).toBe(
      "no-tab: Open a browser tab using this profile before importing cookies.",
    );
  });

  it("formats no-profile IPC payload with actionable message", () => {
    const error = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      message: "no-profile: directory missing",
      details: { reason: "no-profile" },
    };

    expect(extractBrowserCookieImportReason(error)).toBe("no-profile");
    expect(formatBrowserCookieImportError(error)).toBe(
      "no-profile: Browser profile directory or cookie database was not found.",
    );
  });

  it("formats no-cookies and unsupported-platform payloads with actionable messages", () => {
    const noCookiesError = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      details: { reason: "no-cookies" },
    };
    expect(formatBrowserCookieImportError(noCookiesError)).toBe(
      "no-cookies: No importable cookies found in the selected profile.",
    );

    const unsupportedPlatformError = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      details: { reason: "unsupported-platform" },
    };
    expect(formatBrowserCookieImportError(unsupportedPlatformError)).toBe(
      "unsupported-platform: Installed browser cookie import is not supported on this platform.",
    );

    const genericFailedError = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      details: { reason: "cookie-import-failed" },
    };
    expect(formatBrowserCookieImportError(genericFailedError)).toBe(
      "cookie-import-failed: Failed to import cookies from browser profile.",
    );
  });

  it("formats an app-bound refusal with the reason and its measured hresult", () => {
    const error = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      message:
        "app-bound-key-refused: the browser refused its app-bound key (HRESULT 0x8004A007); its app-bound cookies cannot be decrypted",
      details: { reason: "app-bound-key-refused", hresult: "0x8004A007" },
    };

    expect(extractBrowserCookieImportReason(error)).toBe("app-bound-key-refused");
    expect(formatBrowserCookieImportError(error)).toBe(
      "app-bound-key-refused: Chrome refused to release its app-bound cookies to Ferryx, so those were skipped; sign in again on the sites that need them.",
    );
  });

  it("formats custom reason without actionable mapping as reason alone", () => {
    const customError = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      details: { reason: "custom-source-failure" },
    };

    expect(extractBrowserCookieImportReason(customError)).toBe("custom-source-failure");
    expect(formatBrowserCookieImportError(customError)).toBe("custom-source-failure");
  });

  it("preserves raw error code semantics when details reason is missing", () => {
    const failedCodeOnly = {
      code: "BROWSER_COOKIE_IMPORT_FAILED",
      message: "Cookie import failed",
    };

    expect(extractBrowserCookieImportReason(failedCodeOnly)).toBeNull();
    expect(formatBrowserCookieImportError(failedCodeOnly)).toBe("BROWSER_COOKIE_IMPORT_FAILED");
  });

  it("preserves Error message and string errors when code and reason are absent", () => {
    expect(formatBrowserCookieImportError(new Error("Disk read error"))).toBe("Disk read error");
    expect(formatBrowserCookieImportError("Plain string failure")).toBe("Plain string failure");
    expect(formatBrowserCookieImportError({ message: "Only message provided" })).toBe("Only message provided");
  });

  it("falls back to UNKNOWN_ERROR for null, undefined, or empty payload", () => {
    expect(formatBrowserCookieImportError(null)).toBe("UNKNOWN_ERROR");
    expect(formatBrowserCookieImportError(undefined)).toBe("UNKNOWN_ERROR");
    expect(formatBrowserCookieImportError({})).toBe("UNKNOWN_ERROR");
    expect(formatBrowserCookieImportError("   ")).toBe("UNKNOWN_ERROR");
  });

  it("getBrowserCookieImportActionableMessage returns null for unrecognized reasons", () => {
    expect(getBrowserCookieImportActionableMessage("unknown-reason")).toBeNull();
  });

  it("describeInstalledCookieImportBlock is null unless a named block was reported", () => {
    expect(describeInstalledCookieImportBlock(undefined)).toBeNull();
    expect(describeInstalledCookieImportBlock(null)).toBeNull();
    expect(describeInstalledCookieImportBlock({ reason: "  " })).toBeNull();
    expect(describeInstalledCookieImportBlock({ reason: "custom-block" })).toBe("custom-block");
    expect(describeInstalledCookieImportBlock({ reason: "custom-block", hresult: "0x1" })).toBe(
      "custom-block (0x1)",
    );
  });
});

describe("createBrowser named profiles on macOS", () => {
  let platformDescriptor: PropertyDescriptor | undefined;
  let userAgentDescriptor: PropertyDescriptor | undefined;

  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    platformDescriptor = Object.getOwnPropertyDescriptor(navigator, "platform");
    userAgentDescriptor = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "platform", { configurable: true, value: "MacIntel" });
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
    });
    setChromiumEngineAvailable(false);
    saveBrowserSettings({ profiles: [...DEFAULT_BROWSER_SETTINGS.profiles, { id: "work", name: "Work" }] });
  });

  afterEach(() => {
    setChromiumEngineAvailable(false);
    window.localStorage.clear();
    if (platformDescriptor) Object.defineProperty(navigator, "platform", platformDescriptor);
    else delete (navigator as unknown as Record<string, unknown>).platform;
    if (userAgentDescriptor) Object.defineProperty(navigator, "userAgent", userAgentDescriptor);
    else delete (navigator as unknown as Record<string, unknown>).userAgent;
  });

  function engineStatus(state: "installed" | "notInstalled") {
    vi.mocked(invoke).mockImplementation(async (command: string, args?: unknown) => {
      if (command === "cmd_browser_engine_status") return state === "installed" ? { state, version: "156.2.0-ferryx.2" } : { state };
      if (command === "cmd_browser_create") {
        const { request } = args as { request: { profile: string; url: string } };
        return { browserId: "tab-work", url: request.url, profileId: request.profile, engine: "chromium" };
      }
      return undefined;
    });
  }

  function createdProfile(): unknown {
    const call = vi.mocked(invoke).mock.calls.find(([command]) => command === "cmd_browser_create");
    return (call?.[1] as { request: { profile: string } } | undefined)?.request.profile;
  }

  it("keeps a named profile when a tab opens before the startup engine sync and the engine is bundled", async () => {
    engineStatus("installed");
    await createBrowser({ url: "https://example.com/", profile: "work" });
    expect(createdProfile()).toBe("work");
  });

  it("preserves a named profile on macOS even when the Chromium engine is not yet installed", async () => {
    engineStatus("notInstalled");
    await createBrowser({ url: "https://example.com/", profile: "work" });
    expect(createdProfile()).toBe("work");
  });
});
