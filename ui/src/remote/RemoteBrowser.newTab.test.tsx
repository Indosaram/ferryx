import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  BrowserRouteError,
  ENGINE_INSTALL_FINISHED_EVENT,
  ENGINE_INSTALL_PROGRESS_EVENT,
  closeHeadlessTab,
  isHeadlessBrowserId,
  normalizeTabUrl,
  parseBrowserRouteError,
  parseEngineInstallFrame,
  type HostRequest,
} from "./headlessBrowserApi";
import { RemoteBrowserNewTab, RemoteBrowserWorkspace } from "./RemoteBrowserWorkspace";

const MB = 1024 * 1024;

type HostCall = { path: string; init: RequestInit | undefined; respond: (response: Response) => void };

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
      const timer = setTimeout(() => {
        callListeners.delete(listener);
        reject(new Error(`Timed out waiting for host request #${index}`));
      }, timeoutMs);
      const listener = () => {
        const call = calls[index];
        if (!call) return;
        clearTimeout(timer);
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

function text(status: number, body: string): Response {
  return new Response(body, { status, headers: { "Content-Type": "text/plain" } });
}

const OPENED = { browserId: "headless-1", url: "https://example.com", visible: true };
const NOT_INSTALLED = "BROWSER_ENGINE_NOT_INSTALLED: The Chromium browser engine is not installed; install it with POST /api/v1/browser/engine/install";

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
  await answer(open, text(503, NOT_INSTALLED));
  await screen.findByTestId("remote-browser-engine-install-btn");
}

afterEach(() => {
  cleanup();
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
    await answer(await installSent, text(409, "BROWSER_ENGINE_INSTALL_BUSY: an engine install is already running"));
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

  it("names the engine version a host needs to paint tabs off screen, with no install offered", async () => {
    const host = fakeHost();
    renderNewTab(host);
    const open = await submitAddress(host, "https://example.com", 0);
    await answer(
      open,
      text(501, "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED: The Chromium browser engine cannot render headless tabs here: requires engine >= 156.2.0-ferryx.3"),
    );
    const card = await screen.findByTestId("remote-browser-engine-unsupported");
    expect(card.textContent).toContain("156.2.0-ferryx.3");
    expect(screen.queryByTestId("remote-browser-engine-install-btn")).toBeNull();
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
    await answer(open, text(503, "BROWSER_UNAVAILABLE: this host serves no headless browser"));
    const alert = await screen.findByTestId("remote-browser-new-tab-error");
    expect(alert.textContent).toContain("Update Ferryx");
    expect(screen.getByTestId("remote-browser-new-tab-btn")).toBeTruthy();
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
  it("reads the gateway's CODE: message text and a structured JSON body", () => {
    const fromText = parseBrowserRouteError(409, "BROWSER_ENGINE_INSTALL_BUSY: an engine install is already running");
    expect([fromText.code, fromText.status, fromText.message]).toEqual([
      "BROWSER_ENGINE_INSTALL_BUSY",
      409,
      "an engine install is already running",
    ]);
    const fromJson = parseBrowserRouteError(501, JSON.stringify({ code: "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", message: "m", details: { requiredVersion: "156.2.0-ferryx.3" } }));
    expect(fromJson.code).toBe("BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED");
    expect(fromJson.details).toEqual({ requiredVersion: "156.2.0-ferryx.3" });
    expect(parseBrowserRouteError(502, "Bad gateway: upstream").code).toBe("HTTP_502");
    expect(parseBrowserRouteError(500, "").code).toBe("HTTP_500");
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
    expect(parseEngineInstallFrame(JSON.stringify({ event: "inventoryInvalidated", payload: {} }))).toBeNull();
    expect(parseEngineInstallFrame("not json")).toBeNull();
  });

  it("closes a headless tab by id and treats a tab already gone as closed", async () => {
    const paths: Array<[string, string | undefined]> = [];
    const answers = [new Response(null, { status: 204 }), text(404, "BROWSER_NOT_FOUND: headless-2"), text(403, "BROWSER_FORBIDDEN: no")];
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
    expect(isHeadlessBrowserId("headless-abc")).toBe(true);
    expect(isHeadlessBrowserId("browser-abc")).toBe(false);
  });
});
