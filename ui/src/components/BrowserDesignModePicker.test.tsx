import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import type { BrowserTab, TerminalSession } from "../lib/types";
import type { PickedElementPayload, SignInHandoffDetail } from "../lib/browserTauri";
import {
  DEFAULT_EXTERNAL_CHROME_PORT,
  isLoopbackChromeEndpoint,
  loadBrowserSettings,
  normalizeExternalChromePort,
  resetBrowserSettings,
  saveBrowserSettings,
} from "../lib/browserSettings";
import {
  BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY,
  BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY,
} from "../lib/storageKeys";
import {
  dispatchExternalChromeAuthWall,
  formatElementChipLabel,
  formatElementContextPrompt,
  type DesignElementContextChip,
} from "../lib/designModeContext";
import {
  desktopChatTransportFrom,
  type DesktopChatHandlers,
  type DesktopChatPromptRead,
  type DesktopChatResult,
} from "../lib/desktopChat";
import type { ReferenceHistoryPage } from "../remote/chat/referenceTypes";

const { invoke, pickedHandlers } = vi.hoisted(() => ({
  invoke: vi.fn(async (_cmd: string, _args?: Record<string, unknown>) => undefined as unknown),
  pickedHandlers: new Set<(event: { payload: unknown }) => void>(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  isTauri: () => false,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (eventName: string, handler: (event: { payload: unknown }) => void) => {
    if (eventName === "browser_element_picked") {
      pickedHandlers.add(handler);
      return () => {
        pickedHandlers.delete(handler);
      };
    }
    return () => undefined;
  }),
}));

const { BrowserToolbar } = await import("./BrowserToolbar");
const { BrowserSignInHandoffBar } = await import("./BrowserSignInHandoffBar");
const { DesktopChatPane } = await import("./DesktopChatPane");

const SAMPLE_PNG_B64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

const SAMPLE_PICKED: PickedElementPayload = {
  selector: "main > button.primary-cta",
  tagName: "button",
  outerHtml: '<button class="primary-cta">Deploy</button>',
  outerHtmlTruncated: false,
  computedStyles: {
    display: "inline-flex",
    "font-size": "14px",
    color: "rgb(255, 255, 255)",
    "background-color": "rgb(37, 99, 235)",
  },
  boundingRect: { x: 24, y: 80, width: 120, height: 36 },
  pageUrl: "https://app.example.com/deploys",
  pageTitle: "Deploys — Example",
  devicePixelRatio: 2,
  elementRef: "d1.18",
  screenshotPngBase64: SAMPLE_PNG_B64,
};

const browserTab: BrowserTab = {
  kind: "browser",
  id: "tab-design-1",
  label: "Example",
  browserId: "browser-design-1",
  url: "https://app.example.com/deploys",
  title: "Deploys — Example",
  loading: false,
  canGoBack: false,
  canGoForward: false,
  engine: "chromium",
};

const chatSession: TerminalSession = {
  id: "pane-agent-1",
  cwd: "/repo",
  workspaceId: "ws-1",
  worktree: null,
  backendSessionId: "be-agent-1",
  lifecycle: "running",
  ownerId: "owner-1",
  daemonEpoch: "1",
  agentType: "claude",
};

window.HTMLElement.prototype.scrollIntoView = vi.fn();

const ok = <T,>(data: T): DesktopChatResult<T> => ({ ok: true, data });
const noPrompt: DesktopChatPromptRead = { prompt: null, screenRevision: null };
const emptyHistory: ReferenceHistoryPage = {
  source: "claude-transcript",
  availability: "native",
  turns: [],
  hasMore: false,
  generation: "g1",
};

function emitPicked(browserId: string) {
  for (const handler of [...pickedHandlers]) {
    handler({ payload: { browserId } });
  }
}

describe("Design-Mode Element Picker & External Chrome Handoff UI", () => {
  beforeEach(() => {
    cleanup();
    localStorage.clear();
    pickedHandlers.clear();
    invoke.mockReset();
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_browser_snapshot_capability") {
        return { supported: true, formats: ["png"], pick: true };
      }
      if (cmd === "cmd_browser_pick_element_finish") {
        return SAMPLE_PICKED;
      }
      return undefined;
    });
  });

  afterEach(() => {
    cleanup();
    pickedHandlers.clear();
  });

  it("toggles Inspect for Agent via cmd_browser_pick_element_start and cancels on Escape", async () => {
    render(
      <BrowserToolbar
        tab={browserTab}
        onNavigate={vi.fn()}
        onReload={vi.fn()}
      />,
    );

    const button = screen.getByTestId("browser-toolbar-inspect-agent");
    expect(button).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(button);

    expect(button).toHaveAttribute("aria-pressed", "true");
    expect(invoke).toHaveBeenCalledWith("cmd_browser_pick_element_start", {
      browserId: browserTab.browserId,
    });
    expect(screen.getByTestId("browser-inspect-agent-banner")).toHaveTextContent(/Esc to cancel/i);

    fireEvent.keyDown(document, { key: "Escape" });

    await waitFor(() => {
      expect(button).toHaveAttribute("aria-pressed", "false");
    });
    expect(invoke).toHaveBeenCalledWith("cmd_browser_pick_element_cancel", {
      browserId: browserTab.browserId,
    });
    expect(screen.queryByTestId("browser-inspect-agent-banner")).toBeNull();
  });

  it("delivers picked element chip straight into the active DesktopChatPane composer and includes context on send", async () => {
    const submitted: string[] = [];
    const transport = desktopChatTransportFrom({
      history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(emptyHistory)),
      prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok(noPrompt)),
      submit: vi.fn<DesktopChatHandlers["submit"]>(async (request) => {
        submitted.push(request.params.text);
        return ok({ delivered: true, generation: "g2" });
      }),
      stop: vi.fn<DesktopChatHandlers["stop"]>(async () => ok({ stopped: true })),
      answer: vi.fn<DesktopChatHandlers["answer"]>(async () => ok({ answered: true })),
      resolvePrompt: vi.fn<DesktopChatHandlers["resolvePrompt"]>(async () => ok({ resolved: true })),
    });
    const pickedChips: DesignElementContextChip[] = [];

    render(
      <div>
        <BrowserToolbar
          tab={browserTab}
          onNavigate={vi.fn()}
          onReload={vi.fn()}
          onInspectElementPicked={(chip) => pickedChips.push(chip)}
        />
        <DesktopChatPane
          session={chatSession}
          visible
          active
          identity={{ hostId: "local", epoch: "1" }}
          transport={transport}
          voicePort={null}
        />
      </div>,
    );

    const inspectBtn = screen.getByTestId("browser-toolbar-inspect-agent");
    fireEvent.click(inspectBtn);
    await waitFor(() => expect(pickedHandlers.size).toBeGreaterThan(0));

    await act(async () => {
      emitPicked(browserTab.browserId);
    });

    // Toolbar shows compact preview chip with tag, selector, dimensions, and cropped PNG.
    const toolbarChip = await screen.findByTestId("browser-picked-element-chip");
    expect(toolbarChip).toHaveTextContent("main > button.primary-cta");
    expect(toolbarChip).toHaveTextContent("120×36");
    expect(pickedChips).toHaveLength(1);
    expect(pickedChips[0]?.payload.selector).toBe("main > button.primary-cta");

    // Active Chat View composer receives the structured chip directly.
    const composerChips = await screen.findByTestId("chat-design-element-chips");
    expect(composerChips).toHaveTextContent("main > button.primary-cta");
    expect(composerChips).toHaveTextContent("120×36");

    // Sending a message prepends the structured <inspected-element> context and clears the chip.
    const textarea = await screen.findByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "Make this button pill-shaped" } });
    fireEvent.click(screen.getByTestId("send-button"));

    await waitFor(() => expect(submitted).toHaveLength(1));
    expect(submitted[0]).toContain('<inspected-element selector="main > button.primary-cta" tag="button">');
    expect(submitted[0]).toContain("background-color: rgb(37, 99, 235)");
    expect(submitted[0]).toContain("Make this button pill-shaped");
    await waitFor(() => expect(screen.queryByTestId("chat-design-element-chips")).toBeNull());
  });

  it("allows removing a picked element chip from DesktopChatPane and ignores chips when pane is inactive", async () => {
    const transport = desktopChatTransportFrom({
      history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(emptyHistory)),
      prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok(noPrompt)),
      submit: vi.fn<DesktopChatHandlers["submit"]>(async () => ok(null)),
      stop: vi.fn<DesktopChatHandlers["stop"]>(async () => ok(null)),
      answer: vi.fn<DesktopChatHandlers["answer"]>(async () => ok(null)),
      resolvePrompt: vi.fn<DesktopChatHandlers["resolvePrompt"]>(async () => ok(null)),
    });

    const { rerender } = render(
      <div>
        <BrowserToolbar tab={browserTab} onNavigate={vi.fn()} onReload={vi.fn()} />
        <DesktopChatPane
          session={chatSession}
          visible
          active={false}
          identity={{ hostId: "local", epoch: "1" }}
          transport={transport}
          voicePort={null}
        />
      </div>,
    );

    fireEvent.click(screen.getByTestId("browser-toolbar-inspect-agent"));
    await waitFor(() => expect(pickedHandlers.size).toBeGreaterThan(0));
    await act(async () => emitPicked(browserTab.browserId));
    await screen.findByTestId("browser-picked-element-chip");
    // Inactive chat pane did not attach the chip.
    expect(screen.queryByTestId("chat-design-element-chips")).toBeNull();

    // Activate pane and click "Send to Agent" on the toolbar chip to deliver it.
    rerender(
      <div>
        <BrowserToolbar tab={browserTab} onNavigate={vi.fn()} onReload={vi.fn()} />
        <DesktopChatPane
          session={chatSession}
          visible
          active
          identity={{ hostId: "local", epoch: "1" }}
          transport={transport}
          voicePort={null}
        />
      </div>,
    );

    fireEvent.click(screen.getByRole("button", { name: "Send to Agent" }));
    expect(await screen.findByTestId("chat-design-element-chips")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /Remove main > button\.primary-cta/i }));
    expect(screen.queryByTestId("chat-design-element-chips")).toBeNull();
  });

  it("formats element chip labels and structured prompts cleanly", () => {
    expect(formatElementChipLabel(SAMPLE_PICKED)).toBe("main > button.primary-cta");
    const prompt = formatElementContextPrompt(SAMPLE_PICKED);
    expect(prompt).toContain("Page: Deploys — Example (https://app.example.com/deploys)");
    expect(prompt).toContain("Bounds: x=24, y=80, width=120, height=36");
    expect(prompt).toContain("Ref: d1.18");
    expect(prompt).toContain("Screenshot: cropped element PNG attached");
  });

  it("defaults externalChromeEnabled to false and enforces strict 127.0.0.1 loopback validation", () => {
    resetBrowserSettings();
    const defaults = loadBrowserSettings();
    expect(defaults.externalChromeEnabled).toBe(false);
    expect(defaults.externalChromePort).toBe(DEFAULT_EXTERNAL_CHROME_PORT);
    expect(localStorage.getItem(BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY)).toBeNull();

    const updated = saveBrowserSettings({ externalChromeEnabled: true, externalChromePort: 9333 });
    expect(updated.externalChromeEnabled).toBe(true);
    expect(updated.externalChromePort).toBe(9333);
    expect(localStorage.getItem(BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY)).toBe("true");
    expect(localStorage.getItem(BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY)).toBe("9333");

    expect(normalizeExternalChromePort("0")).toBe(9222);
    expect(normalizeExternalChromePort("70000")).toBe(9222);
    expect(normalizeExternalChromePort("9229")).toBe(9229);

    expect(isLoopbackChromeEndpoint("http://127.0.0.1:9222/json/list")).toBe(true);
    expect(isLoopbackChromeEndpoint("ws://127.0.0.1:9222/devtools/page/1")).toBe(true);
    expect(isLoopbackChromeEndpoint("http://192.168.1.10:9222/json/list")).toBe(false);
    expect(isLoopbackChromeEndpoint("http://localhost:9222/json/list")).toBe(false);
    expect(isLoopbackChromeEndpoint("ws://evil.test:9222/devtools/page/1")).toBe(false);
    expect(isLoopbackChromeEndpoint("https://127.0.0.1:9222/json/list")).toBe(false);
  });

  it("renders external Chrome auth-wall handoff banner in BrowserSignInHandoffBar", async () => {
    const handoffEvents: SignInHandoffDetail[] = [];
    const onHandoff = (event: Event) => {
      handoffEvents.push((event as CustomEvent<SignInHandoffDetail>).detail);
    };
    window.addEventListener("ferryx:browser-sign-in-handoff", onHandoff);
    try {
      render(<BrowserSignInHandoffBar tab={browserTab} />);
      expect(screen.queryByTestId("external-chrome-auth-wall-bar")).toBeNull();

      act(() => {
        dispatchExternalChromeAuthWall({
          targetId: "EXT-1",
          initialUrl: "https://app.example.com/settings",
          currentUrl: "https://sso.example.com/login",
          pageTitle: "Sign in",
          registrableDomain: "example.com",
          hasPasswordField: true,
          statusCode: 200,
          handoffOutcome: "refused",
          signInBlock: { kind: "notBlocked" },
          reason: "tab redirected to a sign-in / SSO page",
        });
      });

      const bar = await screen.findByTestId("external-chrome-auth-wall-bar");
      expect(bar).toHaveTextContent("example.com");
      expect(bar).toHaveTextContent("tab redirected to a sign-in / SSO page");

      fireEvent.click(screen.getByRole("button", { name: "Sign in with Chromium engine" }));
      expect(handoffEvents).toHaveLength(1);
      expect(handoffEvents[0]?.url).toBe("https://sso.example.com/login");
      expect(screen.queryByTestId("external-chrome-auth-wall-bar")).toBeNull();
    } finally {
      window.removeEventListener("ferryx:browser-sign-in-handoff", onHandoff);
    }
  });
});
