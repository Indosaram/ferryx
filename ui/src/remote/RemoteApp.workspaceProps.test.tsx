import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { MobileChatWorkspaceProps } from "./chat/MobileChatWorkspace";
import { RemoteApp } from "./RemoteApp";

let latestWorkspaceProps: MobileChatWorkspaceProps | null = null;

vi.mock("./chat/MobileChatWorkspace", () => ({
  MobileChatWorkspace: (props: MobileChatWorkspaceProps) => {
    latestWorkspaceProps = props;
    return <div data-testid="captured-chat-workspace" />;
  },
}));

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: () => <div data-testid="mock-remote-terminal" />,
}));

class StubWebSocket {
  readonly url: string;
  readyState = 1;
  close = vi.fn();
  send = vi.fn();
  onmessage: ((event: MessageEvent) => void) | null = null;
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(url: string) {
    this.url = url;
  }
}

function jsonResponse(body: unknown, ok = true): Response {
  return {
    ok,
    status: ok ? 200 : 500,
    json: vi.fn(async () => body),
    text: vi.fn(async () => JSON.stringify(body)),
    arrayBuffer: vi.fn(async () => new TextEncoder().encode(JSON.stringify(body)).buffer),
  } as unknown as Response;
}

const SESSION_ID = "sess-props-1";
const DAEMON_EPOCH = "42";
const REFERENCE_OWNER_ID = "owner-props-1";

const WORKSPACE_STATE = {
  activeContext: {
    workspaceId: "ferryx",
    worktreeSlug: "main",
    worktreeLabel: "main",
    activeTabId: "tab-1",
    activeTerminal: { sessionId: SESSION_ID, title: "claude", running: true },
    terminalTabs: [
      { id: "tab-1", sessionId: SESSION_ID, label: "claude", agentType: "claude", activityState: "idle", worktreeLabel: "main" },
    ],
  },
};

describe("RemoteApp -> MobileChatWorkspace Track D prop wiring", () => {
  let originalVisualViewport: VisualViewport | undefined;
  let originalInnerHeight: number;

  beforeEach(() => {
    latestWorkspaceProps = null;
    originalVisualViewport = window.visualViewport ?? undefined;
    originalInnerHeight = window.innerHeight;
    localStorage.clear();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", StubWebSocket);
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: false,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
  });

  afterEach(() => {
    cleanup();
    Object.defineProperty(window, "visualViewport", {
      value: originalVisualViewport,
      configurable: true,
      writable: true,
    });
    Object.defineProperty(window, "innerHeight", {
      value: originalInnerHeight,
      configurable: true,
      writable: true,
    });
    localStorage.clear();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("wires chipSources.files, hostStt, keyboardOpen, and findOpenRequest onto MobileChatWorkspace", async () => {
    const viewportListeners: Record<string, Array<() => void>> = { resize: [], scroll: [] };
    const fakeViewport = {
      height: 800,
      offsetTop: 0,
      addEventListener: (name: string, fn: () => void) => {
        (viewportListeners[name] ??= []).push(fn);
      },
      removeEventListener: (name: string, fn: () => void) => {
        viewportListeners[name] = (viewportListeners[name] ?? []).filter((entry) => entry !== fn);
      },
    };
    Object.defineProperty(window, "innerHeight", { value: 844, configurable: true, writable: true });
    Object.defineProperty(window, "visualViewport", { value: fakeViewport, configurable: true, writable: true });

    const fetchedUrls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input instanceof Request ? input.url : input);
        fetchedUrls.push(url);
        if (url.includes("/api/v1/socket-ticket")) {
          return jsonResponse({ ticket: "tk", expiresAt: 9999999999 });
        }
        if (url.includes("/api/v1/capabilities")) {
          return jsonResponse({
            apiVersion: 1,
            machineId: "mach-1",
            daemonEpoch: DAEMON_EPOCH,
            referenceOwnerId: REFERENCE_OWNER_ID,
            platform: "darwin",
            capabilities: ["referenceWorkspaceFilesV1"],
          });
        }
        if (url.includes("/api/v1/workspace/state")) {
          return jsonResponse(WORKSPACE_STATE);
        }
        if (url.includes("/api/v1/voice/status")) {
          return jsonResponse({
            available: true,
            reason: null,
            sttSource: "key",
            speakAvailable: true,
            speakReason: null,
            sttModel: "whisper-1",
            ttsModel: "tts-1",
            ttsVoice: "alloy",
            sampleRate: 16000,
            channels: 1,
            maxUtteranceMs: 30000,
            minSpeechMs: 250,
            silenceMs: 700,
          });
        }
        if (url.includes(`/api/v1/reference-chat/${SESSION_ID}/workspace-files`)) {
          return jsonResponse({ files: ["ui/src/remote/RemoteApp.tsx", "ui/src/remote/chat/MobileTopBar.tsx"] });
        }
        if (url.includes("/reference-chat/") && url.includes("/history")) {
          return jsonResponse({
            source: "claude-transcript",
            availability: "native",
            turns: [],
            cursor: null,
            hasMore: false,
            generation: "gen-1",
            unavailableReason: null,
          });
        }
        if (url.includes("/reference-chat/") && url.includes("/prompt")) {
          return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
        }
        return jsonResponse({});
      }),
    );

    render(<RemoteApp />);
    await screen.findByTestId("captured-chat-workspace");

    // 1. chipSources.files queries workspace-files with target binding + q + limit=40.
    await waitFor(() => {
      expect(typeof latestWorkspaceProps?.chipSources?.files).toBe("function");
    });
    const fileItems = await latestWorkspaceProps!.chipSources!.files!("RemoteApp");
    expect(fileItems).toEqual([
      { id: "ui/src/remote/RemoteApp.tsx", kind: "file", label: "ui/src/remote/RemoteApp.tsx" },
      { id: "ui/src/remote/chat/MobileTopBar.tsx", kind: "file", label: "ui/src/remote/chat/MobileTopBar.tsx" },
    ]);
    const filesUrl = fetchedUrls.find((u) => u.includes("/workspace-files"));
    expect(filesUrl).toBeDefined();
    const parsedFilesUrl = new URL(filesUrl!, "http://harness.invalid");
    expect(parsedFilesUrl.searchParams.get("ownerId")).toBe(REFERENCE_OWNER_ID);
    expect(parsedFilesUrl.searchParams.get("epoch")).toBe(DAEMON_EPOCH);
    expect(parsedFilesUrl.searchParams.get("backendSessionId")).toBe(SESSION_ID);
    expect(parsedFilesUrl.searchParams.get("q")).toBe("RemoteApp");
    expect(parsedFilesUrl.searchParams.get("limit")).toBe("40");

    // 2. hostStt enabled when host /api/v1/voice/status reports available: true.
    await waitFor(() => {
      expect(latestWorkspaceProps?.hostStt?.enabled).toBe(true);
    });

    // 3. keyboardOpen tracks visualViewport.height < window.innerHeight - 120.
    expect(latestWorkspaceProps?.keyboardOpen).toBe(false);
    act(() => {
      fakeViewport.height = 500;
      for (const fn of viewportListeners.resize) fn();
    });
    await waitFor(() => {
      expect(latestWorkspaceProps?.keyboardOpen).toBe(true);
    });

    // 4. Overflow "Find in thread" increments findOpenRequest.
    const beforeFind = latestWorkspaceProps?.findOpenRequest ?? 0;
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(await screen.findByTestId("overflow-action-find-in-thread"));
    await waitFor(() => {
      expect(latestWorkspaceProps?.findOpenRequest).toBe(beforeFind + 1);
    });
  });

  it("omits chipSources.files when referenceWorkspaceFilesV1 capability is absent", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input instanceof Request ? input.url : input);
        if (url.includes("/api/v1/socket-ticket")) return jsonResponse({ ticket: "tk", expiresAt: 9999999999 });
        if (url.includes("/api/v1/capabilities")) {
          return jsonResponse({
            apiVersion: 1,
            machineId: "mach-1",
            daemonEpoch: DAEMON_EPOCH,
            referenceOwnerId: REFERENCE_OWNER_ID,
            platform: "darwin",
            capabilities: [],
          });
        }
        if (url.includes("/api/v1/workspace/state")) return jsonResponse(WORKSPACE_STATE);
        if (url.includes("/api/v1/voice/status")) {
          return jsonResponse({ available: false, reason: "no key", sttSource: null, speakAvailable: false, speakReason: null });
        }
        if (url.includes("/reference-chat/") && url.includes("/history")) {
          return jsonResponse({
            source: "claude-transcript",
            availability: "native",
            turns: [],
            cursor: null,
            hasMore: false,
            generation: "gen-1",
            unavailableReason: null,
          });
        }
        if (url.includes("/reference-chat/") && url.includes("/prompt")) {
          return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
        }
        return jsonResponse({});
      }),
    );

    render(<RemoteApp />);
    await screen.findByTestId("captured-chat-workspace");
    await waitFor(() => {
      expect(latestWorkspaceProps?.hostStt?.enabled).toBe(false);
    });
    expect(latestWorkspaceProps?.chipSources?.files).toBeUndefined();
  });
});
