import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  BrowserRouteError,
  ENGINE_INSTALL_FINISHED_EVENT,
  ENGINE_INSTALL_PROGRESS_EVENT,
  HEADLESS_BROWSER_CAPABILITY,
  canOpenBrowserView,
  closeHeadlessTab,
  isHeadlessBrowserId,
  normalizeTabUrl,
  parseBrowserRouteError,
  parseEngineInstallFrame,
  type HostRequest,
} from "./headlessBrowserApi";
import {
  INSTALL_STATUS_POLL_LIMIT,
  INSTALL_STATUS_POLL_MS,
  RemoteBrowserNewTab,
  RemoteBrowserNoTab,
  RemoteBrowserWorkspace,
} from "./RemoteBrowserWorkspace";

const MB = 1024 * 1024;

type HostCall = { path: string; init: RequestInit | undefined; respond: (response: Response) => void };

// The wait-for-request deadline runs on the real clock. Tests that drive the install poll switch
// to fake timers, and a deadline on the fake clock would expire as soon as they advance it past
// the deadline, before the poll they are waiting for had a chance to send its request.
const realSetTimeout = globalThis.setTimeout.bind(globalThis);
const realClearTimeout = globalThis.clearTimeout.bind(globalThis);

/** A host whose answers the test gives one request at a time, and whose events socket it drives. */
function fakeHost() {
  const calls: HostCall[] = [];
  const callListeners = new Set<() => void>();
  const request: HostRequest = (path, init) =>
    new Promise<Response>((resolve) => {
      calls.push({ path, init, respond: resolve });
      for (const listener of [...callListeners]) listener();
    });
  // Resolves when the index-th request is sent (event driven), bounded by a hard deadline.
  const nextCall = (index: number, timeoutMs = 2000): Promise<HostCall> => {
    if (calls[index]) return Promise.resolve(calls[index]);
    return new Promise<HostCall>((resolve, reject) => {
      const timer = realSetTimeout(() => {
        callListeners.delete(listener);
        reject(new Error(`Timed out waiting for host request #${index}`));
      }, timeoutMs);
      const listener = () => {
        const call = calls[index];
        if (!call) return;
        realClearTimeout(timer);
        callListeners.delete(listener);
        resolve(call);
      };
      callListeners.add(listener);
    });
  };
  const handlers = new Set<(frame: unknown) => void>();
  const subscribeEvents = (handler: (frame: unknown) => void) => {
    handlers.add(handler);
    return () => {
      handlers.delete(handler);
    };
  };
  const emit = (event: string, payload: unknown) =>
    act(() => {
      for (const handler of [...handlers]) handler(JSON.stringify({ event, payload }));
    });
  return { calls, request, nextCall, subscribeEvents, handlers, emit };
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}

/** A route's refusal in the gateway's structured envelope. */
function refused(status: number, code: string, message: string, details: Record<string, unknown> = {}): Response {
  return json(status, { error: { code, message, retryable: false, requestId: "r-1", details } });
}

const OPENED = { browserId: "headless-1", url: "https://example.com", visible: true };
const notInstalled = () =>
  refused(503, "BROWSER_ENGINE_NOT_INSTALLED", "The Chromium browser engine is not installed", {
    installable: true,
    installedVersion: null,
  });

async function answer(call: HostCall, response: Response) {
  await act(async () => {
    call.respond(response);
  });
}

function renderNewTab(host: ReturnType<typeof fakeHost>, onOpened = vi.fn()) {
  render(<RemoteBrowserNewTab request={host.request} subscribeEvents={host.subscribeEvents} onOpened={onOpened} />);
  return onOpened;
}

async function submitAddress(host: ReturnType<typeof fakeHost>, address: string, index: number): Promise<HostCall> {
  fireEvent.change(screen.getByTestId("remote-browser-new-tab-url"), { target: { value: address } });
  const sent = host.nextCall(index);
  fireEvent.click(screen.getByTestId("remote-browser-new-tab-btn"));
  return sent;
}

async function reachInstallCard(host: ReturnType<typeof fakeHost>) {
  const open = await submitAddress(host, "example.com", 0);
  await answer(open, notInstalled());
  await screen.findByTestId("remote-browser-engine-install-btn");
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("RemoteBrowserNewTab", () => {
  it("opens a headless tab from an empty session list", async () => {
    const host = fakeHost();
    const onOpened = renderNewTab(host);

    const call = await submitAddress(host, "example.com", 0);
    expect(call.path).toBe("/api/v1/browser/sessions");
    expect(call.init?.method).toBe("POST");
    expect(JSON.parse(String(call.init?.body))).toEqual({ url: "https://example.com" });

    await answer(call, json(201, OPENED));
    expect(onOpened).toHaveBeenCalledWith(OPENED);
  });

  it("installs a missing engine, shows its size and progress, then opens the tab", async () => {
    const host = fakeHost();
    const onOpened = renderNewTab(host);
    await reachInstallCard(host);
    expect(host.handlers.size).toBe(1);

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    const install = await installSent;
    expect(install.path).toBe("/api/v1/browser/engine/install");
    expect(install.init?.method).toBe("POST");
    await answer(install, json(202, { installed: false, started: true }));
    expect(screen.getByTestId("remote-browser-engine-install-size").textContent).toBe("Starting the download...");

    host.emit(ENGINE_INSTALL_PROGRESS_EVENT, { receivedBytes: 50 * MB, totalBytes: 100 * MB });
    expect(screen.getByTestId("remote-browser-engine-install-size").textContent).toBe("50.0 MB of 100.0 MB (50%)");
    expect(screen.getByTestId("remote-browser-engine-install-progress").getAttribute("aria-valuenow")).toBe("50");

    const reopenSent = host.nextCall(2);
    host.emit(ENGINE_INSTALL_FINISHED_EVENT, { ok: true });
    const reopen = await reopenSent;
    expect(reopen.path).toBe("/api/v1/browser/sessions");
    expect(JSON.parse(String(reopen.init?.body))).toEqual({ url: "https://example.com" });
    await answer(reopen, json(201, OPENED));
    expect(onOpened).toHaveBeenCalledWith(OPENED);
  });

  it("opens the tab when the finished event beats the install answer, and the late answer changes nothing", async () => {
    const host = fakeHost();
    const onOpened = renderNewTab(host);
    await reachInstallCard(host);

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    const install = await installSent;

    const reopenSent = host.nextCall(2);
    host.emit(ENGINE_INSTALL_FINISHED_EVENT, { ok: true });
    const reopen = await reopenSent;
    await answer(reopen, json(201, OPENED));
    expect(onOpened).toHaveBeenCalledTimes(1);

    await answer(install, json(202, { installed: false, started: true }));
    expect(screen.queryByTestId("remote-browser-engine-install-card")).toBeNull();
    expect(screen.getByTestId("remote-browser-new-tab-form")).toBeTruthy();
    expect(host.calls).toHaveLength(3);
  });

  it("follows an install that is already running instead of failing", async () => {
    const host = fakeHost();
    const onOpened = renderNewTab(host);
    await reachInstallCard(host);

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    await answer(await installSent, refused(409, "BROWSER_ENGINE_INSTALL_BUSY", "an engine install is already running"));
    expect(screen.getByTestId("remote-browser-engine-install-joined")).toBeTruthy();

    host.emit(ENGINE_INSTALL_PROGRESS_EVENT, { receivedBytes: 100 * MB, totalBytes: 100 * MB });
    expect(screen.getByTestId("remote-browser-engine-install-size").textContent).toBe("100.0 MB of 100.0 MB (100%)");

    const reopenSent = host.nextCall(2);
    host.emit(ENGINE_INSTALL_FINISHED_EVENT, { ok: true });
    await answer(await reopenSent, json(201, OPENED));
    expect(onOpened).toHaveBeenCalledWith(OPENED);
  });

  it("reopens at once when the engine turns out to be installed already", async () => {
    const host = fakeHost();
    const onOpened = renderNewTab(host);
    await reachInstallCard(host);

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    const reopenSent = host.nextCall(2);
    await answer(await installSent, json(200, { installed: true, started: false }));
    await answer(await reopenSent, json(201, OPENED));
    expect(onOpened).toHaveBeenCalledWith(OPENED);
  });

  it("sends the user to the desktop app when the engine cannot paint tabs off screen, with no install or update offered", async () => {
    const host = fakeHost();
    renderNewTab(host);
    const open = await submitAddress(host, "https://example.com", 0);
    await answer(
      open,
      refused(501, "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", "requires engine >= 156.2.0-ferryx.3", {
        installable: false,
        installedVersion: "156.2.0-ferryx.2",
        requiredVersion: "156.2.0-ferryx.3",
      }),
    );
    const card = await screen.findByTestId("remote-browser-engine-unsupported");
    expect(card.textContent).toContain("desktop app");
    expect(card.textContent?.toLowerCase()).not.toContain("update");
    expect(screen.queryByTestId("remote-browser-engine-install-btn")).toBeNull();
  });

  it("reads the install's outcome from the host when no event reaches the phone", async () => {
    const host = fakeHost();
    const onOpened = renderNewTab(host);
    await reachInstallCard(host);
    vi.useFakeTimers();

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    await answer(await installSent, json(202, { installed: false, started: true }));

    const firstSent = host.nextCall(2);
    await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS));
    const first = await firstSent;
    expect(first.path).toBe("/api/v1/browser/engine");
    await answer(first, json(200, { ready: false, installing: true, lastInstall: null }));
    expect(screen.getByTestId("remote-browser-engine-install-size").textContent).toBe("Starting the download...");

    const secondSent = host.nextCall(3);
    await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS));
    const reopenSent = host.nextCall(4);
    await answer(await secondSent, json(200, { ready: true, installing: false, lastInstall: { ok: true } }));
    const reopen = await reopenSent;
    expect(reopen.path).toBe("/api/v1/browser/sessions");
    await answer(reopen, json(201, OPENED));
    expect(onOpened).toHaveBeenCalledWith(OPENED);
  });

  it("reads no install status until the host has answered a slow install request", async () => {
    const host = fakeHost();
    renderNewTab(host);
    await reachInstallCard(host);
    vi.useFakeTimers();

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    const install = await installSent;
    await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS * 3));
    expect(host.calls.map((call) => call.path)).toEqual(["/api/v1/browser/sessions", "/api/v1/browser/engine/install"]);

    await answer(install, json(202, { installed: false, started: true }));
    const statusSent = host.nextCall(2);
    await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS));
    expect((await statusSent).path).toBe("/api/v1/browser/engine");
  });

  it("shows a failed install the host reports when its event never arrived", async () => {
    const host = fakeHost();
    renderNewTab(host);
    await reachInstallCard(host);
    vi.useFakeTimers();

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    await answer(await installSent, json(202, { installed: false, started: true }));
    const statusSent = host.nextCall(2);
    await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS));
    await answer(
      await statusSent,
      json(200, {
        ready: false,
        installing: false,
        lastInstall: { ok: false, code: "BROWSER_ENGINE_INSTALL_FAILED", message: "m", details: { reason: "network" } },
      }),
    );
    expect(screen.getByTestId("remote-browser-engine-install-error").textContent).toContain("internet connection");
  });

  it("stops waiting after a bounded number of reads that never end the install", async () => {
    const host = fakeHost();
    renderNewTab(host);
    await reachInstallCard(host);
    vi.useFakeTimers();

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    await answer(await installSent, json(202, { installed: false, started: true }));
    for (let poll = 0; poll < INSTALL_STATUS_POLL_LIMIT; poll += 1) {
      const sent = host.nextCall(2 + poll);
      await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS));
      await answer(await sent, json(200, { ready: false, installing: true, lastInstall: null }));
    }
    expect(screen.getByTestId("remote-browser-engine-install-error").textContent).toContain("stopped reporting");
    expect(screen.getByTestId("remote-browser-engine-install-retry")).toBeTruthy();
    await act(() => vi.advanceTimersByTimeAsync(INSTALL_STATUS_POLL_MS * 2));
    expect(host.calls).toHaveLength(2 + INSTALL_STATUS_POLL_LIMIT);
  });

  it("says why an install failed and offers a retry", async () => {
    const host = fakeHost();
    renderNewTab(host);
    await reachInstallCard(host);

    const installSent = host.nextCall(1);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-btn"));
    await answer(await installSent, json(202, { installed: false, started: true }));
    host.emit(ENGINE_INSTALL_FINISHED_EVENT, {
      ok: false,
      code: "BROWSER_ENGINE_INSTALL_FAILED",
      message: "not enough disk space for the engine: 0 bytes free",
      details: { reason: "diskFull", detail: "0 bytes free" },
    });
    expect(screen.getByTestId("remote-browser-engine-install-error").textContent).toContain("disk space");

    const retrySent = host.nextCall(2);
    fireEvent.click(screen.getByTestId("remote-browser-engine-install-retry"));
    expect((await retrySent).path).toBe("/api/v1/browser/engine/install");
  });

  it("explains a host that serves no headless browser and keeps the form usable", async () => {
    const host = fakeHost();
    renderNewTab(host);
    const open = await submitAddress(host, "example.com", 0);
    await answer(open, refused(503, "BROWSER_UNAVAILABLE", "this host serves no headless browser"));
    const alert = await screen.findByTestId("remote-browser-new-tab-error");
    expect(alert.textContent).toContain("Update Ferryx");
    expect(screen.getByTestId("remote-browser-new-tab-btn")).toBeTruthy();
  });

  it("tells a computer the relay no longer knows in one plain sentence, with no raw relay text", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const host = fakeHost();
      renderNewTab(host);
      const open = await submitAddress(host, "example.com", 0);
      await answer(open, new Response("unknown host: foo", { status: 400 }));
      const alert = await screen.findByTestId("remote-browser-new-tab-error");
      expect(alert.textContent).toContain("This computer is no longer connected to your account.");
      expect(alert.textContent).not.toMatch(/HTTP|unknown host/i);
      expect(screen.getByTestId("remote-browser-new-tab").textContent).not.toMatch(/HTTP|unknown host/i);
      expect(warn).toHaveBeenCalled();
    } finally {
      warn.mockRestore();
    }
  });
});

describe("RemoteBrowserNoTab", () => {
  it("offers a new tab when the host advertises headless tabs", () => {
    const host = fakeHost();
    render(<RemoteBrowserNoTab headlessSupported request={host.request} subscribeEvents={host.subscribeEvents} onOpened={vi.fn()} />);
    expect(screen.getByTestId("remote-browser-new-tab-form")).toBeTruthy();
  });

  it("keeps the plain empty view, with no new tab offered, when the host does not", () => {
    const host = fakeHost();
    const onRefresh = vi.fn();
    render(
      <RemoteBrowserNoTab
        headlessSupported={false}
        request={host.request}
        subscribeEvents={host.subscribeEvents}
        onOpened={vi.fn()}
        onRefresh={onRefresh}
        onBack={vi.fn()}
      />,
    );
    expect(screen.getByTestId("remote-browser-empty").textContent).toContain("No browser is open in this worktree");
    expect(screen.queryByTestId("remote-browser-new-tab-form")).toBeNull();
    fireEvent.click(screen.getByTestId("remote-fetch-browsers-btn"));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(host.calls).toHaveLength(0);
  });

  it("opens the browser view only for an open tab or an advertised headless browser", () => {
    expect(canOpenBrowserView(true, 0, [HEADLESS_BROWSER_CAPABILITY])).toBe(true);
    expect(canOpenBrowserView(true, 1, [])).toBe(true);
    expect(canOpenBrowserView(true, 0, [])).toBe(false);
    expect(canOpenBrowserView(true, 0, undefined)).toBe(false);
    expect(canOpenBrowserView(false, 1, [HEADLESS_BROWSER_CAPABILITY])).toBe(false);
  });
});

describe("RemoteBrowserWorkspace close action", () => {
  function stubNoStream() {
    vi.stubGlobal("fetch", vi.fn(() => new Promise<Response>(() => {})));
  }

  it("closes the tab from the header", async () => {
    stubNoStream();
    const onCloseTab = vi.fn(() => Promise.resolve());
    render(
      <RemoteBrowserWorkspace baseUrl="http://localhost:8080" browserId="headless-1" deviceToken="t" onBack={vi.fn()} onCloseTab={onCloseTab} />,
    );
    fireEvent.click(screen.getByTestId("remote-browser-close-tab-btn"));
    expect(onCloseTab).toHaveBeenCalledTimes(1);
  });

  it("offers no close action for a tab the phone cannot close", () => {
    stubNoStream();
    render(<RemoteBrowserWorkspace baseUrl="http://localhost:8080" browserId="desktop-1" deviceToken="t" onBack={vi.fn()} />);
    expect(screen.queryByTestId("remote-browser-close-tab-btn")).toBeNull();
  });

  it("shows a refused close instead of dropping it", async () => {
    stubNoStream();
    const onCloseTab = vi.fn(() => Promise.reject(new BrowserRouteError("BROWSER_FORBIDDEN", "needs a Control device", 403)));
    render(
      <RemoteBrowserWorkspace baseUrl="http://localhost:8080" browserId="headless-1" deviceToken="t" onBack={vi.fn()} onCloseTab={onCloseTab} />,
    );
    fireEvent.click(screen.getByTestId("remote-browser-close-tab-btn"));
    expect(await screen.findByTestId("remote-browser-driver-error")).toBeTruthy();
  });
});

describe("headlessBrowserApi", () => {
  it("reads the gateway's structured error envelope and nothing else", () => {
    const envelope = JSON.stringify({
      error: { code: "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", message: "m", details: { requiredVersion: "156.2.0-ferryx.3" } },
    });
    const parsed = parseBrowserRouteError(501, envelope);
    expect([parsed.code, parsed.status, parsed.message]).toEqual(["BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", 501, "m"]);
    expect(parsed.details).toEqual({ requiredVersion: "156.2.0-ferryx.3" });
    // Text that merely looks like a code is not read as one.
    expect(parseBrowserRouteError(409, "BROWSER_ENGINE_INSTALL_BUSY: busy").code).toBe("HTTP_409");
    expect(parseBrowserRouteError(502, "Bad gateway: upstream").code).toBe("HTTP_502");
    expect(parseBrowserRouteError(500, "").code).toBe("HTTP_500");
    expect(parseBrowserRouteError(400, JSON.stringify({ code: "X" })).code).toBe("HTTP_400");
  });

  it("decodes engine install frames, text or parsed, and ignores everything else", () => {
    expect(parseEngineInstallFrame(JSON.stringify({ event: ENGINE_INSTALL_PROGRESS_EVENT, payload: { receivedBytes: 1, totalBytes: 2 } }))).toEqual({
      kind: "progress",
      receivedBytes: 1,
      totalBytes: 2,
    });
    expect(parseEngineInstallFrame({ event: ENGINE_INSTALL_FINISHED_EVENT, payload: { ok: true } })).toEqual({ kind: "finished", ok: true });
    expect(
      parseEngineInstallFrame({ event: ENGINE_INSTALL_FINISHED_EVENT, payload: { ok: false, code: "BROWSER_ENGINE_INSTALL_FAILED", message: "m", details: { reason: "network" } } }),
    ).toEqual({ kind: "finished", ok: false, code: "BROWSER_ENGINE_INSTALL_FAILED", message: "m", reason: "network" });
    // The machine events socket (an account phone's) names the kind `type`.
    expect(
      parseEngineInstallFrame(JSON.stringify({ sequence: "4", type: ENGINE_INSTALL_PROGRESS_EVENT, payload: { receivedBytes: 3, totalBytes: 4 } })),
    ).toEqual({ kind: "progress", receivedBytes: 3, totalBytes: 4 });
    expect(parseEngineInstallFrame({ type: ENGINE_INSTALL_FINISHED_EVENT, payload: { ok: true } })).toEqual({ kind: "finished", ok: true });
    expect(parseEngineInstallFrame(JSON.stringify({ event: "inventoryInvalidated", payload: {} }))).toBeNull();
    expect(parseEngineInstallFrame("not json")).toBeNull();
  });

  it("closes a headless tab by id and treats a tab already gone as closed", async () => {
    const paths: Array<[string, string | undefined]> = [];
    const answers = [
      new Response(null, { status: 204 }),
      refused(404, "BROWSER_NOT_FOUND", "headless-2"),
      refused(403, "BROWSER_FORBIDDEN", "no"),
    ];
    const request: HostRequest = async (path, init) => {
      paths.push([path, init?.method]);
      return answers.shift()!;
    };
    await closeHeadlessTab(request, "headless-1");
    await closeHeadlessTab(request, "headless-2");
    await expect(closeHeadlessTab(request, "headless/3")).rejects.toMatchObject({ code: "BROWSER_FORBIDDEN", status: 403 });
    expect(paths).toEqual([
      ["/api/v1/browser/sessions/headless-1", "DELETE"],
      ["/api/v1/browser/sessions/headless-2", "DELETE"],
      ["/api/v1/browser/sessions/headless%2F3", "DELETE"],
    ]);
  });

  it("normalizes a typed address and recognizes headless tab ids", () => {
    expect(normalizeTabUrl(" example.com ")).toBe("https://example.com");
    expect(normalizeTabUrl("http://example.com")).toBe("http://example.com");
    expect(normalizeTabUrl("localhost:3000")).toBe("http://localhost:3000/");
    expect(normalizeTabUrl("127.0.0.1:5173/app")).toBe("http://127.0.0.1:5173/app");
    expect(normalizeTabUrl("[::1]:8080/api")).toBe("http://[::1]:8080/api");
    expect(normalizeTabUrl("0.0.0.0:8000/health")).toBe("http://127.0.0.1:8000/health");
    expect(normalizeTabUrl("http://[::]:3000/")).toBe("http://[::1]:3000/");
    expect(isHeadlessBrowserId("headless-abc")).toBe(true);
    expect(isHeadlessBrowserId("browser-abc")).toBe(false);
  });

  it("opens the install card directly with preserved URL when pendingOpenRequest sets needsInstall", async () => {
    const host = fakeHost();
    const onOpened = vi.fn();
    render(
      <RemoteBrowserNoTab
        headlessSupported
        request={host.request}
        subscribeEvents={host.subscribeEvents}
        onOpened={onOpened}
        pendingOpenRequest={{ id: 1, url: "http://localhost:5173/app", needsInstall: true }}
      />,
    );
    const installBtn = await screen.findByTestId("remote-browser-engine-install-btn");
    const installSent = host.nextCall(0);
    fireEvent.click(installBtn);
    await answer(await installSent, json(202, { installed: false, started: true }));

    const reopenSent = host.nextCall(1);
    host.emit(ENGINE_INSTALL_FINISHED_EVENT, { ok: true });
    const reopen = await reopenSent;
    expect(JSON.parse(String(reopen.init?.body))).toEqual({ url: "http://localhost:5173/app" });
    await answer(reopen, json(201, { browserId: "headless-5173", url: "http://localhost:5173/app", visible: true }));
    expect(onOpened).toHaveBeenCalledWith({
      browserId: "headless-5173",
      url: "http://localhost:5173/app",
      visible: true,
    });
  });
});
