import { filePreviewController } from "./filePreview";
import type { FilePreviewSource } from "./filePreviewTypes";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { resetBrowserSettings, saveBrowserSettings } from "./browserSettings";
import {
  openTerminalToken,
  registerBuiltInBrowserLinkOpener,
  registerMiniBrowserLinkOpener,
  registerRemoteLocalhostLinkOpener,
  REMOTE_LOCALHOST_ACTION_EVENT,
  requestTerminalLinkOpen,
  resolveTokenAtCol,
  routeContextualLink,
  routeHttpLink,
  TERMINAL_LINK_ACTION_EVENT,
} from "./linkRouting";
import { openContactUri, openExternalUrl } from "./browserTauri";
import { invoke, isTauri } from "@tauri-apps/api/core";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => true),
}));

vi.mock("./browserTauri", () => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  openExternalUrl: vi.fn(() => Promise.resolve()),
  openContactUri: vi.fn(() => Promise.resolve()),
}));

beforeEach(() => {
  localStorage.clear();
  resetBrowserSettings();
  vi.mocked(openExternalUrl).mockReset().mockResolvedValue(undefined);
  vi.mocked(openContactUri).mockReset().mockResolvedValue(undefined);
});

describe("HTTP link routing", () => {
  it("routes a modifier click to the saved modifier target", async () => {
    saveBrowserSettings({ linkClickTarget: "builtin", modifierClickTarget: "external" });
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      await expect(routeHttpLink("https://example.com/docs", { modifierKey: true })).resolves.toBe("external");
      expect(openExternalUrl).toHaveBeenCalledWith("https://example.com/docs");
      expect(openBuiltIn).not.toHaveBeenCalled();
    } finally {
      unregister();
    }
  });

  it("routes ordinary links to the registered built-in browser by default", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      await expect(routeHttpLink("https://example.com/docs", { source: "app" })).resolves.toBe("builtin");
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/docs");
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      unregister();
    }
  });

  it("routes Shift-click to the system browser when the modifier setting is enabled", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      saveBrowserSettings({ shiftOpensSystemBrowser: true, openLinksInBuiltInBrowser: true });
      await expect(routeHttpLink("https://example.com", { shiftKey: true, source: "app" })).resolves.toBe("external");
      expect(openExternalUrl).toHaveBeenCalledWith("https://example.com");
      expect(openBuiltIn).not.toHaveBeenCalled();
    } finally {
      unregister();
    }
  });

  it("keeps Shift on the normal built-in route when the modifier override is disabled", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      saveBrowserSettings({ shiftOpensSystemBrowser: false, openLinksInBuiltInBrowser: true });
      await expect(routeHttpLink("https://example.com", { shiftKey: true, source: "app" })).resolves.toBe("builtin");
      expect(openBuiltIn).toHaveBeenCalledOnce();
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      unregister();
    }
  });

  it("opens system browser when built-in routing is disabled", async () => {
    saveBrowserSettings({ openLinksInBuiltInBrowser: false });
    await expect(routeHttpLink("https://example.com", { source: "markdown" })).resolves.toBe("external");
    expect(openExternalUrl).toHaveBeenCalledWith("https://example.com");
  });

  it("shows terminal actions when enabled and routes immediately when disabled", async () => {
    const actionEvents: string[] = [];
    const listener = (event: Event) => actionEvents.push((event as CustomEvent<{ url: string }>).detail.url);
    window.addEventListener(TERMINAL_LINK_ACTION_EVENT, listener);
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      saveBrowserSettings({ showTerminalLinkActions: true });
      await expect(requestTerminalLinkOpen("https://example.com/terminal")).resolves.toBe("chooser");
      expect(actionEvents).toEqual(["https://example.com/terminal"]);
      expect(openBuiltIn).not.toHaveBeenCalled();

      saveBrowserSettings({ showTerminalLinkActions: false });
      await expect(requestTerminalLinkOpen("https://example.com/direct")).resolves.toBe("builtin");
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/direct");
    } finally {
      unregister();
      window.removeEventListener(TERMINAL_LINK_ACTION_EVENT, listener);
    }
  });

  it("rejects non-http schemes before any opener is called", async () => {
    await expect(routeHttpLink("file:///etc/passwd")).rejects.toThrow(/http\(s\)/i);
    expect(openExternalUrl).not.toHaveBeenCalled();
  });
});

describe("Transient Mini Pane routing", () => {
  it("routes an explicit mini destination to the registered mini opener", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const openMini = vi.fn(() => Promise.resolve());
    const unregisterBuiltIn = registerBuiltInBrowserLinkOpener(openBuiltIn);
    const unregisterMini = registerMiniBrowserLinkOpener(openMini);
    try {
      await expect(routeHttpLink("https://example.com/peek", { destination: "mini" })).resolves.toBe("mini");
      expect(openMini).toHaveBeenCalledWith("https://example.com/peek");
      expect(openBuiltIn).not.toHaveBeenCalled();
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      unregisterMini();
      unregisterBuiltIn();
    }
  });

  it("falls back to the built-in browser when no mini opener is registered", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      await expect(routeHttpLink("https://example.com/peek", { destination: "mini" })).resolves.toBe("builtin");
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/peek");
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      unregister();
    }
  });

  it("falls back to the system browser when neither a mini nor a built-in opener exists", async () => {
    await expect(routeHttpLink("https://example.com/peek", { destination: "mini" })).resolves.toBe("external");
    expect(openExternalUrl).toHaveBeenCalledWith("https://example.com/peek");
  });

  it("routes Shift+click on a terminal link to the mini pane when Shift is not the system browser", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const openMini = vi.fn(() => Promise.resolve());
    const unregisterBuiltIn = registerBuiltInBrowserLinkOpener(openBuiltIn);
    const unregisterMini = registerMiniBrowserLinkOpener(openMini);
    try {
      saveBrowserSettings({ shiftOpensSystemBrowser: false, openLinksInBuiltInBrowser: true });
      await expect(routeHttpLink("https://example.com/shift", { shiftKey: true, source: "terminal" }))
        .resolves.toBe("mini");
      expect(openMini).toHaveBeenCalledWith("https://example.com/shift");
      expect(openBuiltIn).not.toHaveBeenCalled();
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      unregisterMini();
      unregisterBuiltIn();
    }
  });

  it("routes Shift+click from app chrome to the mini pane as well", async () => {
    const openMini = vi.fn(() => Promise.resolve());
    const unregister = registerMiniBrowserLinkOpener(openMini);
    try {
      saveBrowserSettings({ shiftOpensSystemBrowser: false });
      await expect(routeHttpLink("https://example.com/app", { shiftKey: true, source: "app" })).resolves.toBe("mini");
      expect(openMini).toHaveBeenCalledWith("https://example.com/app");
    } finally {
      unregister();
    }
  });

  it("leaves a non terminal/app source on its normal route", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const openMini = vi.fn(() => Promise.resolve());
    const unregisterBuiltIn = registerBuiltInBrowserLinkOpener(openBuiltIn);
    const unregisterMini = registerMiniBrowserLinkOpener(openMini);
    try {
      saveBrowserSettings({ shiftOpensSystemBrowser: false, openLinksInBuiltInBrowser: true });
      await expect(routeHttpLink("https://example.com/md", { shiftKey: true, source: "markdown" }))
        .resolves.toBe("builtin");
      expect(openMini).not.toHaveBeenCalled();
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/md");
    } finally {
      unregisterMini();
      unregisterBuiltIn();
    }
  });

  it("stops routing to the mini once its opener is unregistered", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregisterBuiltIn = registerBuiltInBrowserLinkOpener(openBuiltIn);
    const unregisterMini = registerMiniBrowserLinkOpener(vi.fn(() => Promise.resolve()));
    unregisterMini();
    try {
      await expect(routeHttpLink("https://example.com/after", { destination: "mini" })).resolves.toBe("builtin");
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/after");
    } finally {
      unregisterBuiltIn();
    }
  });
});

describe("resolveTokenAtCol", () => {
  it("extracts HTTP/HTTPS URLs when column lands within the URL", () => {
    const line = "See documentation at https://ferryx.dev/guide?tab=overview#sec for info";
    const token = resolveTokenAtCol(line, 25);
    expect(token).toEqual({
      type: "url",
      target: "https://ferryx.dev/guide?tab=overview#sec",
    });
  });

  it("returns null when column is outside the URL", () => {
    const line = "See documentation at https://ferryx.dev/guide for info";
    expect(resolveTokenAtCol(line, 5)).toBeNull();
    expect(resolveTokenAtCol(line, 50)).toBeNull();
  });

  it("extracts relative file path with line and column", () => {
    const line = "  --> src/components/App.tsx:42:10";
    const token = resolveTokenAtCol(line, 15);
    expect(token).toEqual({
      type: "file",
      path: "src/components/App.tsx",
      line: 42,
      col: 10,
      raw: "src/components/App.tsx:42:10",
    });
  });

  it("extracts absolute file path with line number only", () => {
    const line = "ERROR at /Users/user/project/src/main.rs:125: error found";
    const token = resolveTokenAtCol(line, 20);
    expect(token).toEqual({
      type: "file",
      path: "/Users/user/project/src/main.rs",
      line: 125,
      col: undefined,
      raw: "/Users/user/project/src/main.rs:125",
    });
  });

  it("extracts single file with extension like Cargo.toml:5", () => {
    const line = "failed to parse Cargo.toml:5";
    const token = resolveTokenAtCol(line, 20);
    expect(token).toEqual({
      type: "file",
      path: "Cargo.toml",
      line: 5,
      col: undefined,
      raw: "Cargo.toml:5",
    });
  });

  it("extracts plain file path without line or column", () => {
    const line = "Check file ./ui/package.json for dependencies";
    const token = resolveTokenAtCol(line, 18);
    expect(token).toEqual({
      type: "file",
      path: "./ui/package.json",
      raw: "./ui/package.json",
    });
  });

  it("strips enclosing quotes and brackets from path", () => {
    const line = "at Object.<anonymous> (/Users/user/index.js:15:3)";
    const token = resolveTokenAtCol(line, 30);
    expect(token).toEqual({
      type: "file",
      path: "/Users/user/index.js",
      line: 15,
      col: 3,
      raw: "/Users/user/index.js:15:3",
    });
  });

  it("handles balanced parentheses in URLs and strips trailing punctuation", () => {
    const wiki = "check https://en.wikipedia.org/wiki/Rust_(programming_language) here";
    expect(resolveTokenAtCol(wiki, 20)).toEqual({
      type: "url",
      target: "https://en.wikipedia.org/wiki/Rust_(programming_language)",
    });

    const trailingDot = "visit https://example.com/docs.";
    expect(resolveTokenAtCol(trailingDot, 15)).toEqual({
      type: "url",
      target: "https://example.com/docs",
    });
  });

  it.each([
    "https://ko.wikipedia.org/wiki/한국",
    "https://ko.wikipedia.org/wiki/C언어",
    "https://ko.wikipedia.org/wiki/2026년",
    "https://ferryx.dev/search/서울,부산",
  ])("opens the whole mixed-script URL %s", (url) => {
    expect(resolveTokenAtCol(`${url} 확인`, 10)).toEqual({ type: "url", target: url });
  });

  it("does not false-positive on IP addresses, versions, or decimal numbers", () => {
    expect(resolveTokenAtCol("Listening on 127.0.0.1:3000 ready", 16)).toBeNull();
    expect(resolveTokenAtCol("version v1.2.3 released", 10)).toBeNull();
    expect(resolveTokenAtCol("cost is 3.50 USD", 9)).toBeNull();
    expect(resolveTokenAtCol("module load foo.bar.baz here", 15)).toBeNull();
  });

  it("extracts quoted paths containing spaces", () => {
    const line = "check 'ui/my dir/config.json:10' for settings";
    expect(resolveTokenAtCol(line, 15)).toEqual({
      type: "file",
      path: "ui/my dir/config.json",
      line: 10,
      col: undefined,
      raw: "ui/my dir/config.json:10",
    });
  });

  it("extracts paths with apostrophes and escaped spaces", () => {
    const apostropheLine = "cat /Users/o'brien/file.txt";
    expect(resolveTokenAtCol(apostropheLine, 15)).toEqual({
      type: "file",
      path: "/Users/o'brien/file.txt",
      raw: "/Users/o'brien/file.txt",
    });

    const escapedSpaceLine = "open /Users/user/my\\ file.txt";
    expect(resolveTokenAtCol(escapedSpaceLine, 15)).toEqual({
      type: "file",
      path: "/Users/user/my file.txt",
      raw: "/Users/user/my file.txt",
    });
  });

  it("handles indented lines and CJK wide characters without column drift", () => {
    const indented = "        alpha/one.ts:1:1 and beta/two.ts:2:2";
    expect(resolveTokenAtCol(indented, 8)).toEqual({
      type: "file",
      path: "alpha/one.ts",
      line: 1,
      col: 1,
      raw: "alpha/one.ts:1:1",
    });

    // "日本語 src/App.tsx:1:2": "日本語 " occupies cols 0..6 (3 wide chars = 6 cols + space = 7)
    const cjkLine = "日本語 src/App.tsx:1:2";
    expect(resolveTokenAtCol(cjkLine, 7)).toEqual({
      type: "file",
      path: "src/App.tsx",
      line: 1,
      col: 2,
      raw: "src/App.tsx:1:2",
    });
  });

  it("returns null for empty or plain text without file or URL tokens", () => {
    expect(resolveTokenAtCol("", 0)).toBeNull();
    expect(resolveTokenAtCol("hello world just words", 5)).toBeNull();
  });
});

describe("openTerminalToken", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset().mockResolvedValue(true);
    vi.mocked(isTauri).mockReturnValue(true);
  });

  it("routes URL token through requestTerminalLinkOpen", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregister = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      saveBrowserSettings({ showTerminalLinkActions: false });
      const res = await openTerminalToken({
        type: "url",
        target: "https://example.com/test",
      });
      expect(res).toBe(true);
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/test");
    } finally {
      unregister();
    }
  });

  it("routes file token through cmd_open_file_path with cwd and line/col", async () => {
    const res = await openTerminalToken(
      {
        type: "file",
        path: "src/main.rs",
        line: 42,
        col: 5,
        raw: "src/main.rs:42:5",
      },
      { cwd: "/Users/user/project" },
    );
    expect(res).toBe(true);
    expect(invoke).toHaveBeenCalledWith("cmd_open_file_path", {
      path: "src/main.rs",
      cwd: "/Users/user/project",
      sessionId: undefined,
      workspaceId: null,
      editor: undefined,
      line: 42,
      col: 5,
    });
  });
  it("routes file token to a file tab event when source is provided and shiftKey is false", async () => {
    const openSpy = vi.spyOn(filePreviewController, "open").mockResolvedValue(undefined);
    const events: Array<CustomEvent> = [];
    const onOpen = (event: Event) => events.push(event as CustomEvent);
    window.addEventListener("ferryx:open-file-preview", onOpen);
    const source: FilePreviewSource = {
      leafId: "leaf-1",
      sessionId: "front-1",
      backendSessionId: "back-1",
      workspaceId: "ws-1",
    };
    const res = await openTerminalToken(
      {
        type: "file",
        path: "src/main.rs",
        line: 42,
        col: 5,
        raw: "src/main.rs:42:5",
      },
      {
        source,
        shiftKey: false,
      },
    );
    expect(res).toBe(true);
    expect(openSpy).not.toHaveBeenCalled();
    expect(events).toHaveLength(1);
    expect(events[0]?.detail).toEqual({
      source,
      request: {
        path: "src/main.rs",
        backendSessionId: "back-1",
        line: 42,
        col: 5,
      },
    });
    expect(invoke).not.toHaveBeenCalledWith("cmd_open_file_path", expect.anything());
    window.removeEventListener("ferryx:open-file-preview", onOpen);
    openSpy.mockRestore();
  });

  it("routes file token to cmd_open_file_path when shiftKey is true even if source is provided", async () => {
    const openSpy = vi.spyOn(filePreviewController, "open");
    const source: FilePreviewSource = {
      leafId: "leaf-1",
      sessionId: "front-1",
      backendSessionId: "back-1",
      workspaceId: "ws-1",
    };
    const res = await openTerminalToken(
      {
        type: "file",
        path: "src/main.rs",
        line: 42,
        col: 5,
        raw: "src/main.rs:42:5",
      },
      {
        source,
        shiftKey: true,
        cwd: "/Users/user/project",
        editor: "vscode",
      },
    );
    expect(res).toBe(true);
    expect(invoke).toHaveBeenCalledWith("cmd_open_file_path", {
      path: "src/main.rs",
      cwd: "/Users/user/project",
      sessionId: "back-1",
      workspaceId: "ws-1",
      editor: "vscode",
      line: 42,
      col: 5,
    });
    expect(openSpy).not.toHaveBeenCalled();
    openSpy.mockRestore();
  });
  it("recognizes single media and markdown file tokens (R13)", () => {
    for (const name of ["clip.mp4", "anim.webm", "photo.webp", "movie.mov", "DOC.MARKDOWN"]) {
      const token = resolveTokenAtCol(name, 2);
      expect(token).not.toBeNull();
      expect(token?.type).toBe("file");
      if (token?.type === "file") {
        expect(token.path).toBe(name);
      }
    }
  });
});

describe("Orca location suffix parsing", () => {
  it("resolves path with parenthesized line and column on error line", () => {
    const line = "error at src/app.ts(12,3): boom";
    const token = resolveTokenAtCol(line, 12);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 12,
      col: 3,
      raw: "src/app.ts(12,3)",
    });
  });

  it("resolves path with parenthesized line and spaced column", () => {
    const line = "error at src/app.ts(12, 3): boom";
    const token = resolveTokenAtCol(line, 12);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 12,
      col: 3,
      raw: "src/app.ts(12, 3)",
    });
  });

  it("resolves path with parenthesized line only", () => {
    const line = "error at src/app.ts(12): boom";
    const token = resolveTokenAtCol(line, 12);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 12,
      col: undefined,
      raw: "src/app.ts(12)",
    });
  });

  it("resolves path with #Lline-Lend range suffix", () => {
    const line = "see src/app.ts#L12-L20";
    const token = resolveTokenAtCol(line, 8);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 12,
      col: undefined,
      raw: "src/app.ts#L12-L20",
    });
  });

  it("resolves path with #Lline suffix", () => {
    const line = "see src/app.ts#L12";
    const token = resolveTokenAtCol(line, 8);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 12,
      col: undefined,
      raw: "src/app.ts#L12",
    });
  });

  it("resolves path with #LlineCcol suffix", () => {
    const line = "see src/app.ts#L12C3";
    const token = resolveTokenAtCol(line, 8);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 12,
      col: 3,
      raw: "src/app.ts#L12C3",
    });
  });

  it("preserves standard :line:col parsing", () => {
    const line = "src/app.ts:5:2";
    const token = resolveTokenAtCol(line, 5);
    expect(token).toEqual({
      type: "file",
      path: "src/app.ts",
      line: 5,
      col: 2,
      raw: "src/app.ts:5:2",
    });
  });

  it("guards against IP addresses and version strings with Orca suffixes", () => {
    expect(resolveTokenAtCol("error at 127.0.0.1(8080): boom", 12)).toBeNull();
    expect(resolveTokenAtCol("see 127.0.0.1#L12-L20", 8)).toBeNull();
    expect(resolveTokenAtCol("version v1.2.3(4) released", 10)).toBeNull();
    expect(resolveTokenAtCol("version v1.2.3#L12 released", 10)).toBeNull();
  });
});

describe("contextual link routing and terminal link fixes", () => {
  it("preserves shiftKey for Transient Mini Pane when showTerminalLinkActions and shiftOpensSystemBrowser are false", async () => {
    const openMini = vi.fn(() => Promise.resolve());
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unregMini = registerMiniBrowserLinkOpener(openMini);
    const unregBuiltIn = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      saveBrowserSettings({ showTerminalLinkActions: false, shiftOpensSystemBrowser: false });
      await expect(requestTerminalLinkOpen("https://example.com/peek", true)).resolves.toBe("mini");
      expect(openMini).toHaveBeenCalledWith("https://example.com/peek");
      expect(openBuiltIn).not.toHaveBeenCalled();
    } finally {
      unregMini();
      unregBuiltIn();
    }
  });

  it("routes Shift+click from chat source to Transient Mini Pane when shiftOpensSystemBrowser is false", async () => {
    const openMini = vi.fn(() => Promise.resolve());
    const unregMini = registerMiniBrowserLinkOpener(openMini);
    try {
      saveBrowserSettings({ shiftOpensSystemBrowser: false });
      await expect(
        routeContextualLink("https://example.com/chat", { source: "chat", shiftKey: true, origin: { kind: "local" } }),
      ).resolves.toBe("mini");
      expect(openMini).toHaveBeenCalledWith("https://example.com/chat");
    } finally {
      unregMini();
    }
  });

  it("routes mailto: and tel: through safe contact opener", async () => {
    const win = window as unknown as Record<string, unknown>;
    const hadInternals = "__TAURI_INTERNALS__" in win;
    const prevInternals = win.__TAURI_INTERNALS__;
    win.__TAURI_INTERNALS__ = {};
    try {
      await expect(routeContextualLink("mailto:dev@example.com", { source: "chat" })).resolves.toBe("contact");
      expect(openContactUri).toHaveBeenCalledWith("mailto:dev@example.com");
      await expect(routeContextualLink("tel:+15551234567", { source: "chat" })).resolves.toBe("contact");
      expect(openContactUri).toHaveBeenCalledWith("tel:+15551234567");
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      if (hadInternals) win.__TAURI_INTERNALS__ = prevInternals;
      else delete win.__TAURI_INTERNALS__;
    }
  });

  it("refuses unresolved-remote localhost links instead of falling back to local localhost", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unreg = registerBuiltInBrowserLinkOpener(openBuiltIn);
    try {
      await expect(
        routeContextualLink("http://localhost:5173/", {
          source: "terminal",
          origin: { kind: "unresolved-remote", label: "Pro" },
        }),
      ).resolves.toBe("refused");
      expect(openBuiltIn).not.toHaveBeenCalled();
      expect(openExternalUrl).not.toHaveBeenCalled();
    } finally {
      unreg();
    }
  });

  it("routes paired and SSH loopback links via remoteLocalhostOpener and honors ask chooser", async () => {
    const remoteOpener = vi.fn(
      async (): Promise<"remote-browser" | "port-forward" | "refused"> => "remote-browser",
    );
    const unreg = registerRemoteLocalhostLinkOpener(remoteOpener);
    const chooserEvents: string[] = [];
    const listener = (e: Event) => chooserEvents.push((e as CustomEvent<{ url: string }>).detail.url);
    window.addEventListener(REMOTE_LOCALHOST_ACTION_EVENT, listener);
    try {
      saveBrowserSettings({ remoteLocalhostAction: "remote-browser" });
      await expect(
        routeContextualLink("http://localhost:5173/app", {
          source: "terminal",
          origin: { kind: "paired", hostId: "host-pro", hostLabel: "Pro" },
        }),
      ).resolves.toBe("remote-browser");
      expect(remoteOpener).toHaveBeenCalledWith(
        expect.objectContaining({ mode: "remote-browser", url: "http://localhost:5173/app" }),
      );

      // Plain click in chat shows the remote localhost chooser when showTerminalLinkActions is on;
      // Cmd/Ctrl-click opens immediately using the configured remote action (SSH -> port-forward).
      await expect(
        routeContextualLink("http://localhost:8000/", {
          source: "chat",
          origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
        }),
      ).resolves.toBe("chooser");
      expect(chooserEvents).toEqual(["http://localhost:8000/"]);

      remoteOpener.mockResolvedValueOnce("port-forward");
      await expect(
        routeContextualLink("http://localhost:8000/", {
          source: "chat",
          modifierKey: true,
          origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
        }),
      ).resolves.toBe("port-forward");
      expect(remoteOpener).toHaveBeenLastCalledWith(
        expect.objectContaining({ mode: "port-forward", url: "http://localhost:8000/", modifierKey: true }),
      );

      // Ask mode dispatches chooser event on plain click, while Cmd/Ctrl-click opens directly.
      saveBrowserSettings({ remoteLocalhostAction: "ask", showTerminalLinkActions: false });
      await expect(
        routeContextualLink("http://127.0.0.1:3000", {
          source: "terminal",
          origin: { kind: "paired", hostId: "host-pro", hostLabel: "Pro" },
        }),
      ).resolves.toBe("chooser");
      expect(chooserEvents).toEqual(["http://localhost:8000/", "http://127.0.0.1:3000"]);

      remoteOpener.mockResolvedValueOnce("remote-browser");
      await expect(
        routeContextualLink("http://127.0.0.1:3000", {
          source: "terminal",
          modifierKey: true,
          origin: { kind: "paired", hostId: "host-pro", hostLabel: "Pro" },
        }),
      ).resolves.toBe("remote-browser");
    } finally {
      window.removeEventListener(REMOTE_LOCALHOST_ACTION_EVENT, listener);
      unreg();
    }
  });

  it("bypasses terminal link chooser when openTerminalToken receives skipChooser or explicit destination", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unreg = registerBuiltInBrowserLinkOpener(openBuiltIn);
    const chooserSpy = vi.fn();
    window.addEventListener(TERMINAL_LINK_ACTION_EVENT, chooserSpy);
    try {
      saveBrowserSettings({ showTerminalLinkActions: true, shiftOpensSystemBrowser: false });
      await openTerminalToken({ type: "url", target: "https://example.com/no-double-popup" }, { skipChooser: true });
      expect(chooserSpy).not.toHaveBeenCalled();
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/no-double-popup");

      await openTerminalToken(
        { type: "url", target: "https://example.com/forced-external" },
        { skipChooser: true, destination: "external" },
      );
      expect(openExternalUrl).toHaveBeenCalledWith("https://example.com/forced-external");

      // Cmd/Ctrl-click (modifierKey: true) bypasses chooser and follows modifierClickTarget.
      saveBrowserSettings({ showTerminalLinkActions: true, modifierClickTarget: "external" });
      await openTerminalToken(
        { type: "url", target: "https://example.com/cmd-direct" },
        { modifierKey: true },
      );
      expect(chooserSpy).not.toHaveBeenCalled();
      expect(openExternalUrl).toHaveBeenCalledWith("https://example.com/cmd-direct");
    } finally {
      window.removeEventListener(TERMINAL_LINK_ACTION_EVENT, chooserSpy);
      unreg();
    }
  });

  it("shows chooser on plain click in chat and opens directly via configured target on Cmd/Ctrl-click", async () => {
    const openBuiltIn = vi.fn(() => Promise.resolve());
    const unreg = registerBuiltInBrowserLinkOpener(openBuiltIn);
    const chooserEvents: Array<{ url: string; source?: string }> = [];
    const onChooser = (e: Event) => chooserEvents.push((e as CustomEvent<{ url: string; source?: string }>).detail);
    window.addEventListener(TERMINAL_LINK_ACTION_EVENT, onChooser);
    try {
      saveBrowserSettings({ showTerminalLinkActions: true, modifierClickTarget: "external", linkClickTarget: "builtin" });

      // Plain click in chat -> shows chooser
      await expect(
        routeContextualLink("https://example.com/chat-plain", { source: "chat" }),
      ).resolves.toBe("chooser");
      expect(chooserEvents).toEqual([{ url: "https://example.com/chat-plain", source: "chat" }]);
      expect(openBuiltIn).not.toHaveBeenCalled();
      expect(openExternalUrl).not.toHaveBeenCalled();

      // Cmd/Ctrl-click in chat -> skips chooser and opens using modifierClickTarget ("external")
      await expect(
        routeContextualLink("https://example.com/chat-cmd", { source: "chat", modifierKey: true }),
      ).resolves.toBe("external");
      expect(openExternalUrl).toHaveBeenCalledWith("https://example.com/chat-cmd");
      expect(chooserEvents).toHaveLength(1);

      // Switching modifierClickTarget to builtin routes Cmd/Ctrl-click to built-in browser.
      saveBrowserSettings({ modifierClickTarget: "builtin" });
      await expect(
        routeContextualLink("https://example.com/chat-cmd-builtin", { source: "chat", modifierKey: true }),
      ).resolves.toBe("builtin");
      expect(openBuiltIn).toHaveBeenCalledWith("https://example.com/chat-cmd-builtin");
    } finally {
      window.removeEventListener(TERMINAL_LINK_ACTION_EVENT, onChooser);
      unreg();
    }
  });

  it("refuses unsafe mailto/tel URIs cleanly without throwing or smuggling authorities", async () => {
    const { safeContactUrl, safeExternalUrl } = await import("./externalLinks");
    for (const bad of [
      "mailto://evil.com/smuggled",
      "mailto:a@b.com?attach=/etc/passwd",
      "mailto:a@b.com?Attachment=~/.ssh/id_rsa",
      'mailto:a@b.com" /a "C:\\secret.txt',
      "mailto:a@b.com#frag",
      "mailto:?",
      "tel:+15551234567?evil=1",
      "tel:+15551234567#frag",
    ]) {
      expect(safeContactUrl(bad), `safeContactUrl(${bad})`).toBeNull();
      expect(safeExternalUrl(bad), `safeExternalUrl(${bad})`).toBeNull();
      await expect(routeContextualLink(bad, { source: "chat" })).resolves.toBe("refused");
    }
  });
});

