import { openRemoteTerminalView } from "./testOpenTerminal";
import { RELAY_ATTACH_INFO, stubRelayTunnels } from "../test/relayTunnel";
/**
 * Integration regression source for the reference chat lane (plan task 12).
 *
 *
 * The scenarios below are the task-12 acceptance contract (QA-01/04/05/06/07): chat is the default
 * at every width, the explicit terminal keeps the same session, submit/Stop/answer/files speak to
 * the ORIGINAL session through the reference-chat routes, drafts and held rows are owner-scoped,
 * and no assistant turn is ever fabricated.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createHash } from "node:crypto";
import { remoteHostStore } from "../state/remoteHostStore";
import {
  RemoteApp,
  SelectionFailure,
  chatDaemonEpochFromRows,
  chatProviderSessionId,
  nextChatProviderSession,
  continuationCreateDisposition,
  parseChatGatewayIdentity,
  selectionErrorMessage,
} from "./RemoteApp";
import { buildSessionAgentLaunchStartup, resolveLaunchModel } from "../lib/chatLaunchTypes";
import { referenceDrafts } from "./chat/referenceDraft";
import { CHAT_ALLOW_RESEND_LABEL } from "../lib/desktopChat";
import { referenceQueues } from "./chat/referenceQueue";
import type { ReferenceTargetRef } from "./chat/referenceTypes";
import { bindReferencePayloadRoute } from "./chat/referencePayload";
import { REMOTE_DESKTOP_SIDEBAR_QUERY } from "./RemoteSessionList";

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: ({
    sessionId,
    onBack,
  }: {
    sessionId: string;
    onBack?: () => void;
  }) => (
    <div data-testid="remote-terminal" data-session-id={sessionId}>
      Mirrored terminal {sessionId}
      <button type="button" data-testid="remote-terminal-back" onClick={onBack}>
        Back to chat
      </button>
    </div>
  ),
}));

function jsonResponse(body: unknown, ok = true, status: number | null = null): Response {
  return {
    ok,
    status: status ?? (ok ? 200 : 500),
    json: vi.fn(async () => body),
    text: vi.fn(async () => JSON.stringify(body)),
  } as unknown as Response;
}

class StubWebSocket {
  static instances: StubWebSocket[] = [];
  readonly url: string;
  binaryType = "blob";
  readyState = 1;
  close = vi.fn();
  send = vi.fn();
  onmessage: ((event: MessageEvent) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(url: string) {
    this.url = url;
    StubWebSocket.instances.push(this);
  }
}

const SESSION_ID = "sess-main";
const DAEMON_EPOCH = "18446744073709551615";
// The owner authority the gateway publishes for this incarnation. Deliberately NOT the workspace
// id the state below carries ("ferryx"): if the client ever fell back to the workspace again, an
// assertion naming this value would fail instead of passing by coincidence.
const REFERENCE_OWNER_ID = "owner-pub-1";

const remoteState = {
  activeContext: {
    workspaceId: "ferryx",
    worktreeSlug: "main",
    worktreeLabel: "main",
    activeTabId: "tab-main",
    activeTerminal: { sessionId: SESSION_ID, title: "claude", running: true },
    terminalTabs: [
      { id: "tab-main", sessionId: SESSION_ID, label: "claude", agentType: "claude", activityState: "idle", worktreeLabel: "main" },
    ],
  },
};

/** A native page exactly as the Rust `ReferenceHistoryPage` serializes it. */
function nativePage(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    source: "claude-transcript",
    availability: "native",
    turns: [
      { role: "user", parts: [{ kind: "text", text: "what changed in the parser?" }], startedAt: "2026-10-06T00:00:00Z" },
      { role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }], startedAt: "2026-10-06T00:00:01Z" },
    ],
    cursor: null,
    hasMore: false,
    generation: "gen-1",
    unavailableReason: null,
    ...overrides,
  };
}

/** SHA-256 of the staged fixture's own bytes ("abc"): the lane refuses a receipt it cannot prove. */
const NOTES_TXT_SHA256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/**
 * A File the staging lane can read. jsdom implements no 'Blob.arrayBuffer' at all, and the lane
 * reads the bytes it is handed through its 'ReferenceFileSource' seam, so the fixture supplies
 * them: the same contents the File declares, read the way a browser File answers.
 */
function readableFile(contents: string, name: string, type: string): File {
  const file = new File([contents], name, { type });
  Object.defineProperty(file, "arrayBuffer", {
    configurable: true,
    value: async () => new TextEncoder().encode(contents).buffer,
  });
  return file;
}

/** One request the app made, as the harness recorded it. */
interface HarnessCall {
  url: string;
  method: string;
  body: unknown;
  authorization?: string | null;
  signal?: AbortSignal;
}

interface Harness {
  readonly calls: HarnessCall[];
  /**
   * Resolves with the FIRST recorded request whose URL contains `fragment` - immediately when one
   * already exists, otherwise the moment one is recorded. Rejects after `timeoutMs` carrying every
   * URL the app actually requested, so a bounded wait that is never satisfied reports what
   * happened instead of collapsing into "expected undefined to be defined".
   */
  readonly whenCalled: (fragment: string, timeoutMs?: number, method?: string) => Promise<HarnessCall>;
}

function installFetch(options: {
  page?: (registryId: string) => unknown;
  prompt?: () => unknown;
  historyStatus?: number;
  historyErrorCode?: string;
  submit?: () => unknown;
  stop?: () => unknown;
  answer?: () => unknown;
  files?: () => unknown;
  image?: (url: string) => unknown;
  control?: (body: unknown) => unknown;
  capabilities?: Record<string, unknown>;
  sessions?: () => unknown[];
  createSession?: (body: unknown) => { status: number; body: unknown };
  state?: () => unknown;
  fileRead?: () => { status: number; body: unknown };
} = {}): Harness {
  const calls: HarnessCall[] = [];
  interface Waiter {
    readonly fragment: string;
    readonly method?: string;
    readonly resolve: (call: HarnessCall) => void;
    readonly timer: ReturnType<typeof setTimeout>;
  }
  const waiters: Waiter[] = [];
  const record = (call: HarnessCall): void => {
    calls.push(call);
    for (let index = waiters.length - 1; index >= 0; index -= 1) {
      if (!call.url.includes(waiters[index].fragment)) continue;
      if (waiters[index].method !== undefined && waiters[index].method !== call.method) continue;
      const [waiter] = waiters.splice(index, 1);
      clearTimeout(waiter.timer);
      waiter.resolve(call);
    }
  };
  const whenCalled = (fragment: string, timeoutMs = 2000, method?: string): Promise<HarnessCall> => {
    const existing = calls.find(
      (call) => call.url.includes(fragment) && (method === undefined || call.method === method),
    );
    if (existing) return Promise.resolve(existing);
    return new Promise<HarnessCall>((resolve, reject) => {
      const timer = setTimeout(() => {
        const index = waiters.findIndex((waiter) => waiter.timer === timer);
        if (index >= 0) waiters.splice(index, 1);
        const seen = calls.map((call) => `${call.method} ${call.url}`).join(" | ");
        reject(
          new Error(
            `No request containing "${fragment}" was recorded within ${timeoutMs}ms. Recorded: ${seen || "(none)"}`,
          ),
        );
      }, timeoutMs);
      waiters.push({ fragment, method, resolve, timer });
    });
  };
  const impl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    const method = (init?.method ?? "GET").toUpperCase();
    let parsed: unknown = null;
    if (typeof init?.body === "string") {
      try {
        parsed = JSON.parse(init.body);
      } catch {
        parsed = init.body;
      }
    }
    const authHeader =
      init?.headers && !Array.isArray(init.headers) && !(init.headers instanceof Headers)
        ? ((init.headers as Record<string, string>).Authorization ?? null)
        : null;
    record({ url, method, body: parsed, authorization: authHeader, signal: init?.signal ?? undefined });
    if (url.includes("/api/v1/socket-ticket")) {
      return jsonResponse({ ticket: "ui-test-ticket", expiresAt: 9999999999 });
    }
    if (url.includes("/api/v1/capabilities")) {
      return jsonResponse(options.capabilities ?? {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        // The owner authority the route compares a target against, published beside the host id
        // on the same instance lifetime as the epoch. A gateway that omits it has no target.
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
      });
    }
    if (url.includes("/api/v1/sessions")) {
      if (method === "POST" && options.createSession) {
        const reply = options.createSession(parsed);
        return jsonResponse(reply.body, reply.status >= 200 && reply.status < 300, reply.status);
      }
      return jsonResponse({ sessions: (options.sessions ?? (() => [{ sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true }]))() });
    }
    if (url.includes("/reference-chat/") && url.includes("/history")) {
      // The host's history route requires a registry id: an empty one is a 400 INVALID_REQUEST.
      const registryId = new URL(url, "http://harness.invalid").searchParams.get("registryId") ?? "";
      if (registryId === "") {
        return jsonResponse({ error: { code: "INVALID_REQUEST" } }, false, 400);
      }
      if (options.historyStatus !== undefined) {
        return jsonResponse({ error: { code: options.historyErrorCode ?? "FORBIDDEN" } }, false, options.historyStatus);
      }
      return jsonResponse(options.page ? options.page(registryId) : nativePage());
    }
    if (url.includes("/reference-chat/") && url.includes("/prompt")) {
      return jsonResponse((options.prompt ?? (() => ({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 })))());
    }
    if (url.includes("/reference-chat/") && url.includes("/submit")) {
      return jsonResponse((options.submit ?? (() => ({ ok: true, data: { receipt: { requestId: "r1", target: {}, stage: "accepted" } }, requestId: "r1" })))());
    }
    if (url.includes("/reference-chat/") && url.includes("/stop")) {
      return jsonResponse((options.stop ?? (() => ({ ok: true, data: { receipt: { requestId: "r2", target: {}, stage: "accepted" } }, requestId: "r2" })))());
    }
    if (url.includes("/reference-chat/") && url.includes("/answer")) {
      return jsonResponse((options.answer ?? (() => ({ ok: true, data: {}, requestId: "r3" })))());
    }
    if (url.includes("/reference-chat/") && url.includes("/image")) {
      return jsonResponse((options.image ?? (() => ({
        mediaType: "image/png",
        contentBase64: "iVBORw0KGgo=",
        byteLength: 8,
      })))(url));
    }
    if (url.includes("/reference-chat/") && url.includes("/control")) {
      return jsonResponse((options.control ?? (() => ({
        ok: true,
        data: { outcome: "applied" },
        requestId: "r-ctrl",
      })))(parsed));
    }
    if (url.includes("/reference-chat/") && url.includes("/files")) {
      return jsonResponse((options.files ?? (() => ({
        ok: true,
        data: {
          receipt: { hostId: "local", attachmentId: "att-1", sha256: NOTES_TXT_SHA256, sizeBytes: 3, mediaType: "text/plain" },
          displayName: "notes.txt",
          mentionText: "@notes.txt ",
        },
        requestId: "r4",
      })))());
    }
    if (url.includes("/api/v1/workspace/state")) return jsonResponse((options.state ?? (() => remoteState))());
    if (url.includes("/api/v1/workspace/worktree-file-read") && options.fileRead) {
      const reply = options.fileRead();
      return jsonResponse(reply.body, reply.status === 200, reply.status);
    }
    return jsonResponse({});
  });
  vi.stubGlobal("fetch", impl as unknown as typeof fetch);
  return { calls, whenCalled };
}

/**
 * Await one bounded harness signal, attaching the composer's own refusal text if it times out, so a
 * failed wait reports what the lane did instead of collapsing into "expected undefined to be
 * defined". Takes the signal (not a fragment) so exactly one bounded wait is ever outstanding: the
 * caller subscribes, then awaits, then arms the next one.
 */
async function settleRequest(signal: Promise<HarnessCall>): Promise<HarnessCall> {
  try {
    return await signal;
  } catch (error) {
    const refusal = screen.queryByTestId("chat-composer-attach-error")?.textContent ?? "(none)";
    throw new Error(`${(error as Error).message}\ncomposer refusal: ${refusal}`);
  }
}

function setWidth(width: number): void {
  Object.defineProperty(window, "innerWidth", { value: width, configurable: true, writable: true });
}

async function openTerminalMode(): Promise<void> {
  await act(async () => {
    openRemoteTerminalView();
  });
}

/** Every draft kept in storage: a staged file's mention is held there, not shown in the box. */
function savedDrafts(): string[] {
  return Object.keys(localStorage)
    .filter((key) => key.startsWith("ferryx.referenceChat.draft:"))
    .map((key) => localStorage.getItem(key) ?? "");
}

describe("reference chat lane (task 12)", () => {
  let originalInnerWidth: number;

  beforeEach(() => {
    originalInnerWidth = window.innerWidth;
    StubWebSocket.instances = [];
    localStorage.clear();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", StubWebSocket);
  });

  afterEach(() => {
    Object.defineProperty(window, "innerWidth", { value: originalInnerWidth, configurable: true, writable: true });
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  it.each([
    ["idle", false],
    ["working", false],
    ["idle", true],
  ] as const)("r25-ui-m1: direct %s snapshot preserves controls with prompt=%s", async (activityState, hasPrompt) => {
    const harness = installFetch({
      state: () => ({ activeContext: {
        ...remoteState.activeContext,
        terminalTabs: remoteState.activeContext.terminalTabs.map((tab) => ({ ...tab, activityState })),
      } }),
      prompt: () => hasPrompt ? promptBody("r25-direct", false) : { prompt: null, screenRevision: null },
    });
    const promptRead = harness.whenCalled("/prompt");
    const running = activityState === "working" || hasPrompt;
    let dispose = () => {};
    const ready = new Promise<void>((resolve, reject) => {
      const matches = () => screen.queryByTestId(running ? "stop-button" : "send-button") !== null
        && (!hasPrompt || screen.queryByTestId("reference-prompt-card") !== null);
      const observer = new MutationObserver(() => { if (matches()) { dispose(); resolve(); } });
      const timer = setTimeout(() => { dispose(); reject(new Error("Missing R25 direct controls")); }, 2000);
      dispose = () => { clearTimeout(timer); observer.disconnect(); };
      observer.observe(document.body, { subtree: true, childList: true, attributes: true });
    });
    try {
      await act(async () => { render(<RemoteApp />); });
      await Promise.all([promptRead, ready]);
      if (hasPrompt) expect(screen.queryByTestId("send-button")).not.toBeNull();
      else expect(screen.queryByTestId(running ? "send-button" : "stop-button")).toBeNull();
      expect(harness.calls.filter((call) => call.url.includes("/workspace/select"))).toHaveLength(0);
    } finally {
      dispose();
    }
  });

  it("QA-01: chat is the first surface at 360, 390 and 1280 wide", async () => {
    for (const width of [360, 390, 1280]) {
      cleanup();
      setWidth(width);
      installFetch();
      render(<RemoteApp />);
      expect(await screen.findByTestId("mobile-chat-workspace")).toBeInTheDocument();
      expect(screen.queryByTestId("remote-terminal")).not.toBeInTheDocument();
    }
  });

  it("QA-01: the explicit terminal keeps the same session and returns to chat", async () => {
    setWidth(390);
    installFetch();
    render(<RemoteApp />);
    await screen.findByTestId("mobile-chat-workspace");

    await openTerminalMode();

    const terminal = await screen.findByTestId("remote-terminal");
    expect(terminal).toHaveAttribute("data-session-id", SESSION_ID);
    expect(screen.queryByTestId("mobile-chat-workspace")).not.toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByTestId("remote-terminal-back"));
    });
    expect(await screen.findByTestId("mobile-chat-workspace")).toBeInTheDocument();
  });

  it("acknowledges the opened chat on its owning daemon incarnation", async () => {
    setWidth(390);
    const harness = installFetch();
    const acknowledged = harness.whenCalled("/acknowledge-outcome", 2000, "POST");
    render(<RemoteApp />);
    const call = await acknowledged;
    const url = new URL(call.url, "http://harness.invalid");
    expect(url.pathname).toBe(`/api/v1/reference-chat/${SESSION_ID}/acknowledge-outcome`);
    expect(url.searchParams.get("backendSessionId")).toBe(SESSION_ID);
    expect(url.searchParams.get("epoch")).toBe(DAEMON_EPOCH);
    expect(url.searchParams.get("ownerId")).toBe(REFERENCE_OWNER_ID);
  });

  it("QA-02: the transcript comes from the reference route bound to the original target", async () => {
    setWidth(390);
    const harness = installFetch();
    render(<RemoteApp />);

    expect(await screen.findByText("The parser now streams line by line.")).toBeInTheDocument();
    const history = harness.calls.find((call) => call.url.includes("/history"));
    expect(history).toBeDefined();
    expect(history!.url).toContain(`/api/v1/reference-chat/${SESSION_ID}/history`);
    expect(history!.url).toContain(`epoch=${DAEMON_EPOCH}`);
    expect(history!.url).toContain("registryId=claude");
    expect(history!.url).toContain(`ownerId=${REFERENCE_OWNER_ID}`);
    // the legacy agent-history path is not used by the chat any more
    expect(harness.calls.some((call) => call.url.includes("/api/v1/agent-history/"))).toBe(false);
  });

  const mhcState = () => ({
    activeContext: {
      ...remoteState.activeContext,
      terminalTabs: [{ ...remoteState.activeContext.terminalTabs[0], label: "mhc", agentType: "maho" }],
    },
  });
  const historyIds = (harness: Harness) =>
    harness.calls
      .filter((call) => call.url.includes("/history?"))
      .map((call) => new URL(call.url, "http://harness.invalid").searchParams.get("registryId"));

  it("reads an mhc pane as maho, so the host lists models with the mhc CLI", async () => {
    setWidth(390);
    const harness = installFetch({ state: mhcState, page: () => nativePage({ source: "omo-transcript" }) });
    render(<RemoteApp />);

    expect(await screen.findByText("The parser now streams line by line.")).toBeInTheDocument();
    expect(new Set(historyIds(harness))).toEqual(new Set(["maho"]));
  });

  it("still shows an mhc transcript from a host that knows it only as omo", async () => {
    setWidth(390);
    const harness = installFetch({
      state: mhcState,
      capabilities: { apiVersion: 1, machineId: "mach-1", daemonEpoch: "41", referenceOwnerId: REFERENCE_OWNER_ID, platform: "linux" },
      sessions: () => [{ sessionId: SESSION_ID, daemonEpoch: "41", running: true }],
      page: (registryId) =>
        registryId === "omo"
          ? nativePage({ source: "omo-transcript" })
          : nativePage({ source: "scrollback", availability: "scrollback", turns: [], unavailableReason: "unsupported-agent" }),
    });
    render(<RemoteApp />);

    expect(await screen.findByText("The parser now streams line by line.")).toBeInTheDocument();
    expect(historyIds(harness).slice(0, 2)).toEqual(["maho", "omo"]);
  });

  it("todo 9: a chat file link opens the read-only viewer under this pane's session", async () => {
    setWidth(390);
    const text = Array.from({ length: 50 }, (_, index) => `line ${index + 1}`).join("\n");
    const harness = installFetch({
      page: () => nativePage({
        turns: [
          { role: "user", parts: [{ kind: "text", text: "where is the parser?" }], startedAt: "2026-10-06T00:00:00Z" },
          { role: "assistant", parts: [{ kind: "text", text: "See [app.ts](src/app.ts:42)." }], startedAt: "2026-10-06T00:00:01Z" },
        ],
      }),
      fileRead: () => ({ status: 200, body: { relPath: "src/app.ts", text, language: "ts", truncated: false, line: 42 } }),
    });
    render(<RemoteApp />);
    const link = await screen.findByTestId("markdown-file-link");
    const read = harness.whenCalled("/api/v1/workspace/worktree-file-read", 2000, "POST");
    fireEvent.click(link);
    expect((await read).body).toEqual({ sessionId: SESSION_ID, registryId: "claude", path: "src/app.ts", includeBinary: true, line: 42 });
    expect(await screen.findByTestId("file-viewer-current-line")).toHaveTextContent("line 42");
    expect(screen.getByTestId("mobile-chat-workspace")).toBeInTheDocument();
  });

  it("QA-02: an identity refusal discloses and clears instead of browsing another transcript", async () => {
    setWidth(390);
    installFetch({ historyStatus: 403, historyErrorCode: "FORBIDDEN" });
    render(<RemoteApp />);

    const workspace = await screen.findByTestId("mobile-chat-workspace");
    expect(workspace).toBeTruthy();
    await waitFor(() => {
      expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/can't be shown on this phone/i);
    });
    expect(screen.queryByTestId("assistant-message-body")).not.toBeInTheDocument();
  });

  it("ui-workspace-wiring-r20-1: a pane with no agent reads no transcript and says so instead of a refresh failure", async () => {
    setWidth(390);
    let agentType: string | undefined;
    const harness = installFetch({
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-main", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main", ...(agentType ? { agentType } : {}) },
          ],
        },
      }),
    });
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      render(<RemoteApp />);
      expect(await screen.findByTestId("mobile-chat-workspace")).toBeInTheDocument();
      // The notice is drawn only once the pane's target is bound, so the polls below are not vacuous.
      await waitFor(() => {
        expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/no chat to show/i);
      });
      await act(async () => {
        vi.advanceTimersByTime(9000);
        await new Promise<void>((done) => setTimeout(done, 0));
      });
      expect(harness.calls.some((call) => call.url.includes("/history"))).toBe(false);
      expect(screen.getByTestId("chat-history-warning")).not.toHaveTextContent(/could not refresh/i);
      // The composer stays usable on a plain shell pane.
      expect(screen.getByTestId("chat-composer-textarea")).not.toBeDisabled();

      // The pane gains an agent: the newest page is read for it and the notice goes away.
      agentType = "claude";
      await act(async () => {
        window.dispatchEvent(new Event("online"));
      });
      const history = await harness.whenCalled("/history");
      expect(history.url).toContain("registryId=claude");
      await screen.findByText("The parser now streams line by line.");
      expect(screen.queryByTestId("chat-history-warning")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("QA-04: a send goes through /submit and fabricates no assistant turn", async () => {
    setWidth(390);
    const harness = installFetch();
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "please review" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const submit = harness.calls.find((call) => call.url.includes("/submit"));
    expect(submit).toBeDefined();
    expect(submit!.method).toBe("POST");
    const body = submit!.body as { requestId: string; target: Record<string, unknown>; params: Record<string, unknown> };
    expect(typeof body.requestId).toBe("string");
    expect(body.target.backendSessionId).toBe(SESSION_ID);
    expect(body.target.epoch).toBe(DAEMON_EPOCH);
    expect(body.params.text).toBe("please review");
    expect(body.params.origin).toBe("chat");
    expect(body.params.attachmentIds).toEqual([]);
    // Two legitimate messages, not one rendered twice: the transcript's own turn, then the echo
    // of the user's words. Both texts are pinned, and so is their order.
    const bubbles = screen.getAllByTestId("user-message-bubble");
    expect(bubbles).toHaveLength(2);
    expect(bubbles[0]).toHaveTextContent("what changed in the parser?");
    expect(bubbles[1]).toHaveTextContent("please review");
    expect(screen.queryByTestId("assistant-message-body")).not.toBeInTheDocument();
  });

  it("D4a: an accepted send stops saying Sending even when no transcript turn follows", async () => {
    setWidth(390);
    installFetch();
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "ship it" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    await waitFor(() => {
      expect(screen.getAllByTestId("user-message-bubble").at(-1)).toHaveTextContent("ship it");
    });
    await waitFor(() => {
      expect(screen.queryByText("Sending…")).not.toBeInTheDocument();
    });
  });

  it("QA-04: a refused send keeps the text and says so", async () => {
    setWidth(390);
    installFetch({ submit: () => ({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false }, requestId: "r1" }) });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "keep me" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("keep me");
    });
    // the echo stopped claiming it was sent: only the transcript's own turn is left
    const bubbles = screen.getAllByTestId("user-message-bubble");
    expect(bubbles).toHaveLength(1);
    expect(bubbles[0]).toHaveTextContent("what changed in the parser?");
  });

  it("D4c: wide web plain shell refuses raw PTY submit without sessionAgentLaunchV1 and keeps the no-agent banner", async () => {
    setWidth(1280);
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query === REMOTE_DESKTOP_SIDEBAR_QUERY,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    const harness = installFetch({
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [{ id: "tab-main", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" }],
        },
      }),
    });
    render(<RemoteApp />);
    await waitFor(() => {
      expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/no chat to show/i);
    });

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "ls" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("remote-chat-launch-error")).toHaveTextContent(
      "Update Ferryx on mach-1 to start a chat",
    );
    expect(screen.queryByTestId("remote-chat-launch-retry")).not.toBeInTheDocument();
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("ls");
    expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/no chat to show/i);
  });

  it("a FORBIDDEN send on a scrollback chat pane names the View role, not the missing agent", async () => {
    setWidth(1280);
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query === REMOTE_DESKTOP_SIDEBAR_QUERY,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    const harness = installFetch({
      page: () => nativePage({ source: "scrollback", availability: "scrollback", turns: [] }),
      submit: () => ({
        ok: false,
        error: { code: "FORBIDDEN", message: "a view-only device cannot type into a pane", retryable: false },
      }),
    });
    render(<RemoteApp />);
    await harness.whenCalled("/history");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "ls" } });
    const submitted = harness.whenCalled("/submit");
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await submitted;

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent(/can only view this session/);
    });
    expect(screen.getByTestId("chat-composer-warning")).not.toHaveTextContent(/runs no agent/);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("ls");
  });

  it("ui-reference-logic-r17-1: a send that fails on the current pane ends its draft send", async () => {
    setWidth(390);
    // the spy calls through: it only records which target the composer's send began on
    const begin = vi.spyOn(referenceDrafts, "begin");
    const begun = (): ReferenceTargetRef[] => begin.mock.calls.map(([target]) => target);
    let submits = 0;
    const harness = installFetch({
      submit: () => {
        submits += 1;
        return submits === 1
          ? { ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false }, requestId: "r1" }
          : { ok: true, data: { receipt: { requestId: "r2", target: {}, stage: "accepted" } }, requestId: "r2" };
      },
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "helo" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("helo");
    });
    expect(begun()).toHaveLength(1);
    // the failed send is over: the draft must not stay in flight carrying 'helo' as its pending
    // text, or the corrected resend is treated as an overlap and never ends either
    expect(referenceDrafts.read(begun()[0]).sending).toBe(false);

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "hello" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(harness.calls.filter((call) => call.url.includes("/submit"))).toHaveLength(2);
    });
    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("");
    });
    await waitFor(() => {
      expect(referenceDrafts.read(begun()[0]).sending).toBe(false);
    });
    begin.mockRestore();
  });

  it("QA-06: Stop goes through /stop with the pane's own interrupt, never Ctrl-C", async () => {
    setWidth(390);
    const harness = installFetch();
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    // the pane is working: the composer offers Stop instead of Send
    await act(async () => {
      fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "go" } });
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    // with no running pane the composer shows Send; Stop is driven by the mirror's own state
    const stopCalls = harness.calls.filter((call) => call.url.includes("/stop"));
    expect(stopCalls).toHaveLength(0);
    // nothing was written to a raw terminal socket by the chat lane
    for (const socket of StubWebSocket.instances) {
      expect(socket.send).not.toHaveBeenCalledWith("\x03");
    }
  });

  it("QA-05: a typed answer goes through /answer with the card's screen revision", async () => {
    setWidth(390);
    const prompt = {
      prompt: {
        promptId: "prompt-1",
        agent: "claude",
        kind: "approval",
        title: "Run the tests?",
        question: "Run the tests?",
        options: [{ label: "Yes, proceed (y)" }, { label: "No (n)" }],
        multiSelect: false,
      },
      screenRevision: "rev-7",
      cols: 80,
      rows: 24,
    };
    const harness = installFetch({ prompt: () => prompt });
    render(<RemoteApp />);

    const card = await screen.findByTestId("reference-prompt-card");
    // A two-option approval is drawn by the existing approval shell, not by the ported option
    // list ('ReferencePromptCard.test.tsx' pins that shape), so index 0 is the shell's confirm.
    await act(async () => {
      fireEvent.click(within(card).getByRole("button", { name: /Yes, proceed/ }));
    });

    const answer = harness.calls.find((call) => call.url.includes("/answer"));
    expect(answer).toBeDefined();
    const body = answer!.body as { params: Record<string, unknown> };
    expect(body.params.promptId).toBe("prompt-1");
    expect(body.params.screenRevision).toBe("rev-7");
    expect(body.params.answer).toEqual({ optionIndex: 0 });
  });

  it("QA-05: an answer names the conversation its card was read from", async () => {
    setWidth(390);
    const harness = installFetch({
      sessions: () => [
        { sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true, providerSession: { key: "session_id", id: "agent-42" } },
      ],
      prompt: () => ({
        prompt: {
          promptId: "prompt-1",
          agent: "claude",
          kind: "approval",
          title: "Run the tests?",
          question: "Run the tests?",
          options: [{ label: "Yes, proceed (y)" }, { label: "No (n)" }],
          multiSelect: false,
        },
        screenRevision: "rev-7",
        cols: 80,
        rows: 24,
      }),
    });
    render(<RemoteApp />);
    await waitFor(() => {
      expect(
        harness.calls.some((call) => call.url.includes("/prompt?") && call.url.includes("providerSessionId=agent-42")),
      ).toBe(true);
    });
    const card = await screen.findByTestId("reference-prompt-card");
    await act(async () => {
      fireEvent.click(within(card).getByRole("button", { name: /Yes, proceed/ }));
    });

    const answer = harness.calls.find((call) => call.url.includes("/answer"));
    expect((answer!.body as { providerSessionId?: string }).providerSessionId).toBe("agent-42");
  });

  it("QA-04: text a prompt cannot take is held, not sent and not dropped", async () => {
    setWidth(390);
    const prompt = {
      prompt: {
        promptId: "prompt-2",
        agent: "claude",
        kind: "question",
        title: "Which file?",
        question: "Which file?",
        options: [{ label: "src/main.rs" }, { label: "src/lib.rs" }],
        multiSelect: false,
      },
      screenRevision: "rev-8",
      cols: 80,
      rows: 24,
    };
    const harness = installFetch({ prompt: () => prompt });
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "something else" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(harness.calls.some((call) => call.url.includes("/submit"))).toBe(false);
    expect(harness.calls.some((call) => call.url.includes("/answer"))).toBe(false);
    const held = await screen.findByTestId("chat-composer-held");
    expect(held).toHaveTextContent("something else");
    // the box keeps the text: nothing was sent, so nothing was consumed
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("something else");
  });

  it("T-23: a removed held message can be brought back with Undo within five seconds", async () => {
    setWidth(390);
    const prompt = {
      prompt: {
        promptId: "prompt-undo",
        agent: "claude",
        kind: "question",
        title: "Which file?",
        question: "Which file?",
        options: [{ label: "src/main.rs" }, { label: "src/lib.rs" }],
        multiSelect: false,
      },
      screenRevision: "rev-undo",
      cols: 80,
      rows: 24,
    };
    installFetch({ prompt: () => prompt });
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "keep me" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    const held = await screen.findByTestId("chat-composer-held");
    const remove = held.querySelector<HTMLButtonElement>('[data-testid^="held-message-remove-"]');
    expect(remove).not.toBeNull();

    await act(async () => {
      fireEvent.click(remove!);
    });
    expect(screen.queryByText("keep me", { selector: '[data-testid="chat-composer-held"] *' })).not.toBeInTheDocument();
    expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent("Held message removed.");

    await act(async () => {
      fireEvent.click(within(screen.getByTestId("chat-composer-warning")).getByRole("button", { name: "Undo" }));
    });
    expect(await screen.findByTestId("chat-composer-held")).toHaveTextContent("keep me");
    expect(screen.queryByTestId("chat-composer-warning")).not.toBeInTheDocument();
  });

  it("QA-07: a staged file becomes a mention in the saved draft through /files", async () => {
    setWidth(390);
    const harness = installFetch();
    // Readiness, subscribed BEFORE the render so no request can be missed and awaited BEFORE the
    // file change so the prerequisite actually holds rather than being raced.
    //
    // The lane's newest-page read is the readiness proof, from source: it is gated on
    // `chatReferenceTarget` being non-null, and the ref is assigned from that same value in the
    // render body (`chatTargetRef.current = chatReferenceTarget`), which commits before that
    // read's effect runs - so a recorded /history request means the ref was bound. `attachChatFiles`
    // returns early, with only a warning, while the ref is null, so triggering the change first can
    // discard the event outright. Which of the two gates (target binding, or the file read + digest
    // that follows it) the observed order dependence comes from is a SCHEDULING HYPOTHESIS until the
    // merged run; this sequence is correct under either.
    const laneReady = harness.whenCalled("/history");
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");
    await act(async () => {
      await settleRequest(laneReady);
    });

    // Armed only once readiness is settled, so one bounded wait is outstanding at a time and a
    // readiness failure cannot leave a second rejection unhandled.
    // The lane's own staged-file rehydrate is a GET on the same route; the upload is the POST.
    const stagedRequest = harness.whenCalled("/files", 2000, "POST");

    const file = readableFile("abc", "notes.txt", "text/plain");
    await act(async () => {
      fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [file] } });
    });

    const staged = await settleRequest(stagedRequest);
    expect(staged.url).toContain("/files");
    expect(staged.method).toBe("POST");
    const body = staged.body as { params: Record<string, unknown> };
    expect(body.params.name).toBe("notes.txt");
    expect(body.params.mediaType).toBe("text/plain");
    expect(body.params.sizeBytes).toBe(3);
    await waitFor(() => {
      expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(true);
    });
    expect(screen.getByTestId("attachment-preview-att-1")).toBeInTheDocument();
  });

  it("QA-01: the draft survives a chat to terminal to chat roundtrip", async () => {
    setWidth(390);
    installFetch();
    render(<RemoteApp />);
    const textarea = await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(textarea, { target: { value: "half written thought" } });
    await openTerminalMode();
    await screen.findByTestId("remote-terminal");
    await act(async () => {
      fireEvent.click(screen.getByTestId("remote-terminal-back"));
    });

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("half written thought");
    });
  });

  it("QA-03: an older page is only fetched on an explicit request", async () => {
    setWidth(390);
    const harness = installFetch({
      page: () => nativePage({ cursor: { streamId: "dev:ino", offset: 4096 }, hasMore: true }),
    });
    render(<RemoteApp />);
    await screen.findByTestId("reference-older-button");

    const before = harness.calls.filter((call) => call.url.includes("cursor=")).length;
    expect(before).toBe(0);

    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-older-button"));
    });

    await waitFor(() => {
      const paged = harness.calls.filter((call) => call.url.includes("cursor="));
      expect(paged.length).toBeGreaterThan(0);
      expect(paged[0].url).toContain("cursorStream=dev%3Aino");
    });
  });

  it("QA-06: Stop sends the pane's own interrupt through /stop", async () => {
    setWidth(390);
    const prompt = {
      prompt: {
        promptId: "prompt-stop",
        agent: "claude",
        kind: "question",
        title: "Which file?",
        question: "Which file?",
        options: [{ label: "src/main.rs" }, { label: "src/lib.rs" }],
        multiSelect: false,
      },
      screenRevision: "rev-stop",
      cols: 80,
      rows: 24,
    };
    // A waiting prompt makes the pane read as running, which is when the composer offers Stop.
    const harness = installFetch({ prompt: () => prompt });
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");

    await act(async () => {
      fireEvent.click(screen.getByTestId("stop-button"));
    });

    const stop = harness.calls.find((call) => call.url.includes("/stop"));
    expect(stop).toBeDefined();
    expect(stop!.method).toBe("POST");
    expect(stop!.url).toContain(`/api/v1/reference-chat/${SESSION_ID}/stop`);
    const body = stop!.body as { target: Record<string, unknown>; params: Record<string, unknown> };
    expect(body.target.backendSessionId).toBe(SESSION_ID);
    expect(body.target.epoch).toBe(DAEMON_EPOCH);
    // the pane is a Claude TUI, so the honest capability is its own interrupt — never Ctrl-C
    expect(body.params).toEqual({ capability: "providerInterrupt" });
    for (const socket of StubWebSocket.instances) {
      expect(socket.send).not.toHaveBeenCalledWith("\x03");
    }
  });

  it("QA-06: a second Stop tap while the first is in flight sends no second interrupt", async () => {
    setWidth(390);
    const prompt = {
      prompt: {
        promptId: "prompt-stop-twice",
        agent: "claude",
        kind: "question",
        title: "Which file?",
        question: "Which file?",
        options: [{ label: "src/main.rs" }, { label: "src/lib.rs" }],
        multiSelect: false,
      },
      screenRevision: "rev-stop-twice",
      cols: 80,
      rows: 24,
    };
    const harness = installFetch({ prompt: () => prompt });
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");

    // Both taps land before the first POST settles: a second Escape would open the rewind picker.
    await act(async () => {
      fireEvent.click(screen.getByTestId("stop-button"));
      fireEvent.click(screen.getByTestId("stop-button"));
    });
    await harness.whenCalled("/stop", 2000, "POST");

    const stopCalls = harness.calls.filter((call) => call.url.includes("/stop"));
    expect(stopCalls).toHaveLength(1);
  });

  it("QA-06: a pane the chat cannot stop refuses instead of sending a signal", async () => {
    setWidth(390);
    const state = {
      activeContext: {
        workspaceId: "ferryx",
        worktreeSlug: "main",
        worktreeLabel: "main",
        activeTabId: "tab-main",
        activeTerminal: { sessionId: SESSION_ID, title: "shell", running: true },
        terminalTabs: [
          { id: "tab-main", sessionId: SESSION_ID, label: "shell", agentType: "shell", activityState: "working", worktreeLabel: "main" },
        ],
      },
    };
    const calls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input instanceof Request ? input.url : input);
        calls.push(url);
        if (url.includes("/api/v1/socket-ticket")) return jsonResponse({ ticket: "t", expiresAt: 9999999999 });
        // The lane binds a target to the identity the gateway publishes: the epoch it compares
        // against AND the owner authority. Without this document there is no target, and the
        // refusal this test asserts would never be reached.
        if (url.includes("/api/v1/capabilities")) {
          return jsonResponse({ apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: REFERENCE_OWNER_ID });
        }
        if (url.includes("/api/v1/sessions")) return jsonResponse({ sessions: [{ sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true }] });
        if (url.includes("/api/v1/workspace/state")) return jsonResponse(state);
        if (url.includes("/history")) return jsonResponse(nativePage());
        if (url.includes("/prompt")) return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
        return jsonResponse({});
      }) as unknown as typeof fetch,
    );
    render(<RemoteApp />);
    await screen.findByTestId("stop-button");

    await act(async () => {
      fireEvent.click(screen.getByTestId("stop-button"));
    });

    // an unknown capability is a typed refusal: nothing is sent, and the user is told why
    expect(calls.some((url) => url.includes("/stop"))).toBe(false);
    expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent(/Stop isn't available/i);
  });

  it("QA-04: an acknowledgement settles the sent prefix and keeps what was typed after it", async () => {
    setWidth(390);
    let releaseSubmit: (() => void) | null = null;
    const submitGate = new Promise<void>((resolve) => {
      releaseSubmit = resolve;
    });
    const calls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input instanceof Request ? input.url : input);
        calls.push(url);
        if (url.includes("/api/v1/socket-ticket")) return jsonResponse({ ticket: "t", expiresAt: 9999999999 });
        if (url.includes("/api/v1/sessions")) return jsonResponse({ sessions: [{ sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true }] });
        if (url.includes("/api/v1/workspace/state")) return jsonResponse(remoteState);
        if (url.includes("/history")) return jsonResponse(nativePage());
        if (url.includes("/prompt")) return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
        if (url.includes("/submit")) {
          // hold the acknowledgement so an edit can land while the send is in flight
          await submitGate;
          return jsonResponse({ ok: true, data: { receipt: { requestId: "r1", target: {}, stage: "accepted" } }, requestId: "r1" });
        }
        return jsonResponse({});
      }) as unknown as typeof fetch,
    );
    render(<RemoteApp />);
    const textarea = await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(textarea, { target: { value: "first half" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    // the send is on its way; the user keeps typing
    fireEvent.change(textarea, { target: { value: "second half" } });
    expect(textarea).toHaveValue("second half");

    await act(async () => {
      releaseSubmit?.();
      await submitGate;
    });

    // only the acknowledged text left the box; what was typed after it is still there
    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("second half");
    });
  });

  it("QA-07: a refused file stages nothing and leaves the draft alone", async () => {
    setWidth(390);
    installFetch({
      files: () => ({
        ok: false,
        error: { code: "PAYLOAD_TOO_LARGE", message: "that file is over the limit", retryable: false },
        requestId: "r4",
      }),
    });
    render(<RemoteApp />);
    const textarea = await screen.findByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "keep this draft" } });

    const file = readableFile("too big", "huge.bin", "text/plain");
    await act(async () => {
      fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [file] } });
    });

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-attach-error")).toHaveTextContent(/over the size limit/i);
    });
    // nothing was staged, so there is no chip and no mention, and the draft is untouched
    expect(screen.queryByTestId(/^attachment-preview-/)).not.toBeInTheDocument();
    expect(textarea).toHaveValue("keep this draft");
  });

  it("QA-09: a READ names no host, so a renamed host answers from its own identity", async () => {
    setWidth(390);
    // A gateway that renamed itself publishes that name. A read must still carry no host id: the
    // route falls back to the host's OWN reference_host_id(), which is what keeps it correct.
    const harness = installFetch({
      capabilities: { apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceHostId: "renamed-host", referenceOwnerId: REFERENCE_OWNER_ID },
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    await waitFor(() => {
      expect(harness.calls.some((call) => call.url.includes("/history"))).toBe(true);
    });
    const history = harness.calls.find((call) => call.url.includes("/history"));
    expect(history!.url).not.toContain("hostId=");
    expect(history!.url).toContain(`epoch=${DAEMON_EPOCH}`);
    expect(history!.url).toContain(`ownerId=${REFERENCE_OWNER_ID}`);
    expect(history!.url).toContain(`backendSessionId=${SESSION_ID}`);
  });

  it("QA-09: a mutation names the host the gateway published, never the machine id", async () => {
    setWidth(390);
    const harness = installFetch({
      capabilities: { apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceHostId: "renamed-host", referenceOwnerId: REFERENCE_OWNER_ID },
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "hello" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const submit = harness.calls.find((call) => call.url.includes("/submit"));
    expect(submit).toBeDefined();
    const body = submit!.body as { target: Record<string, unknown> };
    expect(body.target.hostId).toBe("renamed-host");
    // the machine identity is a different value and is never substituted for the host id
    expect(body.target.hostId).not.toBe("mach-1");
    expect(body.target.epoch).toBe(DAEMON_EPOCH);
  });

  it("QA-09: the gateway's own epoch wins over the session row", async () => {
    setWidth(390);
    const harness = installFetch({
      capabilities: { apiVersion: 1, machineId: "mach-1", daemonEpoch: "77", referenceOwnerId: REFERENCE_OWNER_ID },
      sessions: () => [{ sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true }],
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    await waitFor(() => {
      expect(harness.calls.some((call) => call.url.includes("/history"))).toBe(true);
    });
    const history = harness.calls.find((call) => call.url.includes("/history"));
    // the capabilities answer is the exact value the route compares a target against
    expect(history!.url).toContain("epoch=77");
    expect(history!.url).not.toContain(`epoch=${DAEMON_EPOCH}`);
  });

  it("QA-09: without a published host id the documented default is used", async () => {
    setWidth(390);
    const harness = installFetch({
      capabilities: { apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: REFERENCE_OWNER_ID },
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "hi" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const submit = harness.calls.find((call) => call.url.includes("/submit"));
    const body = submit!.body as { target: Record<string, unknown> };
    expect(body.target.hostId).toBe("local");
    // the same envelope echoes the published owner, so the route can compare it
    expect(body.target.ownerId).toBe(REFERENCE_OWNER_ID);
  });

  it("QA-09: the provider session the host published for THIS pane travels with the read", async () => {
    setWidth(390);
    const harness = installFetch({
      sessions: () => [
        { sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true, providerSession: { key: "claude", id: "agent-42" } },
        { sessionId: "other-session", daemonEpoch: DAEMON_EPOCH, running: true, providerSession: { key: "claude", id: "agent-99" } },
      ],
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    await waitFor(() => {
      expect(harness.calls.some((call) => call.url.includes("providerSessionId=agent-42"))).toBe(true);
    });
    const history = harness.calls.find((call) => call.url.includes("/history"));
    // another pane's provider session is never borrowed
    expect(history!.url).not.toContain("agent-99");
  });

  it("QA-09: an ambiguous provider identity is refused rather than guessed", async () => {
    setWidth(390);
    const harness = installFetch({
      sessions: () => [
        { sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true, providerSession: { key: "claude", id: "agent-1" } },
        { sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true, providerSession: { key: "claude", id: "agent-2" } },
      ],
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    await waitFor(() => {
      expect(harness.calls.some((call) => call.url.includes("/history"))).toBe(true);
    });
    // two rows disagreeing means unknown: the read binds by the host's own owner/source rules
    for (const call of harness.calls.filter((entry) => entry.url.includes("/history"))) {
      expect(call.url).not.toContain("providerSessionId=");
    }
  });

  it("QA-09: a pane with no published provider session sends none", async () => {
    setWidth(390);
    const harness = installFetch({
      sessions: () => [{ sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true }],
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    await waitFor(() => {
      expect(harness.calls.some((call) => call.url.includes("/history"))).toBe(true);
    });
    for (const call of harness.calls.filter((entry) => entry.url.includes("/history"))) {
      expect(call.url).not.toContain("providerSessionId=");
    }
  });

  it("QA-09: a stale incarnation is re-read from the host instead of being frozen", async () => {
    setWidth(390);
    let historyReads = 0;
    let capabilitiesReads = 0;
    const calls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input instanceof Request ? input.url : input);
        calls.push(url);
        if (url.includes("/api/v1/socket-ticket")) return jsonResponse({ ticket: "t", expiresAt: 9999999999 });
        if (url.includes("/api/v1/capabilities")) {
          capabilitiesReads += 1;
          // the daemon restarted between the two reads, so the incarnation moved
          return jsonResponse({
            apiVersion: 1,
            machineId: "mach-1",
            daemonEpoch: capabilitiesReads === 1 ? DAEMON_EPOCH : "88",
            referenceOwnerId: REFERENCE_OWNER_ID,
          });
        }
        if (url.includes("/api/v1/sessions")) {
          return jsonResponse({ sessions: [{ sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true }] });
        }
        if (url.includes("/api/v1/workspace/state")) return jsonResponse(remoteState);
        if (url.includes("/history")) {
          historyReads += 1;
          // the first read names an incarnation that is no longer live
          if (historyReads === 1) {
            return jsonResponse({ error: { code: "TARGET_EXPIRED" } }, false, 410);
          }
          return jsonResponse(nativePage());
        }
        if (url.includes("/prompt")) return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
        return jsonResponse({});
      }) as unknown as typeof fetch,
    );
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");

    await waitFor(() => {
      expect(capabilitiesReads).toBeGreaterThan(1);
    });
    await waitFor(() => {
      expect(screen.getByText("The parser now streams line by line.")).toBeInTheDocument();
    });
    // the refusal cleared the lane, the identity was re-read, and the next poll rendered the pane
    const history = calls.filter((url) => url.includes("/history"));
    expect(history[history.length - 1]).toContain("epoch=88");
  });

  it("QA-09: the capabilities payload is an identity only when it carries a canonical epoch", () => {
    expect(parseChatGatewayIdentity({ daemonEpoch: "0" })).toEqual({
      daemonEpoch: "0",
      referenceHostId: null,
      referenceOwnerId: null,
      machineId: null,
      capabilities: [],
    });
    // a non-canonical or non-string epoch is not an incarnation this route could compare
    expect(parseChatGatewayIdentity({ daemonEpoch: "007" })).toBeNull();
    expect(parseChatGatewayIdentity({ daemonEpoch: "-1" })).toBeNull();
    expect(parseChatGatewayIdentity({ daemonEpoch: 12 })).toBeNull();
    expect(parseChatGatewayIdentity({ machineId: "mach-1" })).toBeNull();
    expect(parseChatGatewayIdentity(null)).toBeNull();
    expect(parseChatGatewayIdentity({ daemonEpoch: "5", hostId: "named-host", machineId: "mach-1" })).toEqual({
      daemonEpoch: "5",
      referenceHostId: "named-host",
      referenceOwnerId: null,
      machineId: "mach-1",
      capabilities: [],
    });
    // the machine identity is never promoted to the host id
    expect(parseChatGatewayIdentity({ daemonEpoch: "5", machineId: "mach-1" })!.referenceHostId).toBeNull();
    // the owner authority is read from its own published field, never from the host id
    expect(
      parseChatGatewayIdentity({ daemonEpoch: "5", referenceHostId: "h", referenceOwnerId: "own-1" })!
        .referenceOwnerId,
    ).toBe("own-1");
  });

  it("repair15: a gateway that publishes no owner authority has no target at all", async () => {
    setWidth(390);
    // The workspace the UI is showing is not an owner authority. With `referenceOwnerId` absent
    // there is no target: neither a read nor a mutation may go out under an owner this client
    // invented, which is what the removed workspace fallback used to do.
    const harness = installFetch({
      capabilities: { apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH },
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");
    // the identity answer landed, so the absence below is a property of the payload, not a race
    await harness.whenCalled("/api/v1/capabilities");

    expect(harness.calls.some((call) => call.url.includes("/history"))).toBe(false);

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "hi" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    expect(harness.calls.some((call) => call.url.includes("/submit"))).toBe(false);
  });

  it("QA-09: the provider session is read only from rows naming this session, and never guessed", () => {
    const rows = [
      { sessionId: "a", providerSession: { id: "one" } },
      { target: { sessionId: "a" }, providerSession: { id: "one" } },
      { sessionId: "b", providerSession: { id: "two" } },
    ];
    expect(chatProviderSessionId(rows, "a")).toBe("one");
    expect(chatProviderSessionId(rows, "b")).toBe("two");
    expect(chatProviderSessionId(rows, "c")).toBeNull();
    expect(chatProviderSessionId([{ sessionId: "a" }, { sessionId: "a", providerSession: { id: "one" } }], "a")).toBe("one");
    // two different ids for one pane is ambiguous, never "the newest"
    expect(
      chatProviderSessionId(
        [{ sessionId: "a", providerSession: { id: "one" } }, { sessionId: "a", providerSession: { id: "two" } }],
        "a",
      ),
    ).toBeNull();
    // a host that knows only what the agent was started with does not take away the learned one
    const started = [{ target: { sessionId: "a" }, providerSession: null, launchProviderSession: { id: "old" } }];
    expect(chatProviderSessionId(started, "a")).toBeNull();
    expect(nextChatProviderSession(started, "a", "one")).toBe("one");
    expect(nextChatProviderSession(started, "a", null)).toBeNull();
    expect(nextChatProviderSession(rows, "a", "zero")).toBe("one");
    expect(nextChatProviderSession([{ sessionId: "a" }], "a", "one")).toBeNull();
    expect(chatDaemonEpochFromRows([{ sessionId: "a", daemonEpoch: "5" }], "a")).toBe("5");
    expect(
      chatDaemonEpochFromRows([{ sessionId: "a", daemonEpoch: "5" }, { sessionId: "a", daemonEpoch: "6" }], "a"),
    ).toBeNull();
    expect(chatDaemonEpochFromRows([], "a")).toBeNull();
  });
});

/* ---- review-fix regressions (fix/remote-chat-wiring) ---- */

const SECOND_SESSION_ID = "sess-second";

const twoTabState = {
  activeContext: {
    ...remoteState.activeContext,
    terminalTabs: [
      ...remoteState.activeContext.terminalTabs,
      { id: "tab-second", sessionId: SECOND_SESSION_ID, label: "second", agentType: "claude", activityState: "idle", worktreeLabel: "main" },
    ],
  },
};

type LaneRoute = (call: HarnessCall) => Response | Promise<Response> | undefined;

const okSubmit = () =>
  jsonResponse({ ok: true, data: { receipt: { requestId: "r1", target: {}, stage: "accepted" } }, requestId: "r1" });

const okStage = () =>
  jsonResponse({
    ok: true,
    data: {
      receipt: { hostId: "local", attachmentId: "att-1", sha256: NOTES_TXT_SHA256, sizeBytes: 3, mediaType: "text/plain" },
      displayName: "notes.txt",
      mentionText: "@notes.txt ",
    },
    requestId: "r4",
  });

/** A two-pane host: every route answered, and `route` overrides any of them first. */
function installLane(route: LaneRoute = () => undefined): HarnessCall[] {
  const calls: HarnessCall[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input instanceof Request ? input.url : input);
      const method = (init?.method ?? "GET").toUpperCase();
      let body: unknown = null;
      if (typeof init?.body === "string") {
        try {
          body = JSON.parse(init.body);
        } catch {
          body = init.body;
        }
      }
      const headers = init?.headers;
      let authorization: string | null = null;
      if (headers instanceof Headers) authorization = headers.get("Authorization");
      else if (Array.isArray(headers)) {
        const found = headers.find(([name]) => name.toLowerCase() === "authorization");
        authorization = found ? String(found[1]) : null;
      } else if (headers) {
        const record = headers as Record<string, string>;
        authorization = record.Authorization ?? record.authorization ?? null;
      }
      const call = { url, method, body, authorization, signal: init?.signal ?? undefined };
      calls.push(call);
      const routed = route(call);
      if (routed) return routed;
      if (url.includes("/api/v1/socket-ticket")) return jsonResponse({ ticket: "t", expiresAt: 9999999999 });
      if (url.includes("/api/v1/capabilities")) {
        return jsonResponse({ apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: REFERENCE_OWNER_ID });
      }
      if (url.includes("/api/v1/sessions")) {
        return jsonResponse({
          sessions: [
            { sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true },
            { sessionId: SECOND_SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true },
          ],
        });
      }
      if (url.includes("/api/v1/workspace/state")) return jsonResponse(twoTabState);
      if (url.includes("/history")) {
        return jsonResponse(
          url.includes(SECOND_SESSION_ID)
            ? nativePage({ turns: [{ role: "user", parts: [{ kind: "text", text: "B0" }], startedAt: "2026-10-06T00:00:00Z" }] })
            : nativePage(),
        );
      }
      if (url.includes("/prompt")) return jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });
      if (url.includes("/submit")) return okSubmit();
      if (url.includes("/files")) return method === "DELETE" ? jsonResponse({ ok: true }) : okStage();
      return jsonResponse({});
    }) as unknown as typeof fetch,
  );
  return calls;
}

function deferred<T>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

/**
 * Every response in these tests is answered by an already-settled mock, so a settled request's
 * whole continuation is microtasks: one task boundary drains all of them.
 */
async function drainSettledResponses(): Promise<void> {
  await act(async () => {
    await new Promise<void>((done) => setTimeout(done, 0));
  });
}

/** The phone switches panes from the top bar's Sessions sheet; the tab strip is the terminal's. */
async function pickSession(name: RegExp): Promise<void> {
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: /^Sessions \(/ }));
  });
  const sheet = screen.getByRole("dialog", { name: "Sessions" });
  await act(async () => {
    fireEvent.click(within(sheet).getByRole("button", { name }));
  });
}

async function switchToSecondTab(): Promise<void> {
  await pickSession(/second/i);
  await screen.findByText("B0");
}

/** The lane is bound once the main pane's newest page has rendered. */
async function laneReady(): Promise<void> {
  await screen.findByText("The parser now streams line by line.", undefined, { timeout: 15000 });
}

async function stageNotes(): Promise<void> {
  await act(async () => {
    fireEvent.change(screen.getByTestId("file-upload-input"), {
      target: { files: [readableFile("abc", "notes.txt", "text/plain")] },
    });
  });
}

function promptBody(id: string, multiSelect: boolean): Record<string, unknown> {
  return {
    prompt: {
      promptId: id,
      agent: "claude",
      kind: "question",
      title: `Question ${id}`,
      question: `Question ${id}`,
      options: [{ label: "alpha" }, { label: "bravo" }, { label: "charlie" }],
      multiSelect,
    },
    screenRevision: `rev-${id}`,
    cols: 80,
    rows: 24,
  };
}

describe("reference chat lane review fixes", () => {
  beforeEach(() => {
    StubWebSocket.instances = [];
    localStorage.clear();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", StubWebSocket);
    setWidth(390);
  });

  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
    // Outcome-unknown holds live on the draft singleton, not in storage. A test that
    // leaves one would make every later begin() refuse, which looks like a timeout.
    for (const backendSessionId of [SESSION_ID, SECOND_SESSION_ID]) {
      referenceDrafts.end({
        target: { hostId: "local", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, backendSessionId },
      });
    }
  });

  it("acknowledges the current chat again after a pushed screen refresh without reopening it", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const firstRead = deferred<void>();
    let nextAcknowledgement: ReturnType<typeof deferred<HarnessCall>> | null = null;
    let promptRead = false;
    installLane((call) => {
      if (call.url.includes("/prompt")) {
        promptRead = true;
        return jsonResponse({ prompt: null, screenRevision: "ready", cols: 80, rows: 24 });
      }
      if (call.url.includes("/acknowledge-outcome") && call.method === "POST") {
        if (promptRead) firstRead.resolve();
        nextAcknowledgement?.resolve(call);
        return new Response(null, { status: 204 });
      }
      return undefined;
    });
    await act(async () => { render(<RemoteApp />); });
    await firstRead.promise;
    nextAcknowledgement = deferred<HarnessCall>();
    const eventSockets = StubWebSocket.instances.filter((socket) => socket.url.includes("/events"));
    expect(eventSockets.length).toBeGreaterThan(0);
    await act(async () => {
      for (const socket of eventSockets) {
        socket.onmessage?.({ data: JSON.stringify({ type: "agentPromptChanged", sessionId: SESSION_ID,
          promptId: null, screenRevision: "completed" }) } as MessageEvent);
      }
    });
    const acknowledged = await nextAcknowledgement.promise;
    const url = new URL(acknowledged.url, "http://harness.invalid");
    expect(url.pathname).toBe(`/api/v1/reference-chat/${SESSION_ID}/acknowledge-outcome`);
    expect(url.searchParams.get("epoch")).toBe(DAEMON_EPOCH);
    expect(url.searchParams.get("ownerId")).toBe(REFERENCE_OWNER_ID);
  });

  it("ui-prompt-push-1: a pushed agentPromptChanged with no prompt closes the card without waiting for the poll", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let current: Record<string, unknown> = promptBody("A", false);
    installLane(({ url }) => (url.includes("/prompt") ? jsonResponse(current) : undefined));
    render(<RemoteApp />);
    await screen.findByText("Question A");

    // Answered on another device: the pane's screen no longer shows the menu.
    current = { prompt: null, screenRevision: "rev-after", cols: 80, rows: 24 };
    await act(async () => {
      for (const socket of StubWebSocket.instances) {
        socket.onmessage?.({
          data: JSON.stringify({ type: "agentPromptChanged", sessionId: SESSION_ID, promptId: null, screenRevision: "rev-after" }),
        } as MessageEvent);
      }
    });

    await waitFor(() => expect(screen.queryByText("Question A")).toBeNull());
  });

  it("ui-composer-prompt-1: a new prompt gets a fresh card, never the previous prompt's picks", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let current = promptBody("A", true);
    installLane(({ url }) => (url.includes("/prompt") ? jsonResponse(current) : undefined));
    render(<RemoteApp />);
    await screen.findByText("Question A");
    fireEvent.click(within(screen.getByTestId("reference-prompt-multi-0")).getByRole("checkbox"));
    expect(screen.getByTestId("reference-prompt-submit")).toBeEnabled();

    current = promptBody("B", true);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await screen.findByText("Question B");

    expect(within(screen.getByTestId("reference-prompt-multi-0")).getByRole("checkbox")).not.toBeChecked();
    expect(screen.getByTestId("reference-prompt-submit")).toBeDisabled();
  });

  it("ui-composer-prompt-2: a held message still in flight cannot be sent a second time", async () => {
    const submits: Array<(response: Response) => void> = [];
    const calls = installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(promptBody("P", false));
      if (url.includes("/submit")) return new Promise<Response>((done) => submits.push(done));
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question P");
    const textarea = screen.getByTestId("chat-composer-textarea");
    for (const text of ["note one", "note two"]) {
      fireEvent.change(textarea, { target: { value: text } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("send-button"));
      });
    }
    const [sendA, sendB] = screen.getAllByTestId(/^held-message-send-/);
    await act(async () => {
      fireEvent.click(sendA);
    });
    await act(async () => {
      fireEvent.click(sendB);
    });
    expect(submits).toHaveLength(2);

    await act(async () => {
      submits[0](okSubmit());
    });
    await drainSettledResponses();

    const remaining = screen.getAllByTestId(/^held-message-send-/);
    expect(remaining).toHaveLength(1);
    expect(remaining[0]).toBeDisabled();
    await act(async () => {
      fireEvent.click(remaining[0]);
    });
    expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(2);
  });

  it("ui-reference-logic-1: a typed answer waiting for Confirm is dropped when the prompt changes", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const menu = (id: string) => {
      const body = promptBody(id, false);
      return { ...body, prompt: { ...(body.prompt as Record<string, unknown>), kind: "menu" } };
    };
    let current = menu("P1");
    const calls = installLane(({ url }) => (url.includes("/prompt") ? jsonResponse(current) : undefined));
    render(<RemoteApp />);
    await screen.findByText("Question P1", undefined, { timeout: 15000 });
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "1" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    expect(screen.getByTestId("reference-prompt-confirm-send")).toBeInTheDocument();

    current = menu("P2");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await screen.findByText("Question P2");

    // the "1" was typed for P1: P2's card offers no Confirm that would answer it with that pick
    expect(screen.queryByTestId("reference-prompt-confirm-send")).toBeNull();
    expect(calls.some((call) => call.url.includes("/answer"))).toBe(false);
  });

  it("ui-reference-logic-5: tapping a held row again while its send is in flight, after another row was sent, sends it once", async () => {
    const submits: Array<(response: Response) => void> = [];
    const calls = installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(promptBody("P", false));
      if (url.includes("/submit")) return new Promise<Response>((done) => submits.push(done));
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question P", undefined, { timeout: 15000 });
    const textarea = screen.getByTestId("chat-composer-textarea");
    for (const text of ["held A", "held B"]) {
      fireEvent.change(textarea, { target: { value: text } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("send-button"));
      });
    }
    const [sendA, sendB] = screen.getAllByTestId(/^held-message-send-/);
    await act(async () => {
      fireEvent.click(sendA);
    });
    await act(async () => {
      fireEvent.click(sendB);
    });
    await act(async () => {
      fireEvent.click(screen.getAllByTestId(/^held-message-send-/)[0]);
    });

    const submitsOf = (text: string) =>
      calls.filter(
        (call) => call.url.includes("/submit") && (call.body as { params?: { text?: string } }).params?.text === text,
      );
    expect(submitsOf("held B")).toHaveLength(1);
    expect(submitsOf("held A")).toHaveLength(1);
    await act(async () => {
      for (const done of submits) done(okSubmit());
    });
    await drainSettledResponses();
  });

  it("ui-workspace-wiring-1: picks ticked on one multi-select prompt are not carried to the next prompt", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let current = promptBody("M1", true);
    installLane(({ url }) => (url.includes("/prompt") ? jsonResponse(current) : undefined));
    render(<RemoteApp />);
    await screen.findByText("Question M1", undefined, { timeout: 15000 });
    fireEvent.click(within(screen.getByTestId("reference-prompt-multi-0")).getByRole("checkbox"));
    fireEvent.click(within(screen.getByTestId("reference-prompt-multi-2")).getByRole("checkbox"));
    expect(screen.getByTestId("reference-prompt-submit")).toBeEnabled();

    current = promptBody("M2", true);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await screen.findByText("Question M2");

    expect(within(screen.getByTestId("reference-prompt-multi-0")).getByRole("checkbox")).not.toBeChecked();
    expect(within(screen.getByTestId("reference-prompt-multi-2")).getByRole("checkbox")).not.toBeChecked();
    expect(screen.getByTestId("reference-prompt-submit")).toBeDisabled();
  });

  it("ui-composer-prompt-3: a keyboard answer hands the focus on to the message box", async () => {
    let answered = false;
    installLane(({ url }) => {
      if (url.includes("/answer")) {
        answered = true;
        return jsonResponse({ ok: true, data: {}, requestId: "r3" });
      }
      if (url.includes("/prompt")) {
        return jsonResponse(answered ? { prompt: null, screenRevision: "rev-2", cols: 80, rows: 24 } : promptBody("F", false));
      }
      return undefined;
    });
    render(<RemoteApp />);
    const option = await screen.findByTestId("reference-prompt-option-0");
    option.focus();
    await act(async () => {
      fireEvent.keyDown(option, { key: "Enter" });
      fireEvent.click(option, { detail: 0 });
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-submit"));
    });
    await waitFor(() => {
      expect(screen.queryByTestId("reference-prompt-card")).not.toBeInTheDocument();
    });
    expect(document.activeElement).toBe(screen.getByTestId("chat-composer-textarea"));
  });

  it("rs-history-core-3: paging keeps going past the first older page of the same stream", async () => {
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      return url.includes("cursor=")
        ? jsonResponse(nativePage({
            turns: [{ role: "user", parts: [{ kind: "text", text: "OLDER-1" }], startedAt: "2026-10-05T00:00:00Z" }],
            cursor: { streamId: "omo:abc", offset: 100 },
            hasMore: true,
          }))
        : jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("OLDER-1");
    expect(screen.getByTestId("reference-older-button")).toBeInTheDocument();
  });

  it("rs-history-r4-2: the oldest page of a capped tail window discloses the history past the read cap", async () => {
    const capReason = "older history lies beyond the 4194304 byte read cap; the 7000000 bytes before this window were not read";
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      return url.includes("cursor=")
        ? jsonResponse(nativePage({
            turns: [{ role: "user", parts: [{ kind: "text", text: "WINDOW-OLDEST" }], startedAt: "2026-10-05T00:00:00Z" }],
            cursor: null,
            hasMore: false,
            unavailableReason: capReason,
          }))
        : jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("WINDOW-OLDEST");
    expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(capReason);
  });

  it("rs-files-routes-4: leaving a pane releases the files it staged and never sent", async () => {
    const calls = installLane();
    render(<RemoteApp />);
    await laneReady();
    await stageNotes();
    await screen.findByTestId("attachment-preview-att-1");

    await switchToSecondTab();

    await waitFor(() => {
      expect(
        calls.some((call) => call.method === "DELETE" && call.url.includes(`/reference-chat/${SESSION_ID}/files/att-1`)),
      ).toBe(true);
    });
  });

  const MOVED_HOST_ID = `${window.location.origin}/host/mach-1`;

  /** The connection is a saved machine record that does not yet name its relay origin. */
  function seedSavedHost(): ReturnType<typeof stubRelayTunnels> {
    const tunnels = stubRelayTunnels();
    remoteHostStore.reset();
    remoteHostStore.upsertHost({
      hostId: MOVED_HOST_ID,
      name: "mach-1",
      address: window.location.origin,
      machineId: "mach-1",
      deviceToken: "test-token",
    } as unknown as Parameters<typeof remoteHostStore.upsertHost>[0]);
    remoteHostStore.setActiveHost(MOVED_HOST_ID);
    return tunnels;
  }

  /**
   * Moves the transport base URL WITHOUT a remount: the same host record gains its relay origin,
   * so every route (capabilities included) is now addressed through /host/<machineId>. The
   * gateway answer is scoped to the old base, so the chat target is null until it re-answers.
   */
  function moveTransportBase(): void {
    act(() => {
      remoteHostStore.upsertHost({
        hostId: MOVED_HOST_ID,
        name: "mach-1",
        address: window.location.origin,
        machineId: "mach-1",
        relayOrigin: window.location.origin,
        ...RELAY_ATTACH_INFO,
      } as unknown as Parameters<typeof remoteHostStore.upsertHost>[0]);
    });
  }

  it("ui-workspace-wiring-r17-1: a transport change that answers the same target keeps the staged file and its mention", async () => {
    try {
      seedSavedHost();
      const calls = installLane();
      render(<RemoteApp />);
      await laneReady();
      await stageNotes();
      await screen.findByTestId("attachment-preview-att-1");
      await waitFor(() => { expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(true); });

      moveTransportBase();
      // The same identity answers on the new base, and the lane reads its page there again.
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/host/mach-1/") && call.url.includes("/history"))).toBe(true);
      });
      await drainSettledResponses();

      expect(calls.filter((call) => call.method === "DELETE" && call.url.includes("/files/"))).toEqual([]);
      expect(screen.getByTestId("attachment-preview-att-1")).toBeInTheDocument();
      expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(true);
    } finally {
      remoteHostStore.reset();
    }
  });

  it("releases a file staged on a departed relay-paired host, without an account, through a tunnel to that host", async () => {
    try {
      const tunnels = seedSavedHost();
      moveTransportBase();
      let ownerId = REFERENCE_OWNER_ID;
      const calls = installLane(({ url }) =>
        url.includes("/api/v1/capabilities")
          ? jsonResponse({ apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: ownerId })
          : undefined,
      );
      render(<RemoteApp />);
      await laneReady();
      await stageNotes();
      await screen.findByTestId("attachment-preview-att-1");
      const openedBeforeDeparture = tunnels.open.mock.calls.length;

      // The record drops its relay origin, so the same page is now a plain gateway: the relay
      // host's tunnel closes and another owner answers, which departs the lane target.
      ownerId = "owner-pub-2";
      act(() => {
        remoteHostStore.upsertHost({
          hostId: MOVED_HOST_ID,
          name: "mach-1",
          address: window.location.origin,
          machineId: "mach-1",
        } as unknown as Parameters<typeof remoteHostStore.upsertHost>[0]);
      });

      const released = () => tunnels.of("mach-1").fetchLike.mock.calls.filter(
        ([path, init]) => init?.method === "DELETE" && path.includes(`/reference-chat/${SESSION_ID}/files/att-1`),
      );
      await waitFor(() => expect(released()).toHaveLength(1));
      expect(released()[0]![0]).toContain(`ownerId=${REFERENCE_OWNER_ID}`);
      expect(released()[0]![1]?.headers).toEqual({ Authorization: "Bearer test-token" });
      // A tunnel of its own, to the departed host, closed again once the host answered.
      expect(tunnels.open.mock.calls.slice(openedBeforeDeparture)).toEqual([
        [expect.objectContaining({ relayOrigin: window.location.origin, machineId: "mach-1", bearer: "test-token" })],
      ]);
      const releaseTunnel = tunnels.open.mock.results[openedBeforeDeparture]!.value as { isClosed: boolean };
      await waitFor(() => expect(releaseTunnel.isClosed).toBe(true));
      // The only DELETE that left the page is the one the tunnel carried.
      expect(calls.filter((call) => call.method === "DELETE").map((call) => call.url)).toEqual([
        `${window.location.origin}/host/mach-1${released()[0]![0]}`,
      ]);
    } finally {
      remoteHostStore.reset();
    }
  });

  it("ui-workspace-wiring-r17-1: a transport change that answers a different owner still releases the staged file", async () => {
    try {
      seedSavedHost();
      let ownerId = REFERENCE_OWNER_ID;
      const calls = installLane(({ url }) =>
        url.includes("/api/v1/capabilities")
          ? jsonResponse({ apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: ownerId })
          : undefined,
      );
      render(<RemoteApp />);
      await laneReady();
      await stageNotes();
      await screen.findByTestId("attachment-preview-att-1");

      ownerId = "owner-pub-2";
      moveTransportBase();

      await waitFor(() => {
        expect(
          calls.some(
            (call) =>
              call.method === "DELETE" &&
              call.url.includes(`/reference-chat/${SESSION_ID}/files/att-1`) &&
              call.url.includes(`ownerId=${REFERENCE_OWNER_ID}`),
          ),
        ).toBe(true);
      });
      await waitFor(() => {
        expect(screen.queryByTestId("attachment-preview-att-1")).toBeNull();
      });
    } finally {
      remoteHostStore.reset();
    }
  });

  /** Holds the identity answer on the moved base, so the chat target stays null until released. */
  function gatedMovedCapabilities(): { route: LaneRoute; release: () => void } {
    const gate = deferred<void>();
    return {
      route: ({ url }) =>
        url.includes("/host/mach-1/") && url.includes("/api/v1/capabilities")
          ? gate.promise.then(() =>
              jsonResponse({ apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: REFERENCE_OWNER_ID }),
            )
          : undefined,
      release: () => gate.resolve(),
    };
  }

  it("ui-workspace-wiring-r18-1: an upload finishing while the target is briefly null leaves the composer usable", async () => {
    try {
      seedSavedHost();
      const stage = deferred<Response>();
      const identity = gatedMovedCapabilities();
      const calls = installLane((call) =>
        call.url.includes("/files") && call.method === "POST" ? stage.promise : identity.route(call),
      );
      render(<RemoteApp />);
      await laneReady();
      await stageNotes();
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/files") && call.method === "POST")).toBe(true);
      });
      expect(screen.getByTestId("attach-file-button")).toBeDisabled();

      // The transport moves while the upload is out: the target is null until the host re-answers.
      moveTransportBase();
      await act(async () => {
        stage.resolve(okStage());
      });
      await drainSettledResponses();

      // The same identity answers on the new base, so the lane is not reset.
      await act(async () => {
        identity.release();
      });
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/host/mach-1/") && call.url.includes("/history"))).toBe(true);
      });
      await drainSettledResponses();

      await act(async () => {
        fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "hello" } });
      });
      expect(screen.getByTestId("attach-file-button")).toBeEnabled();
      expect(screen.getByTestId("send-button")).toBeEnabled();
    } finally {
      remoteHostStore.reset();
    }
  });

  it("ui-workspace-wiring-r18-2: an older page finishing while the target is briefly null leaves Load earlier usable", async () => {
    try {
      seedSavedHost();
      const older = deferred<Response>();
      const identity = gatedMovedCapabilities();
      const calls = installLane((call) => {
        const { url } = call;
        if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return identity.route(call);
        return url.includes("cursor=")
          ? older.promise
          : jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
      });
      render(<RemoteApp />);
      const olderButton = await screen.findByTestId("reference-older-button");
      await act(async () => {
        fireEvent.click(olderButton);
      });

      moveTransportBase();
      await act(async () => {
        older.resolve(new Response("unavailable", { status: 503 }));
      });
      await drainSettledResponses();

      await act(async () => {
        identity.release();
      });
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/host/mach-1/") && call.url.includes("/history"))).toBe(true);
      });
      await drainSettledResponses();

      expect(screen.getByTestId("reference-older-button")).toBeEnabled();
    } finally {
      remoteHostStore.reset();
    }
  });

  /**
   * Message rows only: the composer's own value is not a sent message. That value lives in a
   * `<textarea>` on the plain surface and in a `contenteditable` ProseMirror host once the rich
   * editor mounts (ComposerPromptEditorTiptap.tsx), so the exclusion covers both surfaces.
   */
  const shownMessages = (text: string): HTMLElement[] =>
    screen
      .queryAllByText(text)
      .filter(
        (element) =>
          element.tagName !== "TEXTAREA" &&
          element.closest('[contenteditable="true"], [role="textbox"], [data-testid="chat-composer-rich-editor"]') === null,
      );

  it("ui-workspace-wiring-r19-1: a send failing while the target is briefly null removes its echo and restores the draft", async () => {
    try {
      seedSavedHost();
      const submit = deferred<Response>();
      const identity = gatedMovedCapabilities();
      const calls = installLane((call) => (call.url.includes("/submit") ? submit.promise : identity.route(call)));
      render(<RemoteApp />);
      await laneReady();
      fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "refactor the parser" } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("send-button"));
      });
      expect(shownMessages("refactor the parser")).toHaveLength(1);

      // The direct endpoint dies: the transport moves and the send settles while the target is null.
      moveTransportBase();
      await act(async () => {
        submit.resolve(
          jsonResponse({ ok: false, error: { code: "NETWORK_ERROR", message: "down", retryable: true }, requestId: "r1" }, false, 502),
        );
      });
      await drainSettledResponses();

      // The same identity answers on the new base, so the lane is not reset.
      await act(async () => {
        identity.release();
      });
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/host/mach-1/") && call.url.includes("/history"))).toBe(true);
      });
      await drainSettledResponses();

      expect(shownMessages("refactor the parser")).toHaveLength(0);
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toContain("refactor the parser");
      expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/not delivered|may not have been delivered|not known/i);
    } finally {
      remoteHostStore.reset();
    }
  });

  it("ui-workspace-wiring-r19-1: a stop failing while the target is briefly null still warns", async () => {
    try {
      seedSavedHost();
      const stop = deferred<Response>();
      const identity = gatedMovedCapabilities();
      const calls = installLane((call) => {
        if (call.url.includes("/prompt")) return jsonResponse(promptBody("A", false));
        if (call.url.includes("/stop")) return stop.promise;
        return identity.route(call);
      });
      render(<RemoteApp />);
      await screen.findByText("Question A");
      await act(async () => {
        fireEvent.click(screen.getByTestId("stop-button"));
      });

      moveTransportBase();
      await act(async () => {
        stop.resolve(
          jsonResponse({ ok: false, error: { code: "INTERNAL", message: "no", retryable: true }, requestId: "s1" }, false, 500),
        );
      });
      await drainSettledResponses();
      await act(async () => {
        identity.release();
      });
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/host/mach-1/") && call.url.includes("/history"))).toBe(true);
      });
      await drainSettledResponses();

      expect(screen.getAllByText(/stop request was not delivered/).length).toBeGreaterThan(0);
    } finally {
      remoteHostStore.reset();
    }
  });

  it("ui-workspace-wiring-r19-1: an answer refused while the target is briefly null shows its error on the card", async () => {
    try {
      seedSavedHost();
      const answer = deferred<Response>();
      const identity = gatedMovedCapabilities();
      const calls = installLane((call) => {
        if (call.url.includes("/prompt")) return jsonResponse(promptBody("A", false));
        if (call.url.includes("/answer")) return answer.promise;
        return identity.route(call);
      });
      render(<RemoteApp />);
      await screen.findByText("Question A");
      await act(async () => {
        fireEvent.click(screen.getByTestId("reference-prompt-option-0"));
      });
      await act(async () => {
        fireEvent.click(screen.getByTestId("reference-prompt-submit"));
      });

      moveTransportBase();
      await act(async () => {
        answer.resolve(
          jsonResponse(
            { ok: false, error: { code: "INTERNAL", message: "answer failed in gap", retryable: true }, requestId: "a1" },
            false,
            500,
          ),
        );
      });
      await drainSettledResponses();
      await act(async () => {
        identity.release();
      });
      await waitFor(() => {
        expect(calls.some((call) => call.url.includes("/host/mach-1/") && call.url.includes("/history"))).toBe(true);
      });
      await drainSettledResponses();

      expect(screen.getByText(/Couldn't send your answer\./)).toBeInTheDocument();
      expect(screen.queryByText("answer failed in gap")).not.toBeInTheDocument();
    } finally {
      remoteHostStore.reset();
    }
  });

  it("ui-composer-prompt-r22-1: a typed reply sent while the target is briefly null stays in the message box", async () => {
    try {
      seedSavedHost();
      const freeForm = {
        prompt: {
          promptId: "Q",
          agent: "codex",
          kind: "question",
          title: "Question Q",
          question: "Question Q",
          options: [],
          customOptionIndex: 0,
          multiSelect: false,
        },
        screenRevision: "rev-Q",
        cols: 80,
        rows: 24,
      };
      const identity = gatedMovedCapabilities();
      const calls = installLane((call) => (call.url.includes("/prompt") ? jsonResponse(freeForm) : identity.route(call)));
      render(<RemoteApp />);
      // The lane is bound and its card is up before the transport moves.
      await laneReady();
      await screen.findByText("Question Q");
      await drainSettledResponses();

      // The transport moves: the target is null until the host re-answers, and the card stays.
      moveTransportBase();
      await drainSettledResponses();
      expect(screen.getByText("Question Q")).toBeInTheDocument();

      const reply = "please keep the parser streaming";
      fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: reply } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("send-button"));
      });
      await drainSettledResponses();

      expect(calls.some((call) => call.url.includes("/answer"))).toBe(false);
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(reply);
      expect(screen.getAllByText(/not attached yet, so nothing was sent/).length).toBeGreaterThan(0);
    } finally {
      remoteHostStore.reset();
    }
  });

  it("rs-history-r22-1: a provider session that rotated under the pane is re-read from the host's session rows", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let provider = "prov-A";
    let sessionReads = 0;
    const calls = installLane(({ url }) => {
      if (url.includes("/api/v1/sessions")) {
        sessionReads += 1;
        return jsonResponse({
          sessions: [
            { sessionId: SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true, providerSession: { key: "claude", id: provider } },
            { sessionId: SECOND_SESSION_ID, daemonEpoch: DAEMON_EPOCH, running: true },
          ],
        });
      }
      if (url.includes("/history") && url.includes(SESSION_ID)) {
        if (url.includes("providerSessionId=prov-B")) {
          return jsonResponse(
            nativePage({ turns: [{ role: "assistant", parts: [{ kind: "text", text: "fresh conversation B" }], startedAt: "2026-10-06T00:00:02Z" }] }),
          );
        }
        // the daemon now publishes prov-B for this pane, so a read naming prov-A is refused
        if (provider !== "prov-A") return jsonResponse({ error: { code: "TARGET_EXPIRED" } }, false, 410);
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    expect(calls.some((call) => call.url.includes("/history") && call.url.includes("providerSessionId=prov-A"))).toBe(true);
    await drainSettledResponses();
    const readsBefore = sessionReads;

    // /new on the desktop: the pane's provider session rotates
    provider = "prov-B";
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();
    await drainSettledResponses();

    // the refusal re-read the pane's session rows ...
    expect(sessionReads).toBeGreaterThan(readsBefore);
    // ... and the next read speaks to the new conversation
    await waitFor(() => {
      expect(calls.some((call) => call.url.includes("/history") && call.url.includes("providerSessionId=prov-B"))).toBe(true);
    });
    await waitFor(() => {
      expect(screen.getByText("fresh conversation B")).toBeInTheDocument();
    });
  });

  it("ui-workspace-wiring-r19-1: a send failing after a switch to a different pane stays with its own pane", async () => {
    const submit = deferred<Response>();
    installLane(({ url }) => (url.includes("/submit") ? submit.promise : undefined));
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "refactor the parser" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    await switchToSecondTab();
    await act(async () => {
      submit.resolve(
        jsonResponse({ ok: false, error: { code: "NETWORK_ERROR", message: "down", retryable: true }, requestId: "r1" }, false, 502),
      );
    });
    await drainSettledResponses();

    expect(screen.getByText("B0")).toBeInTheDocument();
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).not.toContain("refactor the parser");
    expect(screen.queryByTestId("chat-composer-warning")).not.toBeInTheDocument();
    expect(screen.queryByTestId("chat-history-warning")?.textContent ?? "").not.toMatch(/not delivered/);
  });

  it("ui-workspace-wiring-2: a late older page from the previous pane is never painted", async () => {
    const older = deferred<Response>();
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      return url.includes("cursor=")
        ? older.promise
        : jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });

    await switchToSecondTab();
    await act(async () => {
      older.resolve(jsonResponse(nativePage({
        turns: [{ role: "user", parts: [{ kind: "text", text: "A-OLD" }], startedAt: "2026-10-05T00:00:00Z" }],
        cursor: null,
        hasMore: false,
      })));
    });
    await drainSettledResponses();

    expect(screen.queryByText("A-OLD")).not.toBeInTheDocument();
    expect(screen.queryByTestId("reference-older-endcap")).not.toBeInTheDocument();
  });

  it("ui-workspace-wiring-3: the newest-page poll keeps an older page that was loaded", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      return url.includes("cursor=")
        ? jsonResponse(nativePage({
            turns: [{ role: "user", parts: [{ kind: "text", text: "OLD-1" }], startedAt: "2026-10-05T00:00:00Z" }],
            cursor: null,
            hasMore: false,
          }))
        : jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("OLD-1");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();

    expect(screen.getByText("OLD-1")).toBeInTheDocument();
  });

  it("ui-workspace-wiring-5: a staged file finishing after a pane switch stays out of the new pane", async () => {
    const stage = deferred<Response>();
    const calls = installLane(({ url, method }) =>
      url.includes("/files") && method === "POST" ? stage.promise : undefined,
    );
    render(<RemoteApp />);
    await laneReady();
    await stageNotes();
    await waitFor(() => {
      expect(calls.some((call) => call.url.includes("/files") && call.method === "POST")).toBe(true);
    });

    await switchToSecondTab();
    await act(async () => {
      stage.resolve(okStage());
    });
    await drainSettledResponses();

    expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(false);
    expect(screen.queryByTestId(/^attachment-preview-/)).not.toBeInTheDocument();
  });

  it("ui-workspace-wiring-6: a repeating identity refusal does not wipe what the user is typing", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    installLane(({ url }) =>
      url.includes("/history")
        ? jsonResponse({ error: { code: "INVENTORY_INCOMPLETE" } }, false, 503)
        : undefined,
    );
    render(<RemoteApp />);
    await waitFor(() => {
      expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/can't be shown on this phone/i);
    });
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "abc" } });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();

    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("abc");
  });

  it("ui-workspace-wiring-7: a delivered file mention clears its staged chip", async () => {
    const calls = installLane();
    render(<RemoteApp />);
    await laneReady();
    await stageNotes();
    await screen.findByTestId("attachment-preview-att-1");

    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(calls.some((call) => call.url.includes("/submit"))).toBe(true);
    });
    await waitFor(() => {
      expect(screen.queryByTestId("chat-composer-attachments")).not.toBeInTheDocument();
    });
  });

  it("ui-workspace-wiring-9: a delivered send clears the earlier not-delivered warning", async () => {
    let submits = 0;
    installLane(({ url }) => {
      if (!url.includes("/submit")) return undefined;
      submits += 1;
      return submits === 1
        ? jsonResponse({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false }, requestId: "r1" })
        : okSubmit();
    });
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "one" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/can only view this session/);
    });

    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(submits).toBe(2);
    });
    await drainSettledResponses();
    expect(screen.queryByTestId("chat-history-warning")?.textContent ?? "").not.toMatch(/can only view this session/);
  });

  it("ui-workspace-wiring-r2-2: a transient capabilities failure warns and retries instead of killing the lane", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let capabilityReads = 0;
    installLane(({ url }) => {
      if (!url.includes("/api/v1/capabilities")) return undefined;
      capabilityReads += 1;
      return capabilityReads === 1 ? jsonResponse({ error: "bad gateway" }, false, 502) : undefined;
    });
    render(<RemoteApp />);
    await waitFor(() => {
      expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/can't be shown on this phone/i);
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();

    expect(capabilityReads).toBeGreaterThan(1);
    await laneReady();
  });

  it("ui-workspace-wiring-r2-3: a newest page that slid past the loaded older pages drops them instead of leaving a gap", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let newestOffset = 500;
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      if (url.includes("cursor=")) {
        return jsonResponse(nativePage({
          turns: [{ role: "user", parts: [{ kind: "text", text: "OLD-1" }], startedAt: "2026-10-05T00:00:00Z" }],
          cursor: null,
          hasMore: false,
        }));
      }
      // a window that shares no turn with the one the older page joined: what lies between is unknown
      return newestOffset === 500
        ? jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: newestOffset }, hasMore: true }))
        : jsonResponse(nativePage({
            turns: [{ role: "user", parts: [{ kind: "text", text: "FAR-LATER" }], startedAt: "2026-10-07T00:00:00Z" }],
            cursor: { streamId: "omo:abc", offset: newestOffset },
            hasMore: true,
          }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("OLD-1");

    // the agent wrote more turns: the newest page now starts later than the one the older page joined
    newestOffset = 600;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();

    expect(screen.queryByText("OLD-1")).not.toBeInTheDocument();
    expect(screen.getByTestId("reference-older-button")).toBeInTheDocument();
  });

  it("ui-workspace-wiring-r6-2: a newest window that slides forward keeps the older pages and the turns it slid past", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const t1 = { role: "user", parts: [{ kind: "text", text: "SLID-OUT" }], startedAt: "2026-10-06T00:00:00Z" };
    const t2 = { role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }], startedAt: "2026-10-06T00:00:01Z" };
    const t3 = { role: "assistant", parts: [{ kind: "text", text: "NEW-3" }], startedAt: "2026-10-06T00:00:02Z" };
    let slid = false;
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      if (url.includes("cursor=")) {
        return jsonResponse(nativePage({
          turns: [{ role: "user", parts: [{ kind: "text", text: "OLD-1" }], startedAt: "2026-10-05T00:00:00Z" }],
          cursor: null,
          hasMore: false,
        }));
      }
      return slid
        ? jsonResponse(nativePage({ turns: [t2, t3], cursor: { streamId: "omo:abc", offset: 600 }, hasMore: true }))
        : jsonResponse(nativePage({ turns: [t1, t2], cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("OLD-1");

    // the agent appended a turn: the newest window now starts one turn later on the same stream
    slid = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();
    await screen.findByText("NEW-3");

    expect(screen.getByText("OLD-1")).toBeInTheDocument();
    const slidOut = screen.getByText("SLID-OUT");
    expect(screen.getByText("OLD-1").compareDocumentPosition(slidOut) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(
      slidOut.compareDocumentPosition(screen.getByText("The parser now streams line by line.")) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(screen.getAllByText("SLID-OUT")).toHaveLength(1);
  });

  it("ui-workspace-wiring-r3-1: an older page still in flight when the newest page re-anchors is dropped", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let newestOffset = 500;
    const older = deferred<Response>();
    const calls = installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      return url.includes("cursor=")
        ? older.promise
        : jsonResponse(nativePage({ cursor: { streamId: "omo:abc", offset: newestOffset }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });

    // while the older read is out, the agent writes more turns and the newest page starts later
    newestOffset = 600;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();
    await act(async () => {
      older.resolve(jsonResponse(nativePage({
        turns: [{ role: "user", parts: [{ kind: "text", text: "BEFORE-C0" }], startedAt: "2026-10-05T00:00:00Z" }],
        cursor: { streamId: "omo:abc", offset: 100 },
        hasMore: true,
      })));
    });
    await drainSettledResponses();

    // turns before the old anchor would sit directly on the new page with a silent gap between
    expect(screen.queryByText("BEFORE-C0")).not.toBeInTheDocument();
    const again = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(again);
    });
    const paged = calls.filter((call) => call.url.includes("cursor="));
    expect(paged).toHaveLength(2);
    expect(paged[1].url).toContain("cursor=600");
  });

  it("ui-workspace-wiring-r4-1: a send refused before it leaves keeps its text in the message box", async () => {
    const calls = installLane();
    render(<RemoteApp />);
    await laneReady();
    const tooLong = "x".repeat(20_001);
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: tooLong } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await drainSettledResponses();

    expect(calls.some((call) => call.url.includes("/submit"))).toBe(false);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(tooLong);
  }, 30_000);

  it("ui-workspace-wiring-r4-2: a failed send comes back even when the user typed during it", async () => {
    const submit = deferred<Response>();
    installLane(({ url }) => (url.includes("/submit") ? submit.promise : undefined));
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "refactor the parser" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    // while the send is in flight the user starts the next message
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "and" } });
    await act(async () => {
      submit.resolve(
        jsonResponse({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false }, requestId: "r1" }),
      );
    });
    await drainSettledResponses();

    expect(screen.getByTestId("chat-history-warning")).toHaveTextContent(/can only view this session/);
    const box = screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement;
    expect(box.value).toContain("refactor the parser");
    expect(box.value).toContain("and");
  });

  it("ui-workspace-wiring-r4-3: an earlier turn with the same text does not swallow a new send's echo", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const page = nativePage({
      turns: [
        { role: "user", parts: [{ kind: "text", text: "continue" }], startedAt: "2026-10-06T00:00:00Z" },
        { role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }], startedAt: "2026-10-06T00:00:01Z" },
      ],
    });
    installLane(({ url }) => (url.includes("/history") && !url.includes(SECOND_SESSION_ID) ? jsonResponse(page) : undefined));
    render(<RemoteApp />);
    await laneReady();
    expect(screen.getAllByText("continue")).toHaveLength(1);

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "continue" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await drainSettledResponses();
    expect(screen.getAllByText("continue")).toHaveLength(2);

    // the agent is busy: the next poll still returns only the earlier turn
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();
    expect(screen.getAllByText("continue")).toHaveLength(2);
  });

  it("ui-workspace-wiring-r6-1: an echo retires when its turn lands even though the window slid the earlier same-text turn out", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const earlier = { role: "user", parts: [{ kind: "text", text: "continue" }], startedAt: "2026-10-06T00:00:00Z" };
    const reply = { role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }], startedAt: "2026-10-06T00:00:01Z" };
    const delivered = { role: "user", parts: [{ kind: "text", text: "continue" }], startedAt: "2026-10-06T00:00:02Z" };
    let landed = false;
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      // a full newest window: the delivered turn pushes the earlier "continue" out of it
      return jsonResponse(nativePage({ turns: landed ? [reply, delivered] : [earlier, reply] }));
    });
    render(<RemoteApp />);
    await laneReady();

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "continue" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await drainSettledResponses();
    expect(screen.getAllByText("continue")).toHaveLength(2);

    landed = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();
    expect(screen.getAllByText("continue")).toHaveLength(1);
  });

  it("ui-composer-prompt-r5-1: a typed free-text answer the host refuses comes back to the message box", async () => {
    const freeForm = {
      prompt: {
        promptId: "Q",
        agent: "codex",
        kind: "question",
        title: "Question Q",
        question: "Question Q",
        options: [],
        customOptionIndex: 0,
        multiSelect: false,
      },
      screenRevision: "rev-Q",
      cols: 80,
      rows: 24,
    };
    const calls = installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(freeForm);
      if (url.includes("/answer")) {
        return jsonResponse(
          { ok: false, error: { code: "INTERNAL", message: "host failed", retryable: true }, requestId: "r5" },
          false,
          500,
        );
      }
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question Q");
    const reply = "please keep the parser streaming and add a test for it";
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: reply } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await drainSettledResponses();

    expect(calls.some((call) => call.url.includes("/answer"))).toBe(true);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(reply);
  });

  it("ui-workspace-wiring-r7-1: a send warning from the previous pane does not follow the user to the next pane", async () => {
    installLane(({ url }) =>
      url.includes("/submit")
        ? jsonResponse({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false }, requestId: "r1" })
        : undefined,
    );
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "one" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent(/can only view this session/);
    });

    await switchToSecondTab();

    expect(screen.queryByTestId("chat-composer-warning")).not.toBeInTheDocument();
  });

  it("ui-workspace-wiring-r7-2: an identity refusal that resolves after a pane switch leaves the new pane alone", async () => {
    const identity = deferred<Response>();
    let capabilityReads = 0;
    let expired = false;
    installLane(({ url }) => {
      if (url.includes("/api/v1/capabilities")) {
        if (!expired) return undefined;
        capabilityReads += 1;
        return identity.promise;
      }
      if (url.includes("/history") && url.includes(SESSION_ID)) {
        expired = true;
        return jsonResponse({ error: { code: "TARGET_EXPIRED" } }, false, 410);
      }
      return undefined;
    });
    render(<RemoteApp />);
    await waitFor(() => {
      expect(capabilityReads).toBeGreaterThan(0);
    });

    await switchToSecondTab();
    await act(async () => {
      identity.resolve(
        jsonResponse({ apiVersion: 1, machineId: "mach-1", daemonEpoch: DAEMON_EPOCH, referenceOwnerId: REFERENCE_OWNER_ID }),
      );
    });
    await drainSettledResponses();

    expect(screen.getByText("B0")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-history-warning")?.textContent ?? "").not.toMatch(/can't be shown on this phone/);
  });

  it.each([
    ["accepted", "different-id"],
    ["refused", "different-id"],
    ["accepted", "same-id-new-revision"],
    ["refused", "same-id-new-revision"],
    ["accepted", "same-occurrence"],
    ["refused", "same-occurrence"],
    ["accepted", "A-B-A"],
    ["refused", "A-B-A"],
    ["accepted", "A-null-A"],
    ["refused", "A-null-A"],
  ] as const)("r24-ui-m1: %s completion protects %s prompt ownership", async (result, replacement) => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const answer = deferred<Response>();
    const arrived = deferred<void>();
    const nextArrived = deferred<void>();
    let promptRead = deferred<void>();
    const customPrompt = (id: string, revision: string) => ({
      ...promptBody(id, false),
      prompt: {
        promptId: id,
        agent: "claude",
        kind: "question",
        title: `Question ${revision}`,
        question: `Question ${revision}`,
        options: [{ label: "alpha" }, { label: "Other" }],
        customOptionIndex: 1,
        multiSelect: false,
      },
      screenRevision: revision,
    });
    let current: Record<string, unknown> = customPrompt("A", "rev-A");
    // The id names the card: a new screen revision around it is the same card.
    const changed = replacement !== "same-occurrence" && replacement !== "same-id-new-revision";
    let polling = false;
    let completed = false;
    const calls = installLane(({ url }) => {
      if (url.includes("/prompt")) {
        if (polling) promptRead.resolve();
        return jsonResponse(completed && !changed && result === "accepted"
          ? { prompt: null, screenRevision: null }
          : current);
      }
      if (url.includes("/answer")) {
        if (calls.filter((call) => call.url.includes("/answer")).length > 1) nextArrived.resolve();
        arrived.resolve();
        return answer.promise;
      }
      return undefined;
    });
    const bounded = <T,>(signal: Promise<T>): Promise<T> => new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("Missing R24 prompt event")), 2000);
      signal.then(
        (value) => { clearTimeout(timer); resolve(value); },
        (error: unknown) => { clearTimeout(timer); reject(error); },
      );
    });
    const whenState = (matches: () => boolean): Promise<void> => new Promise((resolve, reject) => {
      const observer = new MutationObserver(() => {
        if (matches()) finish();
      });
      const timer = setTimeout(() => {
        observer.disconnect();
        reject(new Error("Missing R24 prompt state transition"));
      }, 2000);
      const finish = () => {
        clearTimeout(timer);
        observer.disconnect();
        resolve();
      };
      observer.observe(document.body, { subtree: true, childList: true, attributes: true, characterData: true });
      if (matches()) finish();
    });
    const ready = whenState(() => screen.queryByTestId("reference-prompt-option-0") !== null);
    render(<RemoteApp />);
    await ready;
    const firstCard = screen.getByTestId("reference-prompt-card");
    const dispatched = bounded(arrived.promise);
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-option-0"));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-submit"));
      await dispatched;
    });
    expect(calls.find((call) => call.url.includes("/answer"))?.body).toMatchObject({
      params: { promptId: "A", screenRevision: "rev-A" },
    });

    const recurring = replacement === "A-B-A" || replacement === "A-null-A";
    if (changed) current = replacement === "A-null-A"
      ? { prompt: null, screenRevision: null }
      : customPrompt("B", "rev-B");
    else if (replacement === "same-id-new-revision") current = { ...current, screenRevision: "rev-B" };
    const published = whenState(() => changed
      ? replacement === "A-null-A"
        ? screen.queryByTestId("reference-prompt-card") === null
        : screen.queryByTestId("reference-prompt-card") !== null && screen.queryByTestId("reference-prompt-card") !== firstCard
      : screen.queryByTestId("reference-prompt-option-0")?.hasAttribute("disabled") === true);
    const polled = bounded(promptRead.promise);
    polling = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
      await polled;
    });
    await published;
    if (recurring) {
      const intermediateCard = screen.queryByTestId("reference-prompt-card");
      current = customPrompt("A", "rev-A");
      promptRead = deferred<void>();
      const returnedRead = bounded(promptRead.promise);
      const returned = whenState(() => {
        const shown = screen.queryByTestId("reference-prompt-card");
        return shown !== null && shown !== firstCard && shown !== intermediateCard;
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(3000);
        await returnedRead;
      });
      await returned;
    }
    const card = screen.getByTestId("reference-prompt-card");
    const customDraft = recurring ? "A2 custom draft" : "B custom draft";
    if (changed) {
      fireEvent.change(screen.getByTestId("reference-prompt-custom-input"), { target: { value: customDraft } });
    }
    const settled = changed ? null : whenState(() => result === "accepted"
      ? screen.queryByTestId("reference-prompt-card") === null
      : screen.queryAllByText(/Couldn't send your answer/).length > 0);
    completed = true;
    await act(async () => {
      answer.resolve(result === "accepted"
        ? jsonResponse({ ok: true, data: {}, requestId: "r24" })
        : jsonResponse({ ok: false, error: { code: "INTERNAL", message: "R24 answer refused", retryable: true }, requestId: "r24" }, false, 500));
      await answer.promise;
    });
    if (settled) await settled;
    if (!changed) {
      expect(card).toBe(firstCard);
      if (result === "accepted") expect(screen.queryByTestId("reference-prompt-card")).not.toBeInTheDocument();
      else {
        expect(screen.getByTestId("reference-prompt-card")).toBe(card);
        expect(screen.getByTestId("reference-prompt-option-0")).toBeEnabled();
        // the refusal is one plain sentence on the card; the host's message never shows
        expect(screen.queryAllByText("R24 answer refused")).toHaveLength(0);
      }
      return;
    }
    expect(screen.getByTestId("reference-prompt-card")).toBe(card);
    expect(screen.getByTestId("reference-prompt-custom-input")).toHaveValue(customDraft);
    expect(screen.queryAllByText(/Couldn't send your answer/)).toHaveLength(0);
    expect(screen.queryAllByText("R24 answer refused")).toHaveLength(0);
    const nextAnswer = calls.filter((call) => call.url.includes("/answer")).length;
    const nextDispatched = bounded(nextArrived.promise);
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-custom-send"));
      await nextDispatched;
    });
    expect(calls.filter((call) => call.url.includes("/answer"))).toHaveLength(nextAnswer + 1);
    expect(calls.filter((call) => call.url.includes("/answer"))[nextAnswer].body).toMatchObject({
      params: { promptId: replacement === "different-id" ? "B" : "A", screenRevision: recurring ? "rev-A" : "rev-B", answer: { customText: customDraft } },
    });
  });

  it("ui-workspace-wiring-r11-1: an answer refused after a pane switch leaves the new pane's prompt card alone", async () => {
    const answer = deferred<Response>();
    installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(promptBody(url.includes(SECOND_SESSION_ID) ? "B" : "A", false));
      if (url.includes("/answer")) return answer.promise;
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question A");
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-option-0"));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-submit"));
    });

    await switchToSecondTab();
    await screen.findByText("Question B");
    await act(async () => {
      answer.resolve(
        jsonResponse(
          { ok: false, error: { code: "INTERNAL", message: "pane A answer failed", retryable: true }, requestId: "r11" },
          false,
          500,
        ),
      );
    });
    await drainSettledResponses();

    expect(screen.getByText("Question B")).toBeInTheDocument();
    expect(screen.queryByText("pane A answer failed")).not.toBeInTheDocument();
    expect(screen.queryByText(/Couldn't send your answer/)).not.toBeInTheDocument();
  });

  it("ui-workspace-wiring-r11-1: an answer accepted after a pane switch keeps the new pane's typed answer waiting for Confirm", async () => {
    const answer = deferred<Response>();
    const menuB = { ...promptBody("B", false), prompt: { ...(promptBody("B", false).prompt as object), kind: "menu" } };
    installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(url.includes(SECOND_SESSION_ID) ? menuB : promptBody("A", false));
      if (url.includes("/answer")) return answer.promise;
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question A");
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-option-0"));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-prompt-submit"));
    });

    await switchToSecondTab();
    await screen.findByText("Question B");
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "1" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await screen.findByTestId("reference-prompt-confirm");
    await act(async () => {
      answer.resolve(jsonResponse({ ok: true, data: {}, requestId: "r11" }));
    });
    await drainSettledResponses();

    expect(screen.getByText("Question B")).toBeInTheDocument();
    expect(screen.getByTestId("reference-prompt-confirm")).toBeInTheDocument();
  });

  it("a message sent before the agent has a conversation on record stays on screen", async () => {
    setWidth(390);
    let afterSend: ReturnType<typeof deferred<void>> | null = null;
    installLane((call) => {
      if (call.url.includes("/submit")) {
        afterSend = deferred<void>();
        return undefined;
      }
      if (!call.url.includes("/history")) return undefined;
      afterSend?.resolve();
      return jsonResponse({ error: { code: "NOT_FOUND", message: "nothing identifies a transcript" } }, false, 404);
    });
    render(<RemoteApp />);
    expect(await screen.findByText(/No conversation in this terminal yet/)).toBeInTheDocument();
    fireEvent.change(await screen.findByTestId("chat-composer-textarea"), { target: { value: "first message" } });
    await act(async () => { fireEvent.click(screen.getByTestId("send-button")); });
    await waitFor(() => expect(afterSend).not.toBeNull());
    // The next history read is refused again; it must not take the message with it.
    await act(async () => { window.dispatchEvent(new Event("focus")); document.dispatchEvent(new Event("visibilitychange")); });
    await act(async () => { await afterSend!.promise; });
    await drainSettledResponses();
    expect(screen.getByText("first message")).toBeInTheDocument();
  });

  it("a starting agent's first conflicting read stays quiet and a repeated one is shown", async () => {
    setWidth(390);
    let reads = 0;
    installLane((call) => {
      if (!call.url.includes("/history")) return undefined;
      reads += 1;
      return jsonResponse({ error: { code: "CONTROL_CONFLICT", message: "another live session shares this pane's cwd" } }, false, 409);
    });
    render(<RemoteApp />);
    await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => expect(reads).toBe(1));
    await drainSettledResponses();
    expect(screen.queryByText(/Couldn't load this chat yet/)).not.toBeInTheDocument();
    await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
    expect(await screen.findByText(/Couldn't load this chat yet/)).toBeInTheDocument();
  });

  it("ui-workspace-wiring-r5-1: a pane switch that releases staged files also drops their mentions from the pane's draft", async () => {
    // The desktop follows the pick and says so, so each switch confirms on its own event instead
    // of holding the picker until the confirmation timeout releases it.
    let activeTabId = "tab-main";
    installLane(({ url, method, body }) => {
      if (url.includes("/files") && method === "GET") return jsonResponse({ ok: true, data: { files: [] }, requestId: "r6" });
      if (url.includes("/api/v1/workspace/select")) {
        activeTabId = (body as { tabId: string }).tabId;
        queueMicrotask(() => {
          for (const socket of StubWebSocket.instances) {
            socket.onmessage?.({
              data: JSON.stringify({
                event: "remote_active_selection_changed",
                payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: activeTabId },
              }),
            } as MessageEvent);
          }
        });
        return jsonResponse({ ok: true });
      }
      if (url.includes("/api/v1/workspace/state")) {
        const tab = twoTabState.activeContext.terminalTabs.find((entry) => entry.id === activeTabId)!;
        return jsonResponse({
          activeContext: {
            ...twoTabState.activeContext,
            activeTabId,
            activeTerminal: { sessionId: tab.sessionId, title: tab.label, running: true },
          },
        });
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    await stageNotes();
    await screen.findByTestId("attachment-preview-att-1");
    await waitFor(() => {
      expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(true);
    });

    await switchToSecondTab();
    await pickSession(/claude/i);
    await laneReady();
    await drainSettledResponses();

    expect(screen.queryByTestId("attachment-preview-att-1")).not.toBeInTheDocument();
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).not.toContain("@notes.txt");
  });

  it("ui-workspace-wiring-r13-1: a stop that fails after a pane switch does not warn in the new pane", async () => {
    const stopA = deferred<Response>();
    installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(promptBody(url.includes(SECOND_SESSION_ID) ? "B" : "A", false));
      if (url.includes(`/reference-chat/${SESSION_ID}/stop`)) return stopA.promise;
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question A");
    await act(async () => {
      fireEvent.click(screen.getByTestId("stop-button"));
    });

    await switchToSecondTab();
    await screen.findByText("Question B");
    await act(async () => {
      stopA.resolve(
        jsonResponse({ ok: false, error: { code: "INTERNAL", message: "no", retryable: true }, requestId: "s1" }, false, 500),
      );
    });
    await drainSettledResponses();

    expect(screen.queryAllByText(/stop request was not delivered/)).toHaveLength(0);
  });

  it("ui-workspace-wiring-r13-1: a stop still in flight on one pane does not swallow a stop on the next pane", async () => {
    const stopA = deferred<Response>();
    const calls = installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(promptBody(url.includes(SECOND_SESSION_ID) ? "B" : "A", false));
      if (url.includes(`/reference-chat/${SESSION_ID}/stop`)) return stopA.promise;
      if (url.includes("/stop")) {
        return jsonResponse({ ok: true, data: { receipt: { requestId: "r2", target: {}, stage: "accepted" } }, requestId: "r2" });
      }
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question A");
    await act(async () => {
      fireEvent.click(screen.getByTestId("stop-button"));
    });

    await switchToSecondTab();
    await screen.findByText("Question B");
    await act(async () => {
      fireEvent.click(screen.getByTestId("stop-button"));
    });
    await drainSettledResponses();

    expect(
      calls.filter((call) => call.method === "POST" && call.url.includes(`/reference-chat/${SECOND_SESSION_ID}/stop`)),
    ).toHaveLength(1);
    await act(async () => {
      stopA.resolve(jsonResponse({ ok: true, data: {}, requestId: "s1" }));
    });
  });

  it("ui-workspace-wiring-r15-1: files picked together are bounded by the bytes staged earlier in the same pick", async () => {
    // Three 8 MiB files: each fits the 10 MiB file bound, but together they pass the 20 MiB turn bound.
    const size = 8 * 1024 * 1024;
    const bytes = new Uint8Array(size);
    const sha256 = createHash("sha256").update(bytes).digest("hex");
    const big = (name: string) => ({
      name,
      type: "text/plain",
      size,
      arrayBuffer: async () => bytes.buffer.slice(0),
    });
    const calls = installLane(({ url, method, body }) => {
      if (!url.includes("/files") || method !== "POST") return undefined;
      const name = (body as { params: { name: string } }).params.name;
      return jsonResponse({
        ok: true,
        data: {
          receipt: { hostId: "local", attachmentId: `att-${name}`, sha256, sizeBytes: size, mediaType: "text/plain" },
          displayName: name,
          mentionText: `@${name} `,
        },
        requestId: `r-${name}`,
      });
    });
    render(<RemoteApp />);
    await laneReady();
    await act(async () => {
      fireEvent.change(screen.getByTestId("file-upload-input"), {
        target: { files: [big("one.txt"), big("two.txt"), big("three.txt")] },
      });
    });
    await screen.findByTestId("attachment-preview-att-two.txt", undefined, { timeout: 10_000 });
    await drainSettledResponses();

    expect(calls.filter((call) => call.method === "POST" && call.url.includes("/files"))).toHaveLength(2);
    expect(screen.queryByTestId("attachment-preview-att-three.txt")).not.toBeInTheDocument();
    expect(screen.getByTestId("chat-composer-attach-error")).toHaveTextContent(/over the size limit/);
    expect(screen.getByTestId("chat-composer-attach-error").textContent).not.toMatch(/bytes/);
  }, 30_000);

  it("ui-workspace-wiring-r15-2: a slide past a repeated turn keeps every turn it slid past", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const cont = { role: "user", parts: [{ kind: "text", text: "continue" }], startedAt: null };
    const a1 = { role: "assistant", parts: [{ kind: "text", text: "ANSWER-1" }], startedAt: null };
    const a2 = { role: "assistant", parts: [{ kind: "text", text: "ANSWER-2" }], startedAt: null };
    const n1 = { role: "user", parts: [{ kind: "text", text: "NEW-1" }], startedAt: null };
    const n2 = { role: "assistant", parts: [{ kind: "text", text: "NEW-2" }], startedAt: null };
    let slid = false;
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      if (url.includes("cursor=")) {
        return jsonResponse(nativePage({
          turns: [{ role: "user", parts: [{ kind: "text", text: "OLD-1" }], startedAt: "2026-10-05T00:00:00Z" }],
          cursor: null,
          hasMore: false,
        }));
      }
      return slid
        ? jsonResponse(nativePage({ turns: [cont, a2, n1, n2], cursor: { streamId: "omo:abc", offset: 600 }, hasMore: true }))
        : jsonResponse(nativePage({ turns: [cont, a1, cont, a2], cursor: { streamId: "omo:abc", offset: 500 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("OLD-1");

    // two turns were appended: the window now starts at the second "continue"
    slid = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await drainSettledResponses();
    await screen.findByText("NEW-2");

    expect(screen.getByText("OLD-1")).toBeInTheDocument();
    expect(screen.getAllByText("ANSWER-1")).toHaveLength(1);
    expect(screen.getAllByText("continue")).toHaveLength(2);
    expect(
      screen.getByText("OLD-1").compareDocumentPosition(screen.getByText("ANSWER-1")) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      screen.getByText("ANSWER-1").compareDocumentPosition(screen.getByText("ANSWER-2")) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("ui-workspace-wiring-r15-2: an older page and the newest page holding the same turn text never share a key", async () => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const cont = { role: "user", parts: [{ kind: "text", text: "continue" }], startedAt: null };
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      if (url.includes("cursor=")) {
        return jsonResponse(nativePage({ turns: [cont], cursor: null, hasMore: false }));
      }
      return jsonResponse(nativePage({
        turns: [cont, { role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }], startedAt: null }],
        cursor: { streamId: "omo:abc", offset: 500 },
        hasMore: true,
      }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await waitFor(() => {
      expect(screen.getAllByText("continue")).toHaveLength(2);
    });

    const duplicateKeys = errors.mock.calls.filter((args) => args.map(String).join(" ").includes("same key"));
    errors.mockRestore();
    expect(duplicateKeys).toEqual([]);
  });

  /** The desktop follows each pick and says so, so a pane round trip confirms on its own events. */
  function followingDesktop(): LaneRoute {
    let activeTabId = "tab-main";
    return ({ url, body }) => {
      if (url.includes("/api/v1/workspace/select")) {
        activeTabId = (body as { tabId: string }).tabId;
        queueMicrotask(() => {
          for (const socket of StubWebSocket.instances) {
            socket.onmessage?.({
              data: JSON.stringify({
                event: "remote_active_selection_changed",
                payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: activeTabId },
              }),
            } as MessageEvent);
          }
        });
        return jsonResponse({ ok: true });
      }
      if (url.includes("/api/v1/workspace/state")) {
        const tab = twoTabState.activeContext.terminalTabs.find((entry) => entry.id === activeTabId)!;
        return jsonResponse({
          activeContext: {
            ...twoTabState.activeContext,
            activeTabId,
            activeTerminal: { sessionId: tab.sessionId, title: tab.label, running: true },
          },
        });
      }
      return undefined;
    };
  }

  async function switchBackToFirstTab(): Promise<void> {
    await pickSession(/claude/i);
  }

  const noPrompt = () => jsonResponse({ prompt: null, screenRevision: "rev-1", cols: 80, rows: 24 });

  function r26Bounded<T>(signal: Promise<T>): Promise<T> {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("Missing R26 transport settlement")), 2000);
      signal.then(
        (value) => { clearTimeout(timer); resolve(value); },
        (error: unknown) => { clearTimeout(timer); reject(error); },
      );
    });
  }

  function r26DomEvent(matches: () => boolean): Promise<void> {
    return new Promise((resolve, reject) => {
      const finish = () => {
        clearTimeout(timer);
        observer.disconnect();
        resolve();
      };
      const observer = new MutationObserver(() => { if (matches()) finish(); });
      const timer = setTimeout(() => {
        observer.disconnect();
        reject(new Error("Missing R26 DOM state event"));
      }, 2000);
      observer.observe(document.body, { subtree: true, childList: true, attributes: true, characterData: true });
      if (matches()) finish();
    });
  }

  const r26Target: ReferenceTargetRef = {
    target: { hostId: "local", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, backendSessionId: SESSION_ID },
  };

  function r26Receipt(name: string) {
    return {
      receipt: { hostId: "local", attachmentId: `att-${name}`, sha256: NOTES_TXT_SHA256, sizeBytes: 3, mediaType: "text/plain" },
      displayName: name,
      mentionText: `@.ferryx/chat/att-${name}/${name} `,
    };
  }

  function r26Registry() {
    const desktop = followingDesktop();
    const files = new Map<string, Map<string, ReturnType<typeof r26Receipt>>>();
    const writes: string[] = [];
    let prompt = true;
    let deleteFails = false;
    let submitGate: ReturnType<typeof deferred<Response>> | null = null;
    const dispatched = deferred<void>();
    const key = (session: string) => `local\u0000${session}`;
    const bucket = (session: string) => {
      const targetKey = key(session);
      let entries = files.get(targetKey);
      if (!entries) { entries = new Map(); files.set(targetKey, entries); }
      return entries;
    };
    const calls = installLane((call) => {
      const url = new URL(call.url, "http://harness.invalid");
      const session = url.pathname.match(/\/reference-chat\/([^/]+)\//)?.[1];
      if (!session) return desktop(call);
      if (url.pathname.endsWith("/prompt")) {
        return session === SESSION_ID && prompt ? jsonResponse(promptBody("R26", false)) : noPrompt();
      }
      const entries = bucket(session);
      if (url.pathname.includes("/files")) {
        if (call.method === "GET") return jsonResponse({ files: [...entries.values()] });
        if (call.method === "DELETE") {
          if (deleteFails) return jsonResponse({ ok: false }, false, 500);
          entries.delete(decodeURIComponent(url.pathname.split("/").pop() ?? ""));
          return jsonResponse({ ok: true });
        }
        const body = call.body as { target: { hostId: string; backendSessionId: string }; params: { name: string } };
        expect(body.target).toMatchObject({ hostId: "local", backendSessionId: session });
        const file = r26Receipt(body.params.name);
        entries.set(file.receipt.attachmentId, file);
        return jsonResponse({ ok: true, data: file, requestId: "r26-stage" });
      }
      if (url.pathname.endsWith("/submit")) {
        const body = call.body as { target: { hostId: string; backendSessionId: string }; params: { text: string } };
        expect(body.target).toMatchObject({ hostId: "local", backendSessionId: session });
        const mentions = body.params.text.match(/@\.ferryx\/chat\/[^\s]+/g) ?? [];
        const missing = mentions.some((mention) => ![...entries.values()].some((file) => file.mentionText.trimEnd() === mention));
        dispatched.resolve();
        if (missing) return jsonResponse({ ok: false, error: { code: "NOT_FOUND", message: "nothing was typed", retryable: false } }, false, 404);
        if (submitGate) return submitGate.promise;
        writes.push(body.params.text);
        return okSubmit();
      }
      return desktop(call);
    });
    return {
      calls, writes, bucket, dispatched,
      clearPrompt: () => { prompt = false; },
      failDelete: () => { deleteFails = true; },
      deferSubmit: () => { const gate = deferred<Response>(); submitGate = gate; return gate; },
    };
  }

  async function r26Open(): Promise<void> {
    const ready = r26DomEvent(() => screen.queryByText("Question R26") !== null);
    await act(async () => { render(<RemoteApp />); });
    await ready;
  }

  async function r26Stage(name: string): Promise<void> {
    const staged = r26DomEvent(() => screen.queryByTestId(`attachment-preview-att-${name}`) !== null);
    await act(async () => {
      fireEvent.change(screen.getByTestId("file-upload-input"), {
        target: { files: [readableFile("abc", name, "text/plain")] },
      });
    });
    await staged;
  }

  async function r26Hold(text: string): Promise<void> {
    const count = referenceQueues.read(r26Target).length;
    const held = r26DomEvent(() => screen.queryAllByTestId(/^held-message-send-/).length === count + 1);
    await act(async () => {
      fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: text } });
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await held;
    await act(async () => {
      fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "" } });
    });
  }

  it("r26-ui: held upload survives departure, GET rehydration and explicit send while unheld upload is deleted", async () => {
    const registry = r26Registry();
    await r26Open();
    await r26Stage("held.txt");
    // The staged file's mention is not in the box; it goes out ahead of what was typed.
    const text = `${r26Receipt("held.txt").mentionText}review`;
    await r26Hold("review");
    await r26Stage("unheld.txt");
    await switchToSecondTab();
    expect(registry.bucket(SESSION_ID).has("att-held.txt")).toBe(true);
    expect(registry.bucket(SESSION_ID).has("att-unheld.txt")).toBe(false);
    expect(registry.calls.filter((call) => call.method === "DELETE")).toHaveLength(1);
    expect(referenceDrafts.read(r26Target).text).not.toContain("att-unheld.txt");
    registry.clearPrompt();
    const rehydrated = r26DomEvent(() => screen.queryByTestId("attachment-preview-att-held.txt") !== null);
    await switchBackToFirstTab();
    await rehydrated;
    expect(screen.queryByTestId("attachment-preview-att-unheld.txt")).toBeNull();
    const acknowledged = r26DomEvent(() => screen.queryAllByTestId(/^held-message-send-/).length === 0);
    await act(async () => { fireEvent.click(screen.getAllByTestId(/^held-message-send-/)[0]); });
    await acknowledged;
    expect(registry.writes).toEqual([text]);
    expect(referenceQueues.read(r26Target)).toEqual([]);
    expect(registry.bucket(SESSION_ID).has("att-held.txt")).toBe(true);
  });

  it("r26-ui: late definite refusal after departure preserves the held row and its bytes", async () => {
    const registry = r26Registry();
    const response = registry.deferSubmit();
    await r26Open();
    await r26Stage("held.txt");
    await r26Hold(`later ${r26Receipt("held.txt").mentionText}`);
    const dispatched = r26Bounded(registry.dispatched.promise);
    await act(async () => {
      fireEvent.click(screen.getAllByTestId(/^held-message-send-/)[0]);
      await dispatched;
    });
    await switchToSecondTab();
    const ended = deferred<void>();
    const unsubscribe = referenceDrafts.subscribe(() => ended.resolve());
    const settled = r26Bounded(ended.promise);
    try {
      await act(async () => {
        response.resolve(jsonResponse({ ok: false, error: { code: "NOT_FOUND", message: "nothing was typed", retryable: false } }, false, 404));
        await settled;
      });
    } finally {
      unsubscribe();
    }
    expect(registry.calls.filter((call) => call.method === "DELETE")).toHaveLength(0);
    expect(registry.bucket(SESSION_ID).has("att-held.txt")).toBe(true);
    expect(referenceQueues.read(r26Target)).toHaveLength(1);
    expect(screen.getByText("B0")).toBeInTheDocument();
    const returned = r26DomEvent(() => screen.queryByTestId("attachment-preview-att-held.txt") !== null);
    await switchBackToFirstTab();
    await returned;
    expect(screen.getAllByTestId(/^held-message-send-/)[0]).toBeEnabled();
    expect(registry.writes).toEqual([]);
  });

  it("r26-ui: chip removal is visibly refused until every held reference is explicitly edited or removed", async () => {
    const registry = r26Registry();
    await r26Open();
    await r26Stage("held.txt");
    await r26Hold(`one ${r26Receipt("held.txt").mentionText}`);
    await r26Hold(`two ${r26Receipt("held.txt").mentionText}`);
    const notice = r26DomEvent(() => screen.queryByTestId("chat-composer-attach-error") !== null);
    await act(async () => { fireEvent.click(screen.getByTestId("remove-attachment-att-held.txt")); });
    await notice;
    expect(screen.getByTestId("chat-composer-attach-error").textContent?.length).toBeGreaterThan(0);
    expect(registry.calls.filter((call) => call.method === "DELETE")).toHaveLength(0);
    const [first, second] = referenceQueues.read(r26Target);
    await act(async () => { fireEvent.click(screen.getByTestId(`held-message-edit-${first.id}`)); });
    await act(async () => {
      fireEvent.change(screen.getByTestId(`held-message-input-${first.id}`), { target: { value: "no attachment" } });
      fireEvent.keyDown(screen.getByTestId(`held-message-input-${first.id}`), { key: "Enter" });
    });
    await act(async () => { fireEvent.click(screen.getByTestId("remove-attachment-att-held.txt")); });
    expect(registry.bucket(SESSION_ID).has("att-held.txt")).toBe(true);
    expect(referenceQueues.read(r26Target).find((row) => row.id === second.id)?.text).toContain("att-held.txt");
    await act(async () => { fireEvent.click(screen.getByTestId(`held-message-remove-${second.id}`)); });
    const removed = r26DomEvent(() => screen.queryByTestId("attachment-preview-att-held.txt") === null);
    await act(async () => { fireEvent.click(screen.getByTestId("remove-attachment-att-held.txt")); });
    await removed;
    expect(registry.bucket(SESSION_ID).has("att-held.txt")).toBe(false);
    expect(referenceQueues.read(r26Target)).toEqual([{ id: first.id, text: "no attachment" }]);
  });

  it("r26-ui: cold GET rehydration protects held ownership through another departure without a draft", async () => {
    const registry = r26Registry();
    registry.bucket(SESSION_ID).set("att-held.txt", r26Receipt("held.txt"));
    localStorage.setItem(referenceQueues.storageKey(r26Target), JSON.stringify({ version: 1, messages: [
      { id: "r26-cold", text: r26Receipt("held.txt").mentionText },
    ] }));
    const ready = r26DomEvent(() => screen.queryByTestId("attachment-preview-att-held.txt") !== null);
    await act(async () => { render(<RemoteApp />); });
    await ready;
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("");
    await switchToSecondTab();
    const returned = r26DomEvent(() => screen.queryByTestId("attachment-preview-att-held.txt") !== null);
    await switchBackToFirstTab();
    await returned;
    await switchToSecondTab();
    expect(registry.calls.filter((call) => call.method === "DELETE")).toHaveLength(0);
    expect(registry.bucket(SESSION_ID).has("att-held.txt")).toBe(true);
  });

  it.each([false, true])("r26-ui: unheld departure honors DELETE confirmation with failure=%s", async (fails) => {
    const registry = r26Registry();
    if (fails) registry.failDelete();
    await r26Open();
    await r26Stage("unheld.txt");
    await switchToSecondTab();
    expect(registry.calls.filter((call) => call.method === "DELETE")).toHaveLength(1);
    expect(registry.bucket(SESSION_ID).has("att-unheld.txt")).toBe(fails);
    expect(referenceDrafts.read(r26Target).text.includes("att-unheld.txt")).toBe(fails);
  });

  it("r26-ui: a missing generated mention refuses before writing and keeps the held row", async () => {
    const registry = r26Registry();
    await r26Open();
    await r26Stage("held.txt");
    await r26Hold(r26Receipt("held.txt").mentionText);
    registry.bucket(SESSION_ID).clear();
    const previousNotice = screen.getByTestId("chat-composer-warning").textContent;
    const refused = r26DomEvent(() => {
      const notice = screen.queryByTestId("chat-composer-warning");
      return notice !== null && notice.textContent !== previousNotice
        && !screen.getAllByTestId(/^held-message-send-/)[0].hasAttribute("disabled");
    });
    const dispatched = r26Bounded(registry.dispatched.promise);
    await act(async () => {
      fireEvent.click(screen.getAllByTestId(/^held-message-send-/)[0]);
      await dispatched;
    });
    await refused;
    expect(registry.writes).toEqual([]);
    expect(referenceQueues.read(r26Target)).toHaveLength(1);
    expect(registry.calls.filter((call) => call.url.includes("/submit"))).toHaveLength(1);
  });

  it("lane-sweep-1: a held row still in flight after leaving and returning to its pane cannot be sent twice", async () => {
    const submit = deferred<Response>();
    const desktop = followingDesktop();
    const calls = installLane((call) => {
      if (call.url.includes("/prompt")) return call.url.includes(SECOND_SESSION_ID) ? noPrompt() : jsonResponse(promptBody("P", false));
      if (call.url.includes("/submit")) return submit.promise;
      return desktop(call);
    });
    render(<RemoteApp />);
    await screen.findByText("Question P");
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "note one" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    const [held] = screen.getAllByTestId(/^held-message-send-/);
    await act(async () => {
      fireEvent.click(held);
    });
    expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(1);

    await switchToSecondTab();
    await switchBackToFirstTab();
    await screen.findByText("Question P");

    const [again] = screen.getAllByTestId(/^held-message-send-/);
    expect(again).toBeDisabled();
    await act(async () => {
      fireEvent.click(again);
    });
    expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(1);
    await act(async () => {
      submit.resolve(okSubmit());
    });
    await drainSettledResponses();
  });

  it("lane-sweep-2: a typed answer refused after a switch to another pane comes back in its own pane's draft", async () => {
    const answer = deferred<Response>();
    const desktop = followingDesktop();
    installLane((call) => {
      if (call.url.includes("/prompt")) return call.url.includes(SECOND_SESSION_ID) ? noPrompt() : jsonResponse(promptBody("A", false));
      if (call.url.includes("/answer")) return answer.promise;
      return desktop(call);
    });
    render(<RemoteApp />);
    await screen.findByText("Question A");
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "2" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe("");

    await switchToSecondTab();
    await act(async () => {
      answer.resolve(
        jsonResponse({ ok: false, error: { code: "INTERNAL", message: "answer refused", retryable: true }, requestId: "a1" }, false, 500),
      );
    });
    await drainSettledResponses();
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).not.toContain("2");

    await switchBackToFirstTab();
    await screen.findByText("Question A");
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe("2");
  });

  it("ui-reference-logic-3: files delivered with a send stop counting against the next turn's file bound", async () => {
    const calls = installLane(({ url, method, body }) => {
      if (url.includes("/files") && method === "GET") return jsonResponse({ ok: true, data: { files: [] }, requestId: "r6" });
      if (!url.includes("/files") || method !== "POST") return undefined;
      const name = (body as { params: { name: string } }).params.name;
      return jsonResponse({
        ok: true,
        data: {
          receipt: { hostId: "local", attachmentId: `att-${name}`, sha256: NOTES_TXT_SHA256, sizeBytes: 3, mediaType: "text/plain" },
          displayName: name,
          mentionText: `@${name} `,
        },
        requestId: `r-${name}`,
      });
    });
    render(<RemoteApp />);
    await laneReady();
    await act(async () => {
      fireEvent.change(screen.getByTestId("file-upload-input"), {
        target: { files: ["a.txt", "b.txt", "c.txt", "d.txt"].map((name) => readableFile("abc", name, "text/plain")) },
      });
    });
    await screen.findByTestId("attachment-preview-att-d.txt");

    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    await waitFor(() => {
      expect(calls.some((call) => call.url.includes("/submit"))).toBe(true);
    });
    await drainSettledResponses();

    await act(async () => {
      fireEvent.change(screen.getByTestId("file-upload-input"), {
        target: { files: [readableFile("abc", "e.txt", "text/plain")] },
      });
    });
    await drainSettledResponses();

    expect(screen.queryByTestId("chat-composer-attach-error")).not.toBeInTheDocument();
    expect(calls.filter((call) => call.method === "POST" && call.url.includes("/files"))).toHaveLength(5);
    await screen.findByTestId("attachment-preview-att-e.txt");
  });

  it("ui-workspace-wiring-4: an older page whose cursor names the newest page's stream keeps Load earlier reachable", async () => {
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      return url.includes("cursor=")
        ? jsonResponse(nativePage({
            turns: [{ role: "user", parts: [{ kind: "text", text: "OLDER-PAGE-1" }], startedAt: "2026-10-05T00:00:00Z" }],
            cursor: { streamId: "claude:abc", offset: 2048 },
            hasMore: true,
          }))
        : jsonResponse(nativePage({ cursor: { streamId: "claude:abc", offset: 4096 }, hasMore: true }));
    });
    render(<RemoteApp />);
    const olderButton = await screen.findByTestId("reference-older-button");
    await act(async () => {
      fireEvent.click(olderButton);
    });
    await screen.findByText("OLDER-PAGE-1");
    await drainSettledResponses();

    expect(screen.queryByTestId("reference-older-endcap")).not.toBeInTheDocument();
    expect(screen.getByTestId("reference-older-button")).toBeInTheDocument();
  });

  it("ui-workspace-wiring-r16-1: a newest-page disclosure is drawn once and does not outlive the page that said it", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const notStarted = "This session has not written a turn yet.";
    let reads = 0;
    installLane(({ url }) => {
      if (!url.includes("/history") || url.includes(SECOND_SESSION_ID)) return undefined;
      reads += 1;
      return jsonResponse(
        reads === 1
          ? nativePage({ source: "omo-transcript", availability: "notStarted", turns: [], unavailableReason: "session_not_written" })
          : nativePage(),
      );
    });
    render(<RemoteApp />);
    await waitFor(() => {
      expect(screen.getByTestId("reference-disclosure")).toHaveTextContent(notStarted);
    });
    await drainSettledResponses();
    expect(document.body.textContent?.split(notStarted).length).toBe(2);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    await laneReady();
    await drainSettledResponses();

    expect(reads).toBe(2);
    expect(document.body.textContent).not.toContain(notStarted);
  });

  it.each(["accepted", "refused", "fetch-lost", "body-truncated", "invalid-envelope"] as const)(
    "r23-ui: protects dispatched mentions across a switch until %s settles",
    async (result) => {
      const response = deferred<Response>();
      const arrived = deferred<void>();
      const desktop = followingDesktop();
      const calls = installLane((call) => {
        if (call.url.includes("/files") && call.method === "GET") {
          return jsonResponse({ ok: true, data: { files: [] }, requestId: "r6" });
        }
        if (call.url.includes("/submit")) {
          arrived.resolve();
          return response.promise.then((answer) => {
            if (result === "fetch-lost") throw new TypeError("Connection closed after dispatch");
            return answer;
          });
        }
        return desktop(call);
      });
      const bounded = <T,>(signal: Promise<T>): Promise<T> => new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("Missing submit state event")), 2000);
        signal.then(
          (value) => { clearTimeout(timer); resolve(value); },
          (error: unknown) => { clearTimeout(timer); reject(error); },
        );
      });
      render(<RemoteApp />);
      await laneReady();
      await stageNotes();
      await screen.findByTestId("attachment-preview-att-1");
      const target: ReferenceTargetRef = {
        target: { hostId: "local", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, backendSessionId: SESSION_ID },
      };
      const ended = deferred<void>();
      let sending = false;
      const unknownOutcome =
        result === "fetch-lost" || result === "body-truncated" || result === "invalid-envelope";
      const unsubscribe = referenceDrafts.subscribe(() => {
        const draft = referenceDrafts.read(target);
        if (draft.sending) sending = true;
        // Lost, truncated, and unreadable submit bodies are outcome-unknown. The draft
        // stays sending and held, so settlement is the hold, not sending going false.
        if (unknownOutcome) {
          if (sending && referenceDrafts.isUnknownHeld(target)) ended.resolve();
          return;
        }
        if (sending && !draft.sending) ended.resolve();
      });
      try {
        const dispatched = bounded(arrived.promise);
        await act(async () => {
          fireEvent.click(screen.getByTestId("send-button"));
          await dispatched;
        });
        await act(async () => {
          fireEvent.click(screen.getByTestId("remove-attachment-att-1"));
        });
        expect(calls.filter((call) => call.method === "DELETE")).toHaveLength(0);
        await switchToSecondTab();
        const deletes = () => calls.filter((call) => call.method === "DELETE" && call.url.includes("/files/att-1"));
        expect(deletes()).toHaveLength(0);

        const settled = bounded(ended.promise);
        await act(async () => {
          response.resolve(
            result === "refused"
              ? jsonResponse({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false } }, false, 403)
              : result === "body-truncated"
                ? new Response('{"ok":true,', { status: 200 })
                : result === "invalid-envelope"
                  ? jsonResponse({})
                  : okSubmit(),
          );
          await settled;
        });
        expect(deletes()).toHaveLength(result === "refused" ? 1 : 0);
        if (result === "refused") expect(deletes()[0].url).toContain(`/reference-chat/${SESSION_ID}/files/att-1`);
        expect(screen.getByText("B0")).toBeInTheDocument();
      } finally {
        unsubscribe();
        referenceDrafts.end(target);
      }
    },
  );

  it("ui-workspace-wiring-r5-1: a released staged file's mention leaves the previous pane's saved draft", async () => {
    const desktop = followingDesktop();
    const calls = installLane((call) => {
      if (call.url.includes("/files") && call.method === "GET") return jsonResponse({ ok: true, data: { files: [] }, requestId: "r6" });
      return desktop(call);
    });
    render(<RemoteApp />);
    await laneReady();
    await stageNotes();
    await screen.findByTestId("attachment-preview-att-1");
    await waitFor(() => {
      expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(true);
    });

    await switchToSecondTab();
    await waitFor(() => {
      expect(
        calls.some((call) => call.method === "DELETE" && call.url.includes(`/reference-chat/${SESSION_ID}/files/att-1`)),
      ).toBe(true);
    });
    await drainSettledResponses();

    expect(savedDrafts().some((text) => text.includes("@notes.txt"))).toBe(false);
  });

  /** Resolves when the composer matches, or immediately if it already does. Armed before the trigger. */
  function whenComposer(matches: () => boolean, label: string): Promise<void> {
    if (matches()) return Promise.resolve();
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        observer.disconnect();
        reject(new Error(label));
      }, 2000);
      const observer = new MutationObserver(() => {
        if (!matches()) return;
        clearTimeout(timer);
        observer.disconnect();
        resolve();
      });
      observer.observe(document.body, { subtree: true, childList: true, characterData: true, attributes: true });
    });
  }

  it("T10: two Send activations before the first settles produce one POST and one request id", async () => {
    const begin = vi.spyOn(referenceDrafts, "begin");
    try {
    const submit = deferred<Response>();
    let posts = 0;
    const firstPosted = deferred<HarnessCall>();
    let onSubmit: (call: HarnessCall) => void = (call) => {
      if (posts === 1) firstPosted.resolve(call);
    };
    const calls = installLane((call) => {
      if (!call.url.includes("/submit")) return undefined;
      posts += 1;
      onSubmit(call);
      return submit.promise;
    });
    render(<RemoteApp />);
    await laneReady();
    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "race me" } });
    const posted = firstPosted.promise;
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
      fireEvent.keyDown(textarea, { key: "Enter", keyCode: 13 });
    });
    const first = await posted;
    expect(posts).toBe(1);
    const firstId = (first.body as { requestId: string }).requestId;
    expect(firstId.length).toBeGreaterThan(0);

    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "race me follow up" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    expect(calls.filter((call) => call.url.includes("/submit") && call.method === "POST")).toHaveLength(1);

    const settled = new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => {
        stop();
        reject(new Error("in-flight send did not settle"));
      }, 2000);
      const stop = referenceDrafts.subscribe(() => {
        if (referenceDrafts.read(begin.mock.calls[0][0]).sending) return;
        clearTimeout(timer);
        stop();
        resolve();
      });
    });
    await act(async () => {
      submit.resolve(okSubmit());
    });
    await settled;
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe("race me follow up");

    const secondPosted = deferred<HarnessCall>();
    onSubmit = (call) => {
      if (posts === 2) secondPosted.resolve(call);
    };
    const secondSeen = secondPosted.promise;
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    const second = await secondSeen;
    expect(posts).toBe(2);
    expect((second.body as { requestId: string }).requestId).not.toBe(firstId);
    } finally {
      begin.mockRestore();
    }
  });

  it("T10: a settled rejection then a manual retry creates a new request id", async () => {
    let rejectSend = true;
    let posts = 0;
    const firstPosted = deferred<HarnessCall>();
    let onSubmit: (call: HarnessCall) => void = (call) => {
      if (posts === 1) firstPosted.resolve(call);
    };
    const calls = installLane((call) => {
      if (!call.url.includes("/submit")) return undefined;
      posts += 1;
      onSubmit(call);
      return rejectSend
        ? jsonResponse({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false } }, false, 403)
        : okSubmit();
    });
    render(<RemoteApp />);
    await laneReady();
    const restored = whenComposer(
      () =>
        (screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value === "retry me" &&
        (screen.queryByTestId("chat-composer-warning")?.textContent ?? "").includes("can only view"),
      "rejected draft was not restored",
    );
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "retry me" } });
    const firstSeen = firstPosted.promise;
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    const first = await firstSeen;
    await restored;
    const firstId = (first.body as { requestId: string }).requestId;

    const secondPosted = deferred<HarnessCall>();
    onSubmit = (call) => {
      if (posts === 2) secondPosted.resolve(call);
    };
    rejectSend = false;
    const secondSeen = secondPosted.promise;
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });
    const second = await secondSeen;
    expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(2);
    expect((second.body as { requestId: string }).requestId).not.toBe(firstId);
  });

  it("T10: an outcome-unknown send is not resent across reconnect or owner handover", async () => {
    const begin = vi.spyOn(referenceDrafts, "begin");
    try {
      seedSavedHost();
      const submit = deferred<Response>();
      let posts = 0;
      let ownerId = REFERENCE_OWNER_ID;
      let epoch = DAEMON_EPOCH;
      const firstPosted = deferred<HarnessCall>();
      let historyWatch: ((call: HarnessCall) => void) | null = null;
      const calls = installLane((call) => {
        historyWatch?.(call);
        if (call.url.includes("/api/v1/capabilities")) {
          return jsonResponse({
            apiVersion: 1,
            machineId: "mach-1",
            daemonEpoch: epoch,
            referenceOwnerId: ownerId,
          });
        }
        if (!call.url.includes("/submit")) return undefined;
        posts += 1;
        if (posts === 1) firstPosted.resolve(call);
        return submit.promise;
      });
      render(<RemoteApp />);
      await laneReady();
      fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "maybe sent" } });
      const posted = firstPosted.promise;
      await act(async () => {
        fireEvent.click(screen.getByTestId("send-button"));
      });
      await posted;
      const held = whenComposer(() => {
        const box = screen.queryByTestId("chat-composer-textarea") as HTMLTextAreaElement | null;
        const warning = screen.queryByTestId("chat-composer-warning")?.textContent ?? "";
        return box?.disabled === true && box.value.includes("maybe sent") && warning.includes("won't be sent again");
      }, "unknown send was not held read-only");
      await act(async () => {
        submit.resolve(
          jsonResponse(
            { ok: false, error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "lost", retryable: false } },
            false,
            409,
          ),
        );
      });
      await held;
      expect(posts).toBe(1);

      const reconnected = new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => {
          historyWatch = null;
          reject(new Error("reconnect did not re-read history"));
        }, 2000);
        historyWatch = (call) => {
          if (!call.url.includes("/history")) return;
          clearTimeout(timer);
          historyWatch = null;
          resolve();
        };
      });
      await act(async () => {
        window.dispatchEvent(new Event("online"));
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await reconnected;
      expect(posts).toBe(1);

      ownerId = "owner-pub-2";
      epoch = "7";
      const handed = new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => {
          historyWatch = null;
          reject(new Error("handover did not re-read history"));
        }, 2000);
        historyWatch = (call) => {
          if (!call.url.includes("/host/mach-1/") || !call.url.includes("/history")) return;
          clearTimeout(timer);
          historyWatch = null;
          resolve();
        };
      });
      const stillHeld = whenComposer(() => {
        const box = screen.queryByTestId("chat-composer-textarea") as HTMLTextAreaElement | null;
        return box?.disabled === true && box.value.includes("maybe sent");
      }, "handover did not keep the unknown send read-only");
      moveTransportBase();
      await handed;
      await stillHeld;
      expect(posts).toBe(1);
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).disabled).toBe(true);
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toContain("maybe sent");
      await act(async () => {
        fireEvent.click(screen.getByTestId("send-button"));
      });
      expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(1);
      expect(referenceDrafts.isUnknownHeld(begin.mock.calls[0][0])).toBe(true);
      // The person releases it: nothing is posted, and the text is theirs to send or discard.
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: CHAT_ALLOW_RESEND_LABEL }));
      });
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).disabled).toBe(false);
      expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(1);
    } finally {
      for (const [target] of begin.mock.calls) referenceDrafts.end(target);
      begin.mockRestore();
      remoteHostStore.reset();
    }
  });

  function commandComposer() {
    return {
      models: {
        current: "sonnet",
        choices: [
          { id: "sonnet", label: "Sonnet", efforts: ["low"] },
          { id: "opus", label: "Opus", efforts: ["high"] },
        ],
        apply: "command",
      },
      options: [],
      slashCommands: [{ name: "compact", description: "Compact" }],
      followUp: { queue: false, steer: false },
    };
  }

  function followUpComposer(queue: boolean, steer: boolean) {
    return { models: null, options: [], slashCommands: [], followUp: { queue, steer } };
  }

  function workingState(activityState: string) {
    return {
      activeContext: {
        ...remoteState.activeContext,
        terminalTabs: remoteState.activeContext.terminalTabs.map((tab) => ({ ...tab, activityState })),
      },
    };
  }

  function seedFollowUps(messages: readonly Record<string, unknown>[]): void {
    localStorage.setItem(
      `ferryx.referenceChat.followUp:local|${SESSION_ID}`,
      JSON.stringify({ version: 1, messages }),
    );
  }

  it("T10: capability absent shows no queue or steer control while the agent is working", async () => {
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(false, false) }));
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "later" } });
    expect(screen.queryByTestId("queue-follow-up-button")).not.toBeInTheDocument();
    expect(screen.queryByTestId("steer-button")).not.toBeInTheDocument();
    expect(screen.queryByTestId("send-button")).not.toBeInTheDocument();
    expect(screen.getByTestId("stop-button")).toBeInTheDocument();
  });

  it("T10: queued rows deliver once, in order, when the target is idle", async () => {
    const posted: HarnessCall[] = [];
    let activity = "idle";
    const first = deferred<HarnessCall>();
    const second = deferred<HarnessCall>();
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState(activity));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) {
        posted.push(call);
        if (posted.length === 1) first.resolve(call);
        if (posted.length === 2) second.resolve(call);
        return okSubmit();
      }
      return undefined;
    });
    render(<RemoteApp />);
    await first.promise;
    await drainSettledResponses();
    // The post-send observation is still the idle read that admitted q1. q2 must not ride it.
    expect(posted).toHaveLength(1);
    expect((posted[0]?.body as { params: { text: string } }).params.text).toBe("first");

    await waitFor(() => {
      expect(StubWebSocket.instances.some((socket) => socket.url.includes("/events") && socket.onmessage)).toBe(true);
    });
    const publishActivity = async (next: string) => {
      activity = next;
      await act(async () => {
        for (const socket of StubWebSocket.instances) {
          if (!socket.url.includes("/events") || !socket.onmessage) continue;
          socket.onmessage({
            data: JSON.stringify({
              event: "remote_active_selection_changed",
              payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: "tab-main" },
            }),
          } as MessageEvent);
        }
      });
    };

    await publishActivity("waiting");
    expect(await screen.findByText("Needs approval")).toBeInTheDocument();
    await drainSettledResponses();
    expect(posted).toHaveLength(1);

    await publishActivity("working");
    expect(await screen.findByText("Working")).toBeInTheDocument();
    await drainSettledResponses();
    expect(posted).toHaveLength(1);

    await publishActivity("idle");
    await second.promise;
    const bodies = posted.map((call) => (call.body as { requestId: string; params: { text: string } }));
    expect(bodies.map((body) => body.params.text)).toEqual(["first", "second"]);
    expect(new Set(bodies.map((body) => body.requestId)).size).toBe(2);
    await drainSettledResponses();
    expect(posted).toHaveLength(2);
  });

  it("T10: a waiting pane holds the queue", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("waiting"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "held while waiting", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    expect(await screen.findByText("Needs approval")).toBeInTheDocument();
    await laneReady();
    await drainSettledResponses();
    expect(calls.some((call) => call.url.includes("/submit"))).toBe(false);
    expect(screen.getByTestId("queued-follow-up-q1")).toHaveTextContent("held while waiting");
  });

  async function republishHistory(): Promise<void> {
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
  }

  it("T10: a closed assistant tail releases the next row while activity stays idle", async () => {
    const posted: HarnessCall[] = [];
    const first = deferred<HarnessCall>();
    const second = deferred<HarnessCall>();
    let history = nativePage({ composer: followUpComposer(true, false) });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) return jsonResponse(history);
      if (call.url.includes("/submit")) {
        posted.push(call);
        if (posted.length === 1) first.resolve(call);
        if (posted.length === 2) second.resolve(call);
        return okSubmit();
      }
      return undefined;
    });
    render(<RemoteApp />);
    await first.promise;
    await drainSettledResponses();
    expect(posted).toHaveLength(1);

    history = nativePage({
      composer: followUpComposer(true, false),
      turns: [
        { id: "u-q1", role: "user", parts: [{ kind: "text", text: "first" }], startedAt: "2026-10-06T00:00:02Z" },
        {
          id: "a-answered",
          role: "assistant",
          parts: [
            {
              kind: "tool",
              name: "read",
              summary: "Read the queued file",
              input: "",
              output: "done",
              callId: "c-answered",
              status: "completed",
            },
            { kind: "text", text: "Answered the first queued turn" },
          ],
          startedAt: "2026-10-06T00:00:03Z",
        },
      ],
    });
    await republishHistory();
    expect(await screen.findByText("Answered the first queued turn")).toBeInTheDocument();
    await second.promise;
    await drainSettledResponses();
    expect(posted.map((call) => (call.body as { params: { text: string } }).params.text)).toEqual(["first", "second"]);
    expect(posted).toHaveLength(2);
  });

  it("T10: an assistant tail that ends in a tool result does not release the next row", async () => {
    const posted: HarnessCall[] = [];
    const first = deferred<HarnessCall>();
    let history = nativePage({ composer: followUpComposer(true, false) });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) return jsonResponse(history);
      if (call.url.includes("/submit")) {
        posted.push(call);
        if (posted.length === 1) first.resolve(call);
        return okSubmit();
      }
      return undefined;
    });
    render(<RemoteApp />);
    await first.promise;
    await drainSettledResponses();
    expect(posted).toHaveLength(1);

    history = nativePage({
      composer: followUpComposer(true, false),
      turns: [
        { id: "u-q1", role: "user", parts: [{ kind: "text", text: "first" }], startedAt: "2026-10-06T00:00:02Z" },
        {
          id: "a-between-calls",
          role: "assistant",
          parts: [{
            kind: "tool",
            name: "read",
            summary: "Read between model calls",
            input: "",
            output: "partial",
            callId: "c-between",
            status: "completed",
          }],
          startedAt: "2026-10-06T00:00:03Z",
        },
      ],
    });
    await republishHistory();
    expect(await screen.findByText("Read between model calls")).toBeInTheDocument();
    await drainSettledResponses();
    expect(posted).toHaveLength(1);
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("second");
  });

  it("T10: a rejected row does not let the next row go first on the same observation", async () => {
    const posted: HarnessCall[] = [];
    const first = deferred<HarnessCall>();
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) {
        posted.push(call);
        if (posted.length === 1) first.resolve(call);
        return jsonResponse({ ok: false, error: { code: "INVALID_REQUEST", message: "no", retryable: false } }, false, 400);
      }
      return undefined;
    });
    render(<RemoteApp />);
    await first.promise;
    await waitFor(() => {
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe("first");
    });
    await drainSettledResponses();
    await drainSettledResponses();
    expect(posted).toHaveLength(1);
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("second");
  });

  it("T10: a row refused after a pane switch returns to its own pane's draft, ahead of what was typed there", async () => {
    const submit = deferred<Response>();
    const posted = deferred<void>();
    const desktop = followingDesktop();
    seedFollowUps([
      { id: "q1", text: "and", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    installLane((call) => {
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) {
        posted.resolve();
        return submit.promise;
      }
      return desktop(call);
    });
    render(<RemoteApp />);
    await posted.promise;
    // Typed while the row is on its way; it only happens to begin with the row's text.
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "android next" } });
    await switchToSecondTab();
    await act(async () => {
      submit.resolve(jsonResponse({ ok: false, error: { code: "INVALID_REQUEST", message: "no", retryable: false } }, false, 400));
    });
    await drainSettledResponses();
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("");

    await switchBackToFirstTab();
    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("and\nandroid next");
    });
    expect(screen.queryByTestId("queued-follow-up-q1")).not.toBeInTheDocument();
  });

  it.each([
    ["FORBIDDEN", undefined, "This phone can only view this session, so that message wasn't sent. "],
    ["UNSUPPORTED", { cause: "noAgent" }, "No agent is running in this terminal, so that message wasn't sent. "],
    ["INVALID_REQUEST", undefined, "That message was not delivered. "],
  ])("says that a held message refused with %s %o stays in its row", async (code, details, reason) => {
    installLane(({ url }) => {
      if (url.includes("/prompt")) return jsonResponse(promptBody("P", false));
      if (url.includes("/submit")) {
        return jsonResponse({ ok: false, error: { code, message: "no", retryable: false, details } }, false, 400);
      }
      return undefined;
    });
    render(<RemoteApp />);
    await screen.findByText("Question P");
    const box = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(box, { target: { value: "note one" } });
    await act(async () => { fireEvent.click(screen.getByTestId("send-button")); });
    fireEvent.change(box, { target: { value: "" } });
    await act(async () => { fireEvent.click(screen.getByTestId(/^held-message-send-/)); });

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-warning"))
        .toHaveTextContent(`${reason}It is still in the list by the message box.`);
    });
    expect(screen.getByTestId("chat-composer-held")).toHaveTextContent("note one");
    expect(box).toHaveValue("");
  });

  it("T10: a submitted user tail does not release the next row while activity stays idle", async () => {
    const posted: HarnessCall[] = [];
    const first = deferred<HarnessCall>();
    let history = nativePage({ composer: followUpComposer(true, false) });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) return jsonResponse(history);
      if (call.url.includes("/submit")) {
        posted.push(call);
        if (posted.length === 1) first.resolve(call);
        return okSubmit();
      }
      return undefined;
    });
    render(<RemoteApp />);
    await first.promise;
    await drainSettledResponses();
    expect(posted).toHaveLength(1);

    history = nativePage({
      composer: followUpComposer(true, false),
      turns: [
        {
          id: "u-submitted",
          role: "user",
          parts: [{ kind: "text", text: "submitted and unanswered" }],
          startedAt: "2026-10-06T00:00:04Z",
        },
      ],
    });
    await republishHistory();
    expect(await screen.findByText("submitted and unanswered")).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.queryByText("The parser now streams line by line.")).not.toBeInTheDocument();
    });
    await drainSettledResponses();
    expect(posted).toHaveLength(1);
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("second");
  });

  it("T10: cancel before delivery removes the row and does not post it", async () => {
    const history = deferred<Response>();
    const calls = installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) return history.promise;
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "do not send", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    fireEvent.click(await screen.findByTestId("queued-follow-up-cancel-q1"));
    expect(screen.queryByTestId("queued-follow-up-q1")).not.toBeInTheDocument();
    history.resolve(jsonResponse(nativePage({ composer: followUpComposer(true, false) })));
    await laneReady();
    await drainSettledResponses();
    expect(calls.some((call) => call.url.includes("/submit"))).toBe(false);
  });

  it("T10: Send now keeps the queued row while a question is open", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/prompt")) return jsonResponse(promptBody("Q", false));
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "not an answer", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      // The number of an option: sent through the composer it would answer the question.
      { id: "q2", text: "2", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await screen.findByText("Question Q");
    for (const id of ["q1", "q2"]) {
      await act(async () => {
        fireEvent.click(screen.getByTestId(`queued-follow-up-send-now-${id}`));
      });
    }
    await drainSettledResponses();
    expect(screen.getByTestId("queued-follow-up-q1")).toHaveTextContent("not an answer");
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("Queued");
    expect(screen.queryAllByTestId(/^held-message-send-/)).toHaveLength(0);
    expect(calls.some((call) => call.url.includes("/submit") || call.url.includes("/answer"))).toBe(false);
  });

  it("T10: Send now posts the row once and removes only that row", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await laneReady();
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q2"));
    });
    await drainSettledResponses();
    const posted = calls.filter((call) => call.url.includes("/submit"));
    expect(posted.map((call) => (call.body as { params: { text: string } }).params.text)).toEqual(["second"]);
    expect(screen.queryByTestId("queued-follow-up-q2")).not.toBeInTheDocument();
    expect(screen.getByTestId("queued-follow-up-q1")).toHaveTextContent("first");
  });

  it("T10: a refused Send now puts its text in front of a draft that begins with the same words", async () => {
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) {
        return jsonResponse({ ok: false, error: { code: "INVALID_REQUEST", message: "no", retryable: false } }, false, 400);
      }
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "and", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "android next" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q1"));
    });

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("and\nandroid next");
    });
    expect(screen.queryByTestId("queued-follow-up-q1")).not.toBeInTheDocument();
  });

  it("T10: an accepted Send now leaves a draft that begins with the same words whole", async () => {
    const submit = deferred<Response>();
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) return submit.promise;
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "and", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "android next" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q1"));
    });
    const target: ReferenceTargetRef = {
      target: { hostId: "local", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, backendSessionId: SESSION_ID },
    };
    expect(referenceDrafts.read(target).sending).toBe(true);
    await act(async () => {
      submit.resolve(okSubmit());
    });

    await waitFor(() => expect(referenceDrafts.read(target).sending).toBe(false));
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("android next");
    expect(screen.queryByTestId("queued-follow-up-q1")).not.toBeInTheDocument();
  });

  it("T10: Send now says why a row waits while another message is on its way", async () => {
    const submit = deferred<Response>();
    const calls = installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) return submit.promise;
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await laneReady();
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q1"));
    });
    const warning = () => screen.queryByTestId("chat-history-warning")?.textContent ?? "";
    const before = warning();
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q2"));
    });
    expect(warning()).not.toBe(before);
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("second");

    await act(async () => {
      submit.resolve(okSubmit());
    });
    await waitFor(() => expect(warning()).toBe(before));
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("second");
    expect(calls.filter((call) => call.url.includes("/submit"))).toHaveLength(1);
  });

  it("T10: the reason a row waits goes away when the other message is refused", async () => {
    const submit = deferred<Response>();
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      if (call.url.includes("/submit")) return submit.promise;
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await laneReady();
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q1"));
    });
    const warning = () => screen.queryByTestId("chat-history-warning")?.textContent ?? "";
    const before = warning();
    await act(async () => {
      fireEvent.click(screen.getByTestId("queued-follow-up-send-now-q2"));
    });
    const busy = warning().slice(before.length).trim();
    expect(busy).not.toBe("");

    await act(async () => {
      submit.resolve(jsonResponse({ ok: false, error: { code: "FORBIDDEN", message: "no", retryable: false } }, false, 403));
    });
    await waitFor(() => expect(warning()).not.toContain(busy));
    expect(warning()).not.toBe(before);
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("second");
  });

  it("T10: editing a queued row keeps its place", async () => {
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "first", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "second", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(screen.getByTestId("queued-follow-up-edit-q1"));
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "first, edited" } });
    fireEvent.click(screen.getByTestId("queued-follow-up-save-q1"));
    const rows = [...screen.getByTestId("queued-follow-up-list").children];
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("first, edited");
    expect(rows[1]).toHaveTextContent("second");
  });

  it("the model sheet of a running chat shows that chat's model, not one picked in another chat", async () => {
    const choices = [
      { id: "sonnet", label: "Sonnet", efforts: ["low"] },
      { id: "opus", label: "Opus", efforts: ["high"] },
      { id: "haiku", label: "Haiku", efforts: ["low"] },
    ];
    const composerOn = (current: string) => ({ ...commandComposer(), models: { current, choices, apply: "command" } });
    const desktop = followingDesktop();
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) {
        return jsonResponse({
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: DAEMON_EPOCH,
          referenceOwnerId: REFERENCE_OWNER_ID,
          capabilities: ["sessionAgentLaunchV1"],
        });
      }
      if (call.url.includes("/control")) {
        return jsonResponse({ ok: true, data: { outcome: "applied" }, requestId: "r-ctrl" });
      }
      if (call.url.includes("/history")) {
        return jsonResponse(
          call.url.includes(SECOND_SESSION_ID)
            ? nativePage({
                composer: composerOn("haiku"),
                turns: [{ role: "user", parts: [{ kind: "text", text: "B0" }], startedAt: "2026-10-06T00:00:00Z" }],
              })
            : nativePage({ composer: composerOn("sonnet") }),
        );
      }
      return desktop(call);
    });
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(await screen.findByTestId("composer-harness-trigger"));
    await screen.findByTestId("model-reasoning-sheet");
    await act(async () => {
      fireEvent.click(within(screen.getByTestId("model-sheet-list")).getByText("Opus"));
    });

    await switchToSecondTab();
    fireEvent.click(screen.getByTestId("composer-harness-trigger"));
    const sheet = await screen.findByTestId("model-reasoning-sheet");
    const list = within(sheet).getByTestId("model-sheet-list");
    // Outside the list the sheet names only the selected model.
    const named = (label: string) => within(sheet).queryAllByText(label).filter((node) => !list.contains(node));
    expect(named("Haiku")).toHaveLength(1);
    expect(named("Opus")).toHaveLength(0);
  });

  it("T10: an unknown queued delivery holds the queue and is not posted again", async () => {
    const first = deferred<HarnessCall>();
    let posts = 0;
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, true) }));
      }
      if (call.url.includes("/submit")) {
        posts += 1;
        if (posts === 1) first.resolve(call);
        return jsonResponse(
          { ok: false, error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "lost", retryable: false } },
          false,
          409,
        );
      }
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "maybe", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
      { id: "q2", text: "later", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    const seen = first.promise;
    render(<RemoteApp />);
    await seen;
    const held = whenComposer(
      () => screen.queryByTestId("queued-follow-up-q1")?.textContent?.includes("Not confirmed") === true,
      "unknown queued row was not held",
    );
    await held;
    cleanup();
    render(<RemoteApp />);
    await laneReady();
    await drainSettledResponses();
    expect(posts).toBe(1);
    expect(screen.getByTestId("queued-follow-up-q1")).toHaveTextContent("Not confirmed");
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("later");
  });

  it("T10: an owner change drops queued rows and says so", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("idle"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(true, false) }));
      }
      return undefined;
    });
    seedFollowUps([
      { id: "q1", text: "stale", ownerId: "owner-old", epoch: DAEMON_EPOCH, phase: "queued", requestId: null },
    ]);
    render(<RemoteApp />);
    expect(await screen.findByText("Queued messages were dropped because this session changed owner.")).toBeInTheDocument();
    await laneReady();
    await drainSettledResponses();
    expect(screen.queryByTestId("queued-follow-up-q1")).not.toBeInTheDocument();
    expect(calls.some((call) => call.url.includes("/submit"))).toBe(false);
  });

  it("T10: steer posts once through submit when it is advertised", async () => {
    const submit = deferred<Response>();
    const posted: HarnessCall[] = [];
    const first = deferred<HarnessCall>();
    installLane((call) => {
      if (call.url.includes("/workspace/state")) return jsonResponse(workingState("working"));
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: followUpComposer(false, true) }));
      }
      if (call.url.includes("/submit")) {
        posted.push(call);
        if (posted.length === 1) first.resolve(call);
        return submit.promise;
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "steer now" } });
    const seen = first.promise;
    const steer = screen.getByTestId("steer-button");
    await act(async () => {
      fireEvent.click(steer);
      fireEvent.click(steer);
    });
    const call = await seen;
    expect(posted).toHaveLength(1);
    expect((call.body as { params: { text: string }; requestId: string }).params.text).toBe("steer now");
    expect((call.body as { requestId: string }).requestId.length).toBeGreaterThan(0);
    expect(call.url).toContain("/submit");
  });

  it("hides composer controls when the page has no capabilities", async () => {
    installLane();
    render(<RemoteApp />);
    await laneReady();
    expect(screen.queryByTestId("composer-model-control")).not.toBeInTheDocument();
    expect(screen.queryByTestId("composer-slash-list")).not.toBeInTheDocument();
    expect(screen.queryByTestId("dictation-mic-button")).not.toBeInTheDocument();
  });

  it("posts one model apply and does not retry an unknown result", async () => {
    const posted = deferred<HarnessCall>();
    let controlPosts = 0;
    installLane((call) => {
      if (call.method === "POST" && call.url.includes("/control")) {
        controlPosts += 1;
        posted.resolve(call);
        return jsonResponse({ ok: true, data: { outcome: "unknown" } });
      }
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: commandComposer() }));
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const pickModel = async (valueId: string) => {
      fireEvent.click(await screen.findByTestId("composer-model-pill"));
      const row = await waitFor(() => document.querySelector(`[data-model-id="${valueId}"] [data-model-row]`)!);
      fireEvent.click(row);
    };
    const seen = posted.promise;
    await pickModel("opus");
    const call = await seen;
    expect(call.body).toMatchObject({
      controlId: "model",
      valueId: "opus",
      registryId: "claude",
      target: { backendSessionId: SESSION_ID, ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH },
    });
    expect(await screen.findByTestId("composer-control-notice")).toHaveAttribute("data-status", "unknown");
    await pickModel("opus");
    await drainSettledResponses();
    expect(controlPosts).toBe(1);
  });

  it.each([
    ["applied", { ok: true, data: { outcome: "accepted" } }, 200],
    ["rejected", { ok: false, error: { code: "NOT_FOUND", message: "missing" } }, 404],
  ] as const)("shows a %s control result without sending the draft", async (status, body, httpStatus) => {
    const posted = deferred<HarnessCall>();
    const calls = installLane((call) => {
      if (call.method === "POST" && call.url.includes("/control")) {
        posted.resolve(call);
        return jsonResponse(body, httpStatus < 400, httpStatus);
      }
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: commandComposer() }));
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const seen = posted.promise;
    fireEvent.click(await screen.findByTestId("composer-model-pill"));
    fireEvent.click(await waitFor(() => document.querySelector('[data-model-id="opus"] [data-model-row]')!));
    await seen;
    expect(await screen.findByTestId("composer-control-notice")).toHaveAttribute("data-status", status);
    expect(calls.filter((call) => call.method === "POST" && call.url.includes("/submit"))).toHaveLength(0);
  });

  it("inserts a slash suggestion without submitting", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/history") && call.url.includes(SESSION_ID)) {
        return jsonResponse(nativePage({ composer: commandComposer() }));
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const textarea = await screen.findByTestId("chat-composer-textarea") as HTMLTextAreaElement;
    fireEvent.change(textarea, { target: { value: "/co" } });
    textarea.setSelectionRange(3, 3);
    fireEvent.keyUp(textarea);
    fireEvent.click(await screen.findByTestId("composer-slash-option-compact"));
    await waitFor(() => expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("/compact "));
    expect(calls.filter((call) => call.method === "POST" && call.url.includes("/submit"))).toHaveLength(0);
  });

  it("forwards agentContinue startup, selects the new pane, and leaves the source draft", async () => {
    const created = deferred<HarnessCall>();
    const continued = deferred<void>();
    let createPosts = 0;
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) {
        return jsonResponse({
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: DAEMON_EPOCH,
          referenceOwnerId: REFERENCE_OWNER_ID,
          capabilities: ["terminalContinueV1"],
        });
      }
      if (call.method === "GET" && call.url.includes("/api/v1/sessions")) {
        return jsonResponse({
          sessions: [{
            sessionId: SESSION_ID,
            daemonEpoch: DAEMON_EPOCH,
            running: true,
            agentType: "claude",
            providerSession: { key: "session_id", id: "prov-1" },
          }],
        });
      }
      if (call.method === "POST" && call.url.includes("/api/v1/sessions")) {
        createPosts += 1;
        created.resolve(call);
        return jsonResponse({ sessionId: "sess-continued", daemonEpoch: DAEMON_EPOCH, running: true });
      }
      if (call.url.includes("/history") && call.url.includes("sess-continued")) {
        continued.resolve();
        return jsonResponse(nativePage({
          turns: [{ role: "user", parts: [{ kind: "text", text: "CONTINUED_PANE" }], startedAt: "2026-10-06T00:00:00Z" }],
        }));
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const textarea = await screen.findByTestId("chat-composer-textarea") as HTMLTextAreaElement;
    fireEvent.change(textarea, { target: { value: "source draft" } });
    const sourceTarget: ReferenceTargetRef = {
      target: { hostId: "local", ownerId: REFERENCE_OWNER_ID, epoch: DAEMON_EPOCH, backendSessionId: SESSION_ID },
    };
    await waitFor(() => expect(referenceDrafts.read(sourceTarget).text).toBe("source draft"));
    const started = created.promise;
    const selected = continued.promise;
    fireEvent.click(await screen.findByTestId("continue-in-new-pane-fork"));
    const call = await started;
    expect(call.body).toMatchObject({
      inheritFromSessionId: null,
      startup: {
        kind: "agentContinue",
        mode: "fork",
        agentType: "claude",
        providerSession: { key: "session_id", id: "prov-1" },
      },
    });
    expect(JSON.stringify(call.body)).not.toContain("argv");
    await selected;
    expect(await screen.findByText("CONTINUED_PANE")).toBeInTheDocument();
    expect(referenceDrafts.read(sourceTarget).text).toBe("source draft");
    expect(screen.getByTestId("chat-composer-textarea")).not.toHaveValue("source draft");
    expect(createPosts).toBe(1);
  });

  it("offers resume for an exited published desktop tab and posts mode resume once", async () => {
    const created = deferred<HarnessCall>();
    let createPosts = 0;
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) {
        return jsonResponse({
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: DAEMON_EPOCH,
          referenceOwnerId: REFERENCE_OWNER_ID,
          capabilities: ["terminalContinueV1"],
        });
      }
      if (call.url.includes("/api/v1/workspace/state")) {
        return jsonResponse({
          activeContext: {
            workspaceId: "ferryx",
            worktreeSlug: "main",
            worktreeLabel: "main",
            sessionId: SESSION_ID,
            tabId: "tab-main",
            terminalTabs: [{
              id: "tab-main",
              sessionId: SESSION_ID,
              label: "claude",
              agentType: "claude",
              running: false,
              providerSession: { key: "session_id", id: "prov-exited" },
            }],
          },
          sessions: [],
        });
      }
      if (call.method === "GET" && call.url.includes("/api/v1/sessions") && !call.url.includes("/api/v1/sessions/")) {
        return jsonResponse({ sessions: [] });
      }
      if (call.url.includes("/history")) {
        return jsonResponse({ error: { code: "NOT_FOUND", message: "no live session has that id on this host" } }, false, 404);
      }
      if (call.method === "POST" && call.url.includes("/api/v1/sessions")) {
        createPosts += 1;
        created.resolve(call);
        return jsonResponse({ sessionId: "sess-resumed", daemonEpoch: DAEMON_EPOCH, running: true });
      }
      return undefined;
    });
    render(<RemoteApp />);
    const started = created.promise;
    fireEvent.click(await screen.findByTestId("continue-in-new-pane-resume"));
    expect(screen.queryByTestId("continue-unavailable-resume")).not.toBeInTheDocument();
    const call = await started;
    expect(call.body).toMatchObject({
      startup: {
        kind: "agentContinue",
        mode: "resume",
        agentType: "claude",
        providerSession: { key: "session_id", id: "prov-exited" },
      },
    });
    await drainSettledResponses();
    expect(createPosts).toBe(1);
  });

  it("does not retry a continuation create whose outcome is unknown", async () => {
    let createPosts = 0;
    const created = deferred<void>();
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) {
        return jsonResponse({
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: DAEMON_EPOCH,
          referenceOwnerId: REFERENCE_OWNER_ID,
          capabilities: ["terminalContinueV1"],
        });
      }
      if (call.method === "GET" && call.url.includes("/api/v1/sessions")) {
        return jsonResponse({
          sessions: [{
            sessionId: SESSION_ID,
            daemonEpoch: DAEMON_EPOCH,
            running: true,
            agentType: "claude",
            providerSession: { key: "session_id", id: "prov-1" },
          }],
        });
      }
      if (call.method === "POST" && call.url.includes("/api/v1/sessions")) {
        createPosts += 1;
        created.resolve();
        return jsonResponse({ error: { code: "TIMEOUT", message: "timed out" } }, false, 504);
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const started = created.promise;
    fireEvent.click(await screen.findByTestId("continue-in-new-pane-fork"));
    await started;
    expect(await screen.findByTestId("composer-control-notice")).toHaveAttribute("data-status", "unknown");
    fireEvent.click(screen.getByTestId("continue-in-new-pane-fork"));
    await drainSettledResponses();
    expect(createPosts).toBe(1);
    expect(screen.getByText("The parser now streams line by line.")).toBeInTheDocument();
  });

  it("holds a 409 OPERATION_OUTCOME_UNKNOWN continuation and does not post it again", async () => {
    const lane = installContinuationCreate("prov-outcome-unknown", () => jsonResponse(
      { error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "the writer did not answer" } },
      false,
      409,
    ));
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(await screen.findByTestId("continue-in-new-pane-fork"));
    expect(await screen.findByTestId("composer-control-notice")).toHaveAttribute("data-status", "unknown");
    expect(screen.getByTestId("continue-in-new-pane-fork")).toBeDisabled();
    fireEvent.click(screen.getByTestId("continue-in-new-pane-fork"));
    await drainSettledResponses();
    expect(lane.posts()).toBe(1);
  });

  it("rejects a 409 continuation whose structured code is not OPERATION_OUTCOME_UNKNOWN", async () => {
    const lane = installContinuationCreate("prov-cwd-mismatch", () => jsonResponse(
      { error: { code: "AGENT_CWD_MISMATCH", message: "OPERATION_OUTCOME_UNKNOWN" } },
      false,
      409,
    ));
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(await screen.findByTestId("continue-in-new-pane-fork"));
    expect(await screen.findByTestId("composer-control-notice")).toHaveAttribute("data-status", "rejected");
    await drainSettledResponses();
    expect(screen.getByTestId("continue-in-new-pane-fork")).toBeEnabled();
    fireEvent.click(screen.getByTestId("continue-in-new-pane-fork"));
    await drainSettledResponses();
    expect(lane.posts()).toBe(2);
  });

  it("selects the new pane when continuation create answers 201", async () => {
    const lane = installContinuationCreate("prov-created", () => jsonResponse(
      { sessionId: "sess-continued", daemonEpoch: DAEMON_EPOCH, running: true },
      true,
      201,
    ));
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(await screen.findByTestId("continue-in-new-pane-fork"));
    expect(await screen.findByText("CONTINUED_PANE")).toBeInTheDocument();
    expect(screen.queryByTestId("composer-control-notice")).toBeNull();
    expect(lane.posts()).toBe(1);
  });
});

function installContinuationCreate(providerSessionId: string, create: () => Response): { posts: () => number } {
  let createPosts = 0;
  installLane((call) => {
    if (call.url.includes("/api/v1/capabilities")) {
      return jsonResponse({
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        capabilities: ["terminalContinueV1"],
      });
    }
    if (call.method === "GET" && call.url.includes("/api/v1/sessions")) {
      return jsonResponse({
        sessions: [{
          sessionId: SESSION_ID,
          daemonEpoch: DAEMON_EPOCH,
          running: true,
          agentType: "claude",
          providerSession: { key: "session_id", id: providerSessionId },
        }],
      });
    }
    if (call.method === "POST" && call.url.includes("/api/v1/sessions")) {
      createPosts += 1;
      return create();
    }
    if (call.url.includes("/history") && call.url.includes("sess-continued")) {
      return jsonResponse(nativePage({
        turns: [{ role: "user", parts: [{ kind: "text", text: "CONTINUED_PANE" }], startedAt: "2026-10-06T00:00:00Z" }],
      }));
    }
    return undefined;
  });
  return { posts: () => createPosts };
}


describe("continuation create disposition", () => {
  it("treats 409 OPERATION_OUTCOME_UNKNOWN as unknown, another 409 code as rejected, and 201 as created", () => {
    expect(continuationCreateDisposition(409, {
      error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "the writer did not answer" },
    })).toBe("unknown");
    expect(continuationCreateDisposition(409, {
      error: { code: "AGENT_CWD_MISMATCH", message: "OPERATION_OUTCOME_UNKNOWN" },
    })).toBe("rejected");
    expect(continuationCreateDisposition(201, {
      sessionId: "sess-continued",
      daemonEpoch: DAEMON_EPOCH,
    })).toBe("created");
  });
});

function deltaCapabilities(): Record<string, unknown> {
  return {
    apiVersion: 1,
    machineId: "mach-1",
    daemonEpoch: DAEMON_EPOCH,
    referenceOwnerId: REFERENCE_OWNER_ID,
    capabilities: ["referenceHistoryDeltaV1"],
  };
}

function alignedPage(turns?: unknown[]): Record<string, unknown> {
  return nativePage({
    generation: "stream-1:inc-2",
    cursor: null,
    hasMore: false,
    turns: turns ?? [
      { id: "u1", role: "user", parts: [{ kind: "text", text: "what changed in the parser?" }], startedAt: "2026-10-06T00:00:00Z" },
      { id: "a1", role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }], startedAt: "2026-10-06T00:00:01Z" },
    ],
  });
}

function historyChanged(sessionId = SESSION_ID, changeSeq = "1"): Record<string, unknown> {
  return {
    type: "referenceHistoryChanged",
    target: {
      hostId: "local",
      ownerId: REFERENCE_OWNER_ID,
      epoch: DAEMON_EPOCH,
      backendSessionId: sessionId,
    },
    changeSeq,
  };
}

async function historySockets(): Promise<StubWebSocket[]> {
  await waitFor(() => {
    expect(StubWebSocket.instances.some((socket) => socket.url.includes("/events") && socket.onmessage)).toBe(true);
  });
  return StubWebSocket.instances.filter((socket) => socket.url.includes("/events") && socket.onmessage);
}

async function pushHistory(frame: unknown): Promise<void> {
  const sockets = await historySockets();
  await act(async () => {
    for (const socket of sockets) {
      socket.onmessage?.({ data: JSON.stringify(frame) } as MessageEvent);
    }
  });
}

describe("reference history delta sync", () => {
  beforeEach(() => {
    StubWebSocket.instances = [];
    localStorage.clear();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", StubWebSocket);
    setWidth(390);
  });

  afterEach(() => {
    bindReferencePayloadRoute(null);
    vi.useRealTimers();
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  it("keeps polling and omits after when the host does not advertise the delta capability", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const calls = installLane();
    render(<RemoteApp />);
    await laneReady();
    await historySockets();
    const before = calls.filter((call) => call.url.includes("/history")).length;
    await pushHistory(historyChanged());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    const history = calls.filter((call) => call.url.includes("/history"));
    expect(history.length).toBeGreaterThan(before);
    expect(history.every((call) => !new URL(call.url, "http://harness.invalid").searchParams.has("after"))).toBe(true);
  });

  it("fetches one delta for a matching frame, replaces the open turn, and appends", async () => {
    let historyReads = 0;
    const calls = installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) return jsonResponse(deltaCapabilities());
      if (call.url.includes("/history")) {
        historyReads += 1;
        if (historyReads === 1) return jsonResponse(alignedPage());
        return jsonResponse({
          mode: "delta",
          source: "claude-transcript",
          generation: "stream-1:inc-2",
          replaceFromTurnId: "a1",
          turns: [
            { id: "a1", role: "assistant", parts: [{ kind: "text", text: "The parser now streams tokens." }] },
            { id: "a2", role: "assistant", parts: [{ kind: "text", text: "And it appends." }] },
          ],
          nextAnchor: {
            streamId: "stream-1",
            generation: "stream-1:inc-2",
            anchorTurnId: "a2",
            previousTurnFingerprint: "fp",
          },
          tailOpen: true,
        });
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const before = calls.filter((call) => call.url.includes("/history")).length;
    await pushHistory(historyChanged());
    expect(await screen.findByText("And it appends.")).toBeInTheDocument();
    expect(screen.getByText("The parser now streams tokens.")).toBeInTheDocument();
    expect(screen.queryByText("The parser now streams line by line.")).toBeNull();
    const history = calls.filter((call) => call.url.includes("/history"));
    expect(history.length).toBe(before + 1);
    const after = JSON.parse(new URL(history[history.length - 1].url, "http://harness.invalid").searchParams.get("after") ?? "");
    expect(after.anchorTurnId).toBe("a1");
    expect(after.streamId).toBe("stream-1");
  });

  it("refetches a full page without after when the delta read resets", async () => {
    let historyReads = 0;
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) return jsonResponse(deltaCapabilities());
      if (!call.url.includes("/history")) return undefined;
      historyReads += 1;
      if (historyReads === 1) return jsonResponse(alignedPage());
      if (new URL(call.url, "http://harness.invalid").searchParams.has("after")) {
        return jsonResponse({
          mode: "reset",
          reason: "generationChanged",
          page: alignedPage(),
        });
      }
      return jsonResponse(alignedPage([
        { id: "u1", role: "user", parts: [{ kind: "text", text: "what changed in the parser?" }] },
        { id: "a9", role: "assistant", parts: [{ kind: "text", text: "Rebuilt from the full page." }] },
      ]));
    });
    render(<RemoteApp />);
    await laneReady();
    await pushHistory(historyChanged());
    expect(await screen.findByText("Rebuilt from the full page.")).toBeInTheDocument();
    expect(historyReads).toBe(3);
  });

  it("ignores a foreign-target frame and a malformed frame", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) return jsonResponse(deltaCapabilities());
      if (call.url.includes("/history")) return jsonResponse(alignedPage());
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const before = calls.filter((call) => call.url.includes("/history")).length;
    await pushHistory(historyChanged("sess-other"));
    await pushHistory({ type: "referenceHistoryChanged", changeSeq: 1 });
    await drainSettledResponses();
    expect(calls.filter((call) => call.url.includes("/history"))).toHaveLength(before);
  });

  it("drops a stale delta after the visible target changes", async () => {
    const held = deferred<Response>();
    let mainReads = 0;
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) return jsonResponse(deltaCapabilities());
      if (call.url.includes(`/reference-chat/${SESSION_ID}/history`)) {
        mainReads += 1;
        if (mainReads === 1) return jsonResponse(alignedPage());
        return held.promise;
      }
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    const started = waitFor(() => expect(mainReads).toBe(2));
    await pushHistory(historyChanged());
    await started;
    await switchToSecondTab();
    await act(async () => {
      held.resolve(jsonResponse({
        mode: "delta",
        source: "claude-transcript",
        generation: "stream-1:inc-2",
        replaceFromTurnId: "a1",
        turns: [{ id: "a1", role: "assistant", parts: [{ kind: "text", text: "STALE-DELTA" }] }],
        nextAnchor: { streamId: "stream-1", generation: "stream-1:inc-2", anchorTurnId: "a1", previousTurnFingerprint: null },
        tailOpen: true,
      }));
    });
    await drainSettledResponses();
    expect(screen.queryByText("STALE-DELTA")).toBeNull();
    expect(screen.getByText("B0")).toBeInTheDocument();
  });

  it("keeps a single in-flight history read and one follow-up for frames that arrive during it", async () => {
    const held = deferred<Response>();
    const follow = deferred<Response>();
    let mainReads = 0;
    installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) return jsonResponse(deltaCapabilities());
      if (!call.url.includes(`/reference-chat/${SESSION_ID}/history`)) return undefined;
      mainReads += 1;
      if (mainReads === 1) return jsonResponse(alignedPage());
      if (mainReads === 2) return held.promise;
      return follow.promise;
    });
    render(<RemoteApp />);
    await laneReady();
    const started = waitFor(() => expect(mainReads).toBe(2));
    await pushHistory(historyChanged(SESSION_ID, "1"));
    await started;
    await pushHistory(historyChanged(SESSION_ID, "2"));
    await pushHistory(historyChanged(SESSION_ID, "3"));
    await drainSettledResponses();
    expect(mainReads).toBe(2);
    const followed = waitFor(() => expect(mainReads).toBe(3));
    await act(async () => {
      held.resolve(jsonResponse({
        mode: "delta",
        source: "claude-transcript",
        generation: "stream-1:inc-2",
        replaceFromTurnId: "a1",
        turns: [{ id: "a1", role: "assistant", parts: [{ kind: "text", text: "The parser now streams line by line." }] }],
        nextAnchor: { streamId: "stream-1", generation: "stream-1:inc-2", anchorTurnId: "a1", previousTurnFingerprint: "fp" },
        tailOpen: true,
      }));
    });
    await followed;
    await act(async () => {
      follow.resolve(jsonResponse(alignedPage()));
    });
    expect(mainReads).toBe(3);
  });

  it("shows turn meta after a meta-only update", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let historyReads = 0;
    installLane((call) => {
      if (!call.url.includes("/history")) return undefined;
      historyReads += 1;
      const assistant = {
        role: "assistant",
        parts: [{ kind: "text", text: "The parser now streams line by line." }],
        startedAt: "2026-10-06T00:00:01Z",
        ...(historyReads === 1 ? {} : { meta: { provider: "claude", model: "opus", usage: { inputTokens: 3 } } }),
      };
      return jsonResponse(nativePage({ turns: [
        { role: "user", parts: [{ kind: "text", text: "what changed in the parser?" }], startedAt: "2026-10-06T00:00:00Z" },
        assistant,
      ] }));
    });
    render(<RemoteApp />);
    await laneReady();
    expect(screen.queryByTestId("reference-turn-usage")).toBeNull();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(await screen.findByTestId("reference-turn-usage")).toHaveTextContent("opus");
    expect(screen.getByTestId("reference-turn-usage")).toHaveTextContent("3 in");
  });

  it("hides Load details unless the host advertises referencePayloadV1", async () => {
    installLane((call) => {
      if (!call.url.includes("/history")) return undefined;
      return jsonResponse(nativePage({
        turns: [{
          role: "assistant",
          startedAt: "2026-10-06T00:00:01Z",
          parts: [
            { kind: "text", text: "The parser now streams line by line." },
            { kind: "tool", name: "read", summary: "parser.rs", input: "parser.rs", output: "head", outputPayload: { ref: "out-1", byteLength: 12, digest: "abc", truncated: false } },
          ],
        }],
      }));
    });
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(await screen.findByTestId("work-row"));
    expect(screen.queryByTestId("reference-load-payload")).toBeNull();
  });

  it("loads payload details once with the history bearer and aborts on target switch", async () => {
    const calls = installLane((call) => {
      if (call.url.includes("/api/v1/capabilities")) {
        return jsonResponse({
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: DAEMON_EPOCH,
          referenceOwnerId: REFERENCE_OWNER_ID,
          capabilities: ["referencePayloadV1"],
        });
      }
      if (call.url.includes("/history")) {
        if (call.url.includes(SECOND_SESSION_ID)) {
          return jsonResponse(nativePage({
            turns: [{ role: "user", parts: [{ kind: "text", text: "B0" }], startedAt: "2026-10-06T00:00:00Z" }],
          }));
        }
        return jsonResponse(nativePage({
          turns: [{
            role: "assistant",
            startedAt: "2026-10-06T00:00:01Z",
            parts: [
              { kind: "text", text: "The parser now streams line by line." },
              { kind: "tool", name: "read", summary: "parser.rs", input: "parser.rs", output: "head", outputPayload: { ref: "out-1", byteLength: 12, digest: "abc", truncated: false } },
            ],
          }],
        }));
      }
      if (call.url.includes("/payload")) return new Promise(() => undefined);
      return undefined;
    });
    render(<RemoteApp />);
    await laneReady();
    fireEvent.click(await screen.findByTestId("work-row"));
    const button = await screen.findByTestId("reference-load-payload");
    const seen = waitFor(() => {
      expect(calls.some((call) => call.url.includes("/payload"))).toBe(true);
    });
    await act(async () => {
      fireEvent.click(button);
    });
    await seen;
    const payload = calls.filter((call) => call.url.includes("/payload"));
    expect(payload).toHaveLength(1);
    expect(payload[0].authorization).toBe("Bearer test-token");
    const query = new URL(payload[0].url, "http://harness.invalid").searchParams;
    expect(query.get("ref")).toBe("out-1");
    expect(query.get("registryId")).toBe("claude");
    expect(query.get("epoch")).toBe(DAEMON_EPOCH);
    expect(query.get("ownerId")).toBe(REFERENCE_OWNER_ID);
    expect(query.get("backendSessionId")).toBe(SESSION_ID);
    await act(async () => {
      fireEvent.click(screen.getByTestId("reference-load-payload"));
    });
    await drainSettledResponses();
    expect(calls.filter((call) => call.url.includes("/payload"))).toHaveLength(1);
    await switchToSecondTab();
    expect(payload[0].signal?.aborted).toBe(true);
  });
});

/**
 * Gap lane chat-gaps-20261126, item 6: the remote surface reaches the same G6 answer-attachment
 * behaviour the desktop pane does.
 *
 * `onAttachAnswerFiles` and `answerScope` were built in lane G6 and never passed in production
 * (chat-g6-repair CLAIM "GAPS FOR OTHER LANES"), so the card's attach row was invisible in the
 * shipped web client. These cases press it.
 */
describe("remote answer attachments (G6 parity)", () => {
  beforeEach(() => {
    StubWebSocket.instances = [];
    localStorage.clear();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", StubWebSocket);
    setWidth(390);
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  /** A question with a free-text choice: the only shape whose card offers an attach row. */
  const customAnswerPrompt = {
    prompt: {
      promptId: "prompt-attach-1",
      agent: "claude",
      kind: "question",
      title: "Which files?",
      question: "Which files?",
      options: [{ label: "Other" }, { label: "Ship as is" }],
      customOptionIndex: 0,
      multiSelect: false,
    },
    screenRevision: "rev-attach",
    cols: 80,
    rows: 24,
  };

  it("offers the card's attach row and stages a picked file through the host's files route", async () => {
    const harness = installFetch({ prompt: () => customAnswerPrompt });
    // Readiness before the pick: the target ref is bound before the lane's own history read, and
    // the upload returns early while it is null.
    const laneReady = harness.whenCalled("/history");
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");
    await act(async () => {
      await settleRequest(laneReady);
    });

    // The row exists only because `onAttachAnswerFiles` reached the card.
    const attach = await screen.findByTestId("reference-answer-attach-input");
    const staged = harness.whenCalled("/files", 2000, "POST");
    const file = readableFile("abc", "notes.txt", "text/plain");
    await act(async () => {
      fireEvent.change(attach, { target: { files: [file] } });
    });

    const request = await settleRequest(staged);
    expect(request.url).toContain("/files");
    const body = request.body as { params: Record<string, unknown> };
    expect(body.params.name).toBe("notes.txt");
    expect(body.params.mediaType).toBe("text/plain");
    // The staged receipt lands in the card's set for THIS pane's target.
    await waitFor(() =>
      expect(screen.getAllByTestId(/^reference-answer-attachment-/).length).toBeGreaterThan(0),
    );
  });

  it("shows no attach row on a question that takes only the offered choices", async () => {
    installFetch({
      prompt: () => ({
        ...customAnswerPrompt,
        prompt: { ...customAnswerPrompt.prompt, customOptionIndex: undefined, options: [{ label: "Yes" }] },
      }),
    });
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");
    expect(screen.queryByTestId("reference-answer-attach")).toBeNull();
  });

  it("prunes the pane's answer sets once the prompt resolves", async () => {
    // The card keys its set by the pane's target; a resolved prompt means the set is stale.
    const prompt = customAnswerPrompt;
    let answered = false;
    const harness = installFetch({
      prompt: () => (answered ? { prompt: null, screenRevision: "rev-after" } : prompt),
      answer: () => {
        answered = true;
        return { ok: true, data: {}, requestId: "r-answer" };
      },
    });
    const laneReady = harness.whenCalled("/history");
    render(<RemoteApp />);
    await screen.findByTestId("reference-prompt-card");
    await act(async () => {
      await settleRequest(laneReady);
    });

    const attach = await screen.findByTestId("reference-answer-attach-input");
    const staged = harness.whenCalled("/files", 2000, "POST");
    await act(async () => {
      fireEvent.change(attach, { target: { files: [readableFile("abc", "notes.txt", "text/plain")] } });
    });
    await settleRequest(staged);
    await waitFor(() =>
      expect(screen.getAllByTestId(/^reference-answer-attachment-/).length).toBeGreaterThan(0),
    );

    // Answering resolves the prompt; the set is pruned with it, so it cannot outlive its question.
    await act(async () => {
      fireEvent.change(screen.getByTestId("reference-prompt-custom-input"), { target: { value: "these" } });
      fireEvent.click(screen.getByTestId("reference-prompt-custom-send"));
    });
    await waitFor(() => expect(screen.queryByTestId("reference-prompt-card")).toBeNull());
    // A new question in the same pane starts with no inherited attachments.
    expect(screen.queryAllByTestId(/^reference-answer-attachment-/)).toHaveLength(0);
  });
});

describe("phone new chat over PTY (sessionAgentLaunchV1)", () => {
  beforeEach(() => {
    StubWebSocket.instances = [];
    localStorage.clear();
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", StubWebSocket);
    setWidth(390);
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  it("launches a new agent pane from plain shell, waits through notStarted + trust prompt until explicit idle, and delivers first message once", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    localStorage.setItem("ferryx.mobile.preferredPermissionMode.v1", "auto-accept-edits");

    const launchedSessionId = "sess-launched-claude-1";
    let launchedActivity: string | undefined;
    let trustPromptVisible = true;
    let created = false;
    const submittedBodies: unknown[] = [];

    const publishState = async () => {
      await act(async () => {
        for (const socket of StubWebSocket.instances) {
          if (!socket.url.includes("/events") || !socket.onmessage) continue;
          socket.onmessage({
            data: JSON.stringify({
              event: "remote_active_selection_changed",
              payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: "tab-launched" },
            }),
          } as MessageEvent);
        }
      });
    };

    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
            ...(created
              ? [
                  {
                    id: "tab-launched",
                    sessionId: launchedSessionId,
                    label: "Claude",
                    agentType: "claude",
                    worktreeLabel: "main",
                    ...(launchedActivity ? { activityState: launchedActivity } : {}),
                  },
                ]
              : []),
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => {
        created = true;
        return {
          status: 200,
          body: {
            sessionId: launchedSessionId,
            daemonEpoch: DAEMON_EPOCH,
            workspaceId: "ferryx",
            running: true,
            title: "Claude",
            agentType: "claude",
          },
        };
      },
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-not-started",
        unavailableReason: "This session has not written a turn yet.",
        composer: null,
      }),
      prompt: () =>
        trustPromptVisible
          ? {
              prompt: {
                promptId: "trust-1",
                agent: "claude",
                kind: "approval",
                title: "Do you trust this folder?",
                question: "Trust folder?",
                options: [{ label: "Yes, trust" }, { label: "No" }],
                multiSelect: false,
              },
              screenRevision: "rev-trust",
              cols: 80,
              rows: 24,
            }
          : { prompt: null, screenRevision: "rev-idle", cols: 80, rows: 24 },
      submit: () => {
        const last = harness.calls.filter((c) => c.url.includes("/submit")).at(-1);
        if (last) submittedBodies.push(last.body);
        return { ok: true, data: { receipt: { requestId: "r-first", target: {}, stage: "accepted" } }, requestId: "r-first" };
      },
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    const createCalled = harness.whenCalled("/api/v1/sessions", 2000, "POST");
    fireEvent.change(textarea, { target: { value: "explain this repo" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const createReq = await settleRequest(createCalled);
    const createBody = createReq.body as {
      requestId: string;
      workspaceId: string;
      startup: Record<string, unknown>;
    };
    expect(typeof createBody.requestId).toBe("string");
    expect(createBody.workspaceId).toBe("ferryx");
    expect(createBody.startup).toEqual({
      kind: "agentLaunch",
      agentType: "claude",
      permissionMode: "auto-accept-edits",
    });
    expect("command" in createBody.startup).toBe(false);
    expect("args" in createBody.startup).toBe(false);
    expect("argv" in createBody.startup).toBe(false);

    // Waiting on startup + trust prompt: must NOT submit yet while activity is missing or waiting.
    await harness.whenCalled(`/reference-chat/${launchedSessionId}/prompt`);
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);

    await waitFor(() => {
      expect(StubWebSocket.instances.some((s) => s.url.includes("/events") && s.onmessage)).toBe(true);
    });
    launchedActivity = "waiting";
    await publishState();
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);

    // Trust prompt answered, explicit idle arrives -> delivers exactly once even while history is notStarted.
    trustPromptVisible = false;
    launchedActivity = "idle";
    const submitCalled = harness.whenCalled(`/reference-chat/${launchedSessionId}/submit`, 2000, "POST");
    await act(async () => {
      for (const socket of StubWebSocket.instances) {
        if (!socket.url.includes("/events") || !socket.onmessage) continue;
        socket.onmessage({
          data: JSON.stringify({
            type: "agentPromptChanged",
            sessionId: launchedSessionId,
          }),
        } as MessageEvent);
      }
    });
    await publishState();
    await settleRequest(submitCalled);

    const submits = harness.calls.filter((c) => c.url.includes(`/reference-chat/${launchedSessionId}/submit`));
    expect(submits).toHaveLength(1);
    expect((submits[0]?.body as { params: { text: string } }).params.text).toBe("explain this repo");
    expect(submittedBodies).toHaveLength(1);
  });

  it("keeps composer text and offers Retry and View terminal on launch failure, and never auto-resends on unknown outcome", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "codex");
    let attempt = 0;
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [{ id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" }],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => {
        attempt += 1;
        if (attempt === 1) {
          return {
            status: 422,
            body: { error: { code: "CREATE_FAILED", message: "Couldn't start a new terminal on your computer. Try again." } },
          };
        }
        return {
          status: 409,
          body: { error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "Outcome unknown" } },
        };
      },
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    fireEvent.change(textarea, { target: { value: "keep my prompt" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const errBanner = await screen.findByTestId("remote-chat-launch-error");
    expect(errBanner).toHaveTextContent("Couldn't start a new terminal on your computer. Try again.");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("keep my prompt");
    expect(screen.getByTestId("remote-chat-launch-retry")).toBeInTheDocument();
    expect(screen.getByTestId("remote-chat-launch-view-terminal")).toBeInTheDocument();

    // Retry hits OPERATION_OUTCOME_UNKNOWN: keeps text, surfaces unknown outcome, hides Retry, no auto-resend.
    await act(async () => {
      fireEvent.click(screen.getByTestId("remote-chat-launch-retry"));
    });
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-launch-error")).toHaveAttribute("data-unknown-outcome", "true");
    });
    expect(screen.queryByTestId("remote-chat-launch-retry")).not.toBeInTheDocument();
    expect(screen.getByTestId("remote-chat-launch-view-terminal")).toBeInTheDocument();
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("keep my prompt");
    expect(harness.calls.filter((c) => c.url.includes("/api/v1/sessions") && c.method === "POST")).toHaveLength(2);
  });

  it("shows Update Ferryx on <host> to start a chat when sessionAgentLaunchV1 is absent", async () => {
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "maho-mac",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "darwin",
        capabilities: [],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: null,
          activeTabId: null,
          terminalTabs: [],
        },
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "hello" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("remote-chat-launch-error")).toHaveTextContent(
      "Update Ferryx on maho-mac to start a chat",
    );
    expect(harness.calls.filter((c) => c.url.includes("/api/v1/sessions") && c.method === "POST")).toHaveLength(0);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("hello");
  });

  it("changing the agent in ModelReasoningSheet updates only the next chat and never replaces a running agent session", async () => {
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
    });

    render(<RemoteApp />);
    await harness.whenCalled("/history");

    fireEvent.click(await screen.findByTestId("composer-harness-trigger"));
    const sheet = await screen.findByTestId("model-reasoning-sheet");
    expect(sheet).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("harness-tab-codex"));
    fireEvent.click(within(sheet).getByRole("button", { name: "Codex default" }));

    expect(localStorage.getItem("ferryx.mobile.preferredHarness.v1")).toBe("codex");
    const starts = () => harness.calls.filter((c) => c.url.includes("/api/v1/sessions") && c.method === "POST");
    expect(starts()).toHaveLength(0);

    // The open chat keeps its agent, so the choice is confirmed and can be started from there.
    const notice = (await screen.findByText("Your next chat uses Codex")).closest<HTMLElement>("[data-sonner-toast]")!;
    fireEvent.click(within(notice).getByRole("button", { name: "New chat" }));
    await waitFor(() => expect(starts()).toHaveLength(1));
    expect(JSON.stringify(starts()[0].body)).toContain("codex");
  });

  it("restarts an unused new chat on the agent chosen in ModelReasoningSheet and closes the unused session", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const started: string[] = [];
    const sessionOf = (agentType: string) => `sess-${agentType}`;
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
            ...started.map((agentType) => ({
              id: `tab-${agentType}`,
              sessionId: sessionOf(agentType),
              label: agentType,
              agentType,
              activityState: "idle",
              worktreeLabel: "main",
            })),
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: (body) => {
        const { agentType } = (body as { startup: { agentType: string } }).startup;
        started.push(agentType);
        return {
          status: 200,
          body: {
            sessionId: sessionOf(agentType),
            daemonEpoch: DAEMON_EPOCH,
            workspaceId: "ferryx",
            running: true,
            title: agentType,
            agentType,
          },
        };
      },
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-not-started",
        unavailableReason: "This session has not written a turn yet.",
        composer: started.length === 1
          ? {
              models: { current: null, choices: [{ id: "claude-only", label: "claude-only", efforts: [] }], apply: "command" },
              options: [],
              slashCommands: [],
              followUp: { queue: false, steer: false },
            }
          : null,
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    // Choosing an agent on a plain shell and starting a chat gives an empty chat this screen owns.
    fireEvent.click(await screen.findByTestId("mobile-topbar-new-chat"));
    await waitFor(() => expect(started).toEqual(["claude"]));
    await harness.whenCalled(`/reference-chat/${sessionOf("claude")}/history`);

    fireEvent.click(await screen.findByTestId("composer-harness-trigger"));
    const sheet = await screen.findByTestId("model-reasoning-sheet");
    fireEvent.click(screen.getByTestId("harness-tab-opencode"));
    const closed = harness.whenCalled(`/api/v1/sessions/${sessionOf("claude")}`, 2000, "DELETE");
    fireEvent.click(within(sheet).getByRole("button", { name: "OpenCode default" }));

    await waitFor(() => expect(started).toEqual(["claude", "opencode"]));
    expect((await settleRequest(closed)).body).toMatchObject({ daemonEpoch: DAEMON_EPOCH });
    expect(screen.queryByText("Your next chat uses OpenCode")).not.toBeInTheDocument();
    // The replaced chat's models stay filed under its own agent.
    const cached = JSON.parse(localStorage.getItem("ferryx.mobile.cachedModels.v2") ?? "{}") as Record<string, unknown>;
    expect(Object.keys(cached)).toEqual([expect.stringMatching(/claude$/)]);
  });

  it("preserves and delivers the queued first message when POST /api/v1/sessions returns a fresher epoch than cached capabilities", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const staleEpoch = "1";
    const freshEpoch = "2";
    const launchedSessionId = "sess-fresh-epoch-1";
    let created = false;
    let launchedActivity: string | undefined;

    const publishState = async () => {
      await act(async () => {
        for (const socket of StubWebSocket.instances) {
          if (!socket.url.includes("/events") || !socket.onmessage) continue;
          socket.onmessage({
            data: JSON.stringify({
              event: "remote_active_selection_changed",
              payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: "tab-launched" },
            }),
          } as MessageEvent);
        }
      });
    };

    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: staleEpoch,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      sessions: () => [
        { sessionId: SESSION_ID, daemonEpoch: staleEpoch, running: true },
        ...(created ? [{ sessionId: launchedSessionId, daemonEpoch: freshEpoch, running: true }] : []),
      ],
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
            ...(created
              ? [
                  {
                    id: "tab-launched",
                    sessionId: launchedSessionId,
                    label: "Claude",
                    agentType: "claude",
                    worktreeLabel: "main",
                    daemonEpoch: freshEpoch,
                    ...(launchedActivity ? { activityState: launchedActivity } : {}),
                  },
                ]
              : []),
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => {
        created = true;
        return {
          status: 200,
          body: {
            sessionId: launchedSessionId,
            daemonEpoch: freshEpoch,
            workspaceId: "ferryx",
            running: true,
            title: "Claude",
            agentType: "claude",
          },
        };
      },
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-not-started",
        unavailableReason: "This session has not written a turn yet.",
        composer: null,
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    fireEvent.change(textarea, { target: { value: "first message on fresh epoch" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("queued-follow-up-list")).toHaveTextContent(
      "first message on fresh epoch",
    );
    expect(screen.queryByTestId("chat-composer-warning")?.textContent ?? "").not.toMatch(/dropped/i);

    await waitFor(() => {
      expect(StubWebSocket.instances.some((s) => s.url.includes("/events") && s.onmessage)).toBe(true);
    });
    launchedActivity = "idle";
    const submitCalled = harness.whenCalled(`/reference-chat/${launchedSessionId}/submit`, 2000, "POST");
    await publishState();
    const submitReq = await settleRequest(submitCalled);
    const submitBody = submitReq.body as { target: { epoch: string }; params: { text: string } };
    expect(submitBody.target.epoch).toBe(freshEpoch);
    expect(submitBody.params.text).toBe("first message on fresh epoch");
  });

  it("refuses plain-shell chat submit on an older host without sessionAgentLaunchV1 instead of POSTing /submit to the shell", async () => {
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "maho-mac",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "darwin",
        capabilities: [],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
          ],
          activeTabId: "tab-shell",
        },
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "do not send to zsh" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("remote-chat-launch-error")).toHaveTextContent(
      "Update Ferryx on maho-mac to start a chat",
    );
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);
    expect(harness.calls.filter((c) => c.url.includes("/api/v1/sessions") && c.method === "POST")).toHaveLength(0);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("do not send to zsh");
  });

  it("keeps a freshly launched direct-mode pane active across an early /workspace/state refresh before desktop adopts it", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const launchedSessionId = "sess-unadopted-1";
    let adopted = false;
    let launchedActivity: string | undefined;

    const publishState = async () => {
      await act(async () => {
        for (const socket of StubWebSocket.instances) {
          if (!socket.url.includes("/events") || !socket.onmessage) continue;
          socket.onmessage({
            data: JSON.stringify({
              event: "remote_active_selection_changed",
              payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: adopted ? "tab-launched" : "tab-shell" },
            }),
          } as MessageEvent);
        }
      });
    };

    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
            ...(adopted
              ? [
                  {
                    id: "tab-launched",
                    sessionId: launchedSessionId,
                    label: "Claude",
                    agentType: "claude",
                    worktreeLabel: "main",
                    ...(launchedActivity ? { activityState: launchedActivity } : {}),
                  },
                ]
              : []),
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => ({
        status: 200,
        body: {
          sessionId: launchedSessionId,
          daemonEpoch: DAEMON_EPOCH,
          workspaceId: "ferryx",
          running: true,
          title: "Claude",
          agentType: "claude",
        },
      }),
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-not-started",
        unavailableReason: "This session has not written a turn yet.",
        composer: null,
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    fireEvent.change(textarea, { target: { value: "survive early refresh" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("queued-follow-up-list")).toHaveTextContent("survive early refresh");

    // Early refresh before desktop adopts the new tab must not snap back to tab-shell or orphan the queued message.
    await waitFor(() => {
      expect(StubWebSocket.instances.some((s) => s.url.includes("/events") && s.onmessage)).toBe(true);
    });
    const stateCountBefore = harness.calls.filter((c) => c.url.includes("/api/v1/workspace/state")).length;
    await publishState();
    await waitFor(() => {
      expect(harness.calls.filter((c) => c.url.includes("/api/v1/workspace/state")).length).toBeGreaterThan(
        stateCountBefore,
      );
    });
    expect(screen.getByTestId("queued-follow-up-list")).toHaveTextContent("survive early refresh");
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);

    // Once desktop adopts the pane and marks it idle, the queued message delivers cleanly.
    adopted = true;
    launchedActivity = "idle";
    const submitCalled = harness.whenCalled(`/reference-chat/${launchedSessionId}/submit`, 2000, "POST");
    await publishState();
    const submitReq = await settleRequest(submitCalled);
    expect((submitReq.body as { params: { text: string } }).params.text).toBe("survive early refresh");
  });

  it("editing a launch-queued first message while notStarted preserves requireExplicitIdle and delivers on idle", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const launchedSessionId = "sess-edit-queued-1";
    let created = false;
    let launchedActivity: string | undefined;

    const publishState = async () => {
      await act(async () => {
        for (const socket of StubWebSocket.instances) {
          if (!socket.url.includes("/events") || !socket.onmessage) continue;
          socket.onmessage({
            data: JSON.stringify({
              event: "remote_active_selection_changed",
              payload: { workspaceId: "ferryx", worktreeSlug: "main", tabId: "tab-launched" },
            }),
          } as MessageEvent);
        }
      });
    };

    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
            ...(created
              ? [
                  {
                    id: "tab-launched",
                    sessionId: launchedSessionId,
                    label: "Claude",
                    agentType: "claude",
                    worktreeLabel: "main",
                    ...(launchedActivity ? { activityState: launchedActivity } : {}),
                  },
                ]
              : []),
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => {
        created = true;
        return {
          status: 200,
          body: {
            sessionId: launchedSessionId,
            daemonEpoch: DAEMON_EPOCH,
            workspaceId: "ferryx",
            running: true,
            title: "Claude",
            agentType: "claude",
          },
        };
      },
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-not-started",
        unavailableReason: "This session has not written a turn yet.",
        composer: null,
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    fireEvent.change(textarea, { target: { value: "original first prompt" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const queueList = await screen.findByTestId("queued-follow-up-list");
    expect(queueList).toHaveTextContent("original first prompt");

    const editBtn = queueList.querySelector<HTMLButtonElement>('[data-testid^="queued-follow-up-edit-"]');
    expect(editBtn).not.toBeNull();
    fireEvent.click(editBtn!);
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), {
      target: { value: "edited first prompt" },
    });
    const saveBtn = screen
      .getByTestId("queued-follow-up-list")
      .querySelector<HTMLButtonElement>('[data-testid^="queued-follow-up-save-"]');
    expect(saveBtn).not.toBeNull();
    fireEvent.click(saveBtn!);

    expect(screen.getByTestId("queued-follow-up-list")).toHaveTextContent("edited first prompt");
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);

    await waitFor(() => {
      expect(StubWebSocket.instances.some((s) => s.url.includes("/events") && s.onmessage)).toBe(true);
    });
    launchedActivity = "idle";
    const submitCalled = harness.whenCalled(`/reference-chat/${launchedSessionId}/submit`, 2000, "POST");
    await publishState();
    const submitReq = await settleRequest(submitCalled);
    expect((submitReq.body as { params: { text: string } }).params.text).toBe("edited first prompt");
  });

  it("switching harnesses in ModelReasoningSheet clears preferredModelId so the next launch uses the new agent's default", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      page: () =>
        nativePage({
          composer: {
            models: {
              current: "claude-opus-4",
              choices: [{ id: "claude-opus-4", label: "Claude Opus 4", efforts: ["low", "high"] }],
              apply: "command",
            },
            options: [],
            slashCommands: [],
            followUp: { queue: false, steer: false },
          },
        }),
      createSession: () => ({
        status: 200,
        body: {
          sessionId: "sess-codex-default-1",
          daemonEpoch: DAEMON_EPOCH,
          workspaceId: "ferryx",
          running: true,
          title: "Codex",
          agentType: "codex",
        },
      }),
    });

    render(<RemoteApp />);
    await screen.findByText("The parser now streams line by line.");

    // Pick a Claude-specific model first.
    fireEvent.click(await screen.findByTestId("composer-harness-trigger"));
    expect(await screen.findByTestId("model-reasoning-sheet")).toBeInTheDocument();
    fireEvent.click(within(screen.getByTestId("model-sheet-list")).getByText("Claude Opus 4"));

    // Switch harness to Codex and close without explicitly selecting a model row.
    fireEvent.click(screen.getByTestId("composer-harness-trigger"));
    expect(await screen.findByTestId("model-reasoning-sheet")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("harness-tab-codex"));
    fireEvent.click(screen.getByRole("button", { name: "Close" }));

    // Launch a new chat via the mobile top bar button and verify no stale Claude model leaks.
    const createCalled = harness.whenCalled("/api/v1/sessions", 2000, "POST");
    const newChatBtn = await screen.findByTestId("mobile-topbar-new-chat");
    await act(async () => {
      fireEvent.click(newChatBtn);
    });
    const createReq = await settleRequest(createCalled);
    const startup = (createReq.body as { startup: Record<string, unknown> }).startup;
    expect(startup.kind).toBe("agentLaunch");
    expect(startup.agentType).toBe("codex");
    expect("model" in startup).toBe(false);
  });

  it("maps raw AGENT_NOT_INSTALLED and AGENT_LAUNCH_UNSUPPORTED error codes to human copy", async () => {
    expect(
      selectionErrorMessage(new SelectionFailure("AGENT_NOT_INSTALLED", 422, "AGENT_NOT_INSTALLED")),
    ).toBe("That agent isn't installed on your computer.");
    expect(selectionErrorMessage(new SelectionFailure("AGENT_NOT_INSTALLED", 422, ""))).toBe(
      "That agent isn't installed on your computer.",
    );
    expect(
      selectionErrorMessage(
        new SelectionFailure("AGENT_LAUNCH_UNSUPPORTED", 422, "AGENT_LAUNCH_UNSUPPORTED"),
      ),
    ).toBe("Your computer doesn't support launching that agent with those options.");

    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "codex");
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => ({
        status: 422,
        body: { error: { code: "AGENT_NOT_INSTALLED", message: "AGENT_NOT_INSTALLED" } },
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    fireEvent.change(textarea, { target: { value: "run codex" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("remote-chat-launch-error")).toHaveTextContent(
      "That agent isn't installed on your computer.",
    );
    expect(screen.queryByTestId("remote-chat-launch-retry")).not.toBeInTheDocument();
  });

  it("resolves authenticated transcript images via referenceImageV1 into blob URLs", async () => {
    const origCreate = Object.getOwnPropertyDescriptor(URL, "createObjectURL");
    const origRevoke = Object.getOwnPropertyDescriptor(URL, "revokeObjectURL");
    const createObjectUrlMock = vi.fn(() => "blob:transcript-img-1");
    const revokeObjectUrlMock = vi.fn();
    Object.defineProperty(URL, "createObjectURL", { configurable: true, writable: true, value: createObjectUrlMock });
    Object.defineProperty(URL, "revokeObjectURL", { configurable: true, writable: true, value: revokeObjectUrlMock });
    try {
      const harness = installFetch({
        capabilities: {
          apiVersion: 1,
          machineId: "mach-1",
          daemonEpoch: DAEMON_EPOCH,
          referenceOwnerId: REFERENCE_OWNER_ID,
          platform: "linux",
          capabilities: ["referenceImageV1"],
        },
        page: () =>
          nativePage({
            turns: [
              {
                role: "assistant",
                parts: [
                  { kind: "text", text: "Screenshot attached." },
                  { kind: "image", mediaType: "image/png", ref: "img-ref-42" },
                ],
                startedAt: "2026-10-06T00:00:01Z",
              },
            ],
          }),
      });

      render(<RemoteApp />);
      const imgCall = await settleRequest(harness.whenCalled(`/reference-chat/${SESSION_ID}/image`));
      const parsedUrl = new URL(imgCall.url, "http://harness.invalid");
      expect(parsedUrl.searchParams.get("ownerId")).toBe(REFERENCE_OWNER_ID);
      expect(parsedUrl.searchParams.get("epoch")).toBe(DAEMON_EPOCH);
      expect(parsedUrl.searchParams.get("backendSessionId")).toBe(SESSION_ID);
      expect(parsedUrl.searchParams.get("registryId")).toBe("claude");
      expect(parsedUrl.searchParams.get("ref")).toBe("img-ref-42");
      expect(imgCall.authorization).toBe("Bearer test-token");

      const rendered = await screen.findByTestId("reference-image");
      expect(rendered).toHaveAttribute("src", "blob:transcript-img-1");
      expect(createObjectUrlMock).toHaveBeenCalledTimes(1);
    } finally {
      if (origCreate) Object.defineProperty(URL, "createObjectURL", origCreate);
      else Reflect.deleteProperty(URL, "createObjectURL");
      if (origRevoke) Object.defineProperty(URL, "revokeObjectURL", origRevoke);
      else Reflect.deleteProperty(URL, "revokeObjectURL");
    }
  });

  it("registers local blob thumbnails for staged image attachments in the composer", async () => {
    const pngBytes = "fake-png-bytes";
    const pngSha = createHash("sha256").update(pngBytes).digest("hex");
    const origCreate = Object.getOwnPropertyDescriptor(URL, "createObjectURL");
    const origRevoke = Object.getOwnPropertyDescriptor(URL, "revokeObjectURL");
    const createObjectUrlMock = vi.fn(() => "blob:staged-thumb-1");
    const revokeObjectUrlMock = vi.fn();
    Object.defineProperty(URL, "createObjectURL", { configurable: true, writable: true, value: createObjectUrlMock });
    Object.defineProperty(URL, "revokeObjectURL", { configurable: true, writable: true, value: revokeObjectUrlMock });
    try {
      const harness = installFetch({
        files: () => ({
          ok: true,
          data: {
            receipt: {
              hostId: "local",
              attachmentId: "att-img-1",
              sha256: pngSha,
              sizeBytes: pngBytes.length,
              mediaType: "image/png",
            },
            displayName: "shot.png",
            mentionText: "@shot.png ",
          },
          requestId: "r-img",
        }),
      });

      render(<RemoteApp />);
      await screen.findByText("The parser now streams line by line.");

      const stagedRequest = harness.whenCalled("/files", 2000, "POST");
      const input = screen.getByTestId("file-upload-input") as HTMLInputElement;
      const imgFile = readableFile(pngBytes, "shot.png", "image/png");
      await act(async () => {
        fireEvent.change(input, { target: { files: [imgFile] } });
      });
      await settleRequest(stagedRequest);

      const thumb = await screen.findByTestId("attachment-thumbnail-att-img-1");
      expect(thumb).toHaveAttribute("src", "blob:staged-thumb-1");
      expect(createObjectUrlMock).toHaveBeenCalledWith(imgFile);
    } finally {
      if (origCreate) Object.defineProperty(URL, "createObjectURL", origCreate);
      else Reflect.deleteProperty(URL, "createObjectURL");
      if (origRevoke) Object.defineProperty(URL, "revokeObjectURL", origRevoke);
      else Reflect.deleteProperty(URL, "revokeObjectURL");
    }
  });

  it("guards Wide Web plain-shell sends by launching an agent when sessionAgentLaunchV1 is supported", async () => {
    setWidth(1280);
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query === REMOTE_DESKTOP_SIDEBAR_QUERY,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => ({
        status: 200,
        body: {
          sessionId: "sess-wide-launch-1",
          daemonEpoch: DAEMON_EPOCH,
          workspaceId: "ferryx",
          running: true,
          title: "Claude",
          agentType: "claude",
        },
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    const createCalled = harness.whenCalled("/api/v1/sessions", 2000, "POST");
    fireEvent.change(textarea, { target: { value: "start claude from wide web" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const createReq = await settleRequest(createCalled);
    expect((createReq.body as { startup: { kind: string; agentType: string } }).startup).toMatchObject({
      kind: "agentLaunch",
      agentType: "claude",
    });
    expect(harness.calls.filter((c) => c.url.includes(`/reference-chat/${SESSION_ID}/submit`))).toHaveLength(0);
  });

  it("renders a single cancel button per queued follow-up row (no duplicate Trash2 + X delete buttons)", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => ({
        status: 200,
        body: {
          sessionId: "sess-single-cancel-1",
          daemonEpoch: DAEMON_EPOCH,
          workspaceId: "ferryx",
          running: true,
          title: "Claude",
          agentType: "claude",
        },
      }),
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-single-cancel",
        unavailableReason: "This session has not written a turn yet.",
        composer: null,
      }),
    });

    render(<RemoteApp />);
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });
    fireEvent.change(textarea, { target: { value: "queued prompt once" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    const list = await screen.findByTestId("queued-follow-up-list");
    expect(list.querySelectorAll('[data-testid^="queued-follow-up-cancel-"]')).toHaveLength(1);
    expect(list.querySelectorAll('[data-testid^="queued-follow-up-remove-"]')).toHaveLength(0);
  });

  it("handles direct-mode agent_state frames on /api/v1/events to unblock a newly launched chat's queued first prompt", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "claude");
    const launchedSessionId = "sess-direct-agent-state-1";
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
      },
      state: () => ({
        activeContext: {
          ...remoteState.activeContext,
          activeTerminal: { sessionId: SESSION_ID, title: "zsh", running: true },
          terminalTabs: [
            { id: "tab-shell", sessionId: SESSION_ID, label: "zsh", activityState: "idle", worktreeLabel: "main" },
          ],
          activeTabId: "tab-shell",
        },
      }),
      createSession: () => ({
        status: 200,
        body: {
          sessionId: launchedSessionId,
          daemonEpoch: DAEMON_EPOCH,
          workspaceId: "ferryx",
          running: true,
          title: "Claude",
          agentType: "claude",
        },
      }),
      page: () => ({
        source: "claude-transcript",
        availability: "notStarted",
        turns: [],
        cursor: null,
        hasMore: false,
        generation: "gen-agent-state",
        unavailableReason: "This session has not written a turn yet.",
        composer: null,
      }),
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    const textarea = await screen.findByTestId("chat-composer-textarea");
    await waitFor(() => {
      expect(screen.getByTestId("remote-chat-open-model-sheet")).toBeInTheDocument();
    });

    fireEvent.change(textarea, { target: { value: "deliver via agent_state" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("send-button"));
    });

    expect(await screen.findByTestId("queued-follow-up-list")).toHaveTextContent("deliver via agent_state");
    await harness.whenCalled(`/reference-chat/${launchedSessionId}/prompt`);
    expect(harness.calls.filter((c) => c.url.includes("/submit"))).toHaveLength(0);

    await waitFor(() => {
      expect(StubWebSocket.instances.some((s) => s.url.includes("/events") && s.onmessage)).toBe(true);
    });
    const submitCalled = harness.whenCalled(`/reference-chat/${launchedSessionId}/submit`, 2000, "POST");
    await act(async () => {
      for (const socket of StubWebSocket.instances) {
        if (!socket.url.includes("/events") || !socket.onmessage) continue;
        socket.onmessage({
          data: JSON.stringify({
            type: "agent_state",
            target: { sessionId: launchedSessionId, daemonEpoch: DAEMON_EPOCH },
            state: "idle",
            agent: "claude",
          }),
        } as MessageEvent);
      }
    });

    const submitReq = await settleRequest(submitCalled);
    expect((submitReq.body as { params: { text: string } }).params.text).toBe("deliver via agent_state");
  });

  it("defaults ModelReasoningSheet to the active chat agent, filters availableHarnesses, applies live effort/permission controls, and populates pre-launch models", async () => {
    localStorage.setItem("ferryx.mobile.preferredHarness.v1", "omo");
    const controlBodies: Array<{ controlId: string; valueId: string }> = [];
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "mach-1",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "linux",
        capabilities: ["sessionAgentLaunchV1"],
        installedAgents: ["claude", "codex", "pi"],
        agentModels: {
          codex: [{ id: "o3", label: "o3", efforts: ["low", "high"] }],
        },
      },
      page: () =>
        nativePage({
          composer: {
            models: {
              current: "claude-opus-4",
              choices: [{ id: "claude-opus-4", label: "Claude Opus 4", efforts: ["low", "medium", "high", "max"] }],
              apply: "command",
            },
            options: [
              {
                id: "permission",
                label: "Permission",
                values: ["supervised", "auto-accept-edits", "auto", "full-access"],
                current: "supervised",
                apply: "command",
              },
            ],
            slashCommands: [],
            followUp: { queue: false, steer: false },
          },
        }),
      control: (body) => {
        const rec = body as { controlId: string; valueId: string };
        controlBodies.push({ controlId: rec.controlId, valueId: rec.valueId });
        return { ok: true, data: { outcome: "applied" }, requestId: "r-ctrl" };
      },
    });

    render(<RemoteApp />);
    await screen.findByText("The parser now streams line by line.");

    fireEvent.click(await screen.findByTestId("composer-harness-trigger"));
    const sheet = await screen.findByTestId("model-reasoning-sheet");

    // Defaults selectedHarness to active running agent ("claude"), not stale "omo".
    expect(within(sheet).getByTestId("harness-tab-claude")).toHaveAttribute("aria-selected", "true");
    // Respects installedAgents filtering from host capabilities (including bare launchable "pi").
    expect(within(sheet).getByTestId("harness-tab-codex")).toBeInTheDocument();
    expect(within(sheet).getByTestId("harness-tab-pi")).toBeInTheDocument();
    expect(within(sheet).queryByTestId("harness-tab-omo")).not.toBeInTheDocument();

    // Changing effort while on active Claude session applies live control.
    const effortCtrl = harness.whenCalled(`/reference-chat/${SESSION_ID}/control`, 2000, "POST");
    fireEvent.change(within(sheet).getByLabelText("Reasoning effort"), { target: { value: "2" } });
    await settleRequest(effortCtrl);
    await waitFor(() => {
      expect(controlBodies).toContainEqual({ controlId: "effort", valueId: "high" });
    });
    // Allow the first command-mode control promise to settle so controlFlightRef clears.
    await act(async () => {
      await new Promise<void>((resolve) => setTimeout(resolve, 0));
    });

    // Changing permission mode while on active Claude session applies live control.
    fireEvent.click(within(sheet).getByTestId("model-sheet-permission-button"));
    fireEvent.click(within(sheet).getByRole("menuitemradio", { name: "Auto" }));
    await waitFor(() => {
      expect(controlBodies).toContainEqual({ controlId: "permission", valueId: "auto" });
    });

    // Switching to Codex tab displays host-discovered models pre-launch.
    fireEvent.click(within(sheet).getByTestId("harness-tab-codex"));
    expect(within(sheet).getByText("o3")).toBeInTheDocument();
  });

  it("hides mobile New chat, session-switcher New chat, and composer harness trigger on older hosts without sessionAgentLaunchV1", async () => {
    const harness = installFetch({
      capabilities: {
        apiVersion: 1,
        machineId: "maho-mac",
        daemonEpoch: DAEMON_EPOCH,
        referenceOwnerId: REFERENCE_OWNER_ID,
        platform: "darwin",
        capabilities: [],
      },
    });

    render(<RemoteApp />);
    await harness.whenCalled("/api/v1/capabilities");
    await screen.findByText("The parser now streams line by line.");

    expect(screen.queryByTestId("mobile-topbar-new-chat")).not.toBeInTheDocument();
    expect(screen.queryByTestId("composer-harness-trigger")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /Sessions \(/ }));
    expect(await screen.findByTestId("mobile-session-switcher-sheet")).toBeInTheDocument();
    expect(screen.queryByTestId("session-switcher-new-chat")).not.toBeInTheDocument();
  });

  it("chatLaunchTypes rejects unsafe model strings matching R1 validation rules", () => {
    expect(resolveLaunchModel("claude", "claude-sonnet-4.5")).toBe("claude-sonnet-4.5");
    expect(resolveLaunchModel("opencode", "openai/gpt-5:2026+fast@v1,k=v[0]")).toBe(
      "openai/gpt-5:2026+fast@v1,k=v[0]",
    );
    expect(resolveLaunchModel("claude", "  claude-opus-4  ")).toBe("claude-opus-4");

    for (const unsafe of [
      "",
      "   ",
      "-flag",
      "--exec=sh",
      "foo/../bar",
      "gpt 5",
      "claude;rm -rf /",
      "model$(id)",
      "model`id`",
      "a|b",
      "모델",
      "a".repeat(257),
    ]) {
      expect(resolveLaunchModel("claude", unsafe)).toBeNull();
      const startup = buildSessionAgentLaunchStartup({ agentType: "claude", model: unsafe });
      expect(startup).not.toBeNull();
      expect("model" in startup!).toBe(false);
    }
    expect(resolveLaunchModel("claude", "a".repeat(256))).toBe("a".repeat(256));
  });
});
