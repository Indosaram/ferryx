import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { remoteHostKey, remoteHostStore, setHostHomeRelay } from "../state/remoteHostStore";
import { clearStoredAccountSessionToken } from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import type { TunnelTransport } from "./attachTunnel";
import type { PreviewMachine } from "./MobileDevPreviewSheet";
import { loadDraft, saveDraft, type ChatDraftTarget } from "./chat/composer/draftStorage";
import { RELAY_E2E_AWARE_HEADER } from "./relayE2E";
import { RemoteApp } from "./RemoteApp";

vi.mock("./RemoteTerminal", () => ({ RemoteTerminal: () => <div data-testid="remote-terminal" /> }));

const previewMachines: (PreviewMachine | null)[] = [];
vi.mock("./MobileDevPreviewSheet", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./MobileDevPreviewSheet")>()),
  detectPreviewRuntime: () => "native",
  MobileDevPreviewSheet: ({ machine }: { machine: PreviewMachine | null }) => {
    previewMachines.push(machine);
    return null;
  },
}));

const RELAY = "https://relay.example.test";
const NODE = "https://node-1.relay.example.test";
const MACHINE = "machine-1";
const TOKEN = "device-token";
// Any 32 bytes: the tunnel itself is replaced below.
const KEY = btoa("k".repeat(32));

describe("RemoteApp with a home node", () => {
  const requests: { url: string; init?: RequestInit }[] = [];
  const tunnelOrigins: string[] = [];
  const GlobalSocket = vi.fn();
  let nodeAlive = true;

  beforeEach(() => {
    remoteHostStore.reset();
    localStorage.clear();
    clearStoredAccountSessionToken();
    requests.length = 0;
    tunnelOrigins.length = 0;
    previewMachines.length = 0;
    nodeAlive = true;
    vi.stubGlobal("WebSocket", GlobalSocket);
    vi.stubGlobal("fetch", vi.fn<typeof fetch>(async (input, init) => {
      const url = new URL(String(input), window.location.origin);
      requests.push({ url: url.href, init });
      if (url.pathname !== "/api/v1/attach/session") return new Response("{}", { status: 404 });
      if (url.origin === NODE && !nodeAlive) throw new TypeError("Failed to fetch");
      return Response.json({ sessionId: url.origin === NODE ? "from-node" : "from-canonical" });
    }));
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async ({ socketUrl }) => {
      tunnelOrigins.push(new URL(socketUrl!).origin);
      const transport: TunnelTransport = {
        fetchLike: async () => ({ status: 200, headers: { "content-type": "application/json" }, body: new TextEncoder().encode("{}") }),
        openWebSocket: async () => ({
          send: vi.fn(), close: vi.fn(), readyState: 1, binaryType: "arraybuffer",
          onopen: null, onmessage: null, onerror: null, onclose: null,
        }),
        close: vi.fn(),
        isClosed: false,
      };
      return { transport, close: vi.fn() };
    });
    const key = remoteHostKey(RELAY, MACHINE);
    remoteHostStore.upsertHost({
      machineId: MACHINE, displayName: "Desk", relayOrigin: RELAY, deviceToken: TOKEN, lastSeenAt: 1, directHints: [],
      attachPublicKey: KEY, enrollmentEpoch: "7",
    });
    setHostHomeRelay(key, { homeOrigin: NODE, routeEpoch: 3 });
    remoteHostStore.setActiveHost(key);
  });

  afterEach(() => {
    cleanup();
    remoteHostStore.reset();
    localStorage.clear();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  async function openPreview() {
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    const actions = await screen.findByRole("dialog", { name: "Actions" });
    fireEvent.click(within(actions).getByTestId("overflow-action-preview"));
  }

  it("dials the node encrypted", async () => {
    await act(async () => { render(<RemoteApp />); });
    await waitFor(() => expect(tunnelOrigins).toContain(NODE.replace("https:", "wss:")));

    // The node saw allocations only, and nothing left in plaintext to any relay.
    const relayed = requests.filter(({ url }) => new URL(url).origin !== window.location.origin);
    expect(new Set(relayed.map(({ url }) => url))).toEqual(new Set([`${NODE}/api/v1/attach/session?e2e=1`]));
    expect(new Set(relayed.map(({ init }) => init?.body))).toEqual(new Set([JSON.stringify({ machineId: MACHINE })]));
    expect(GlobalSocket).not.toHaveBeenCalled();
  });

  it("removes the computer's chat drafts when the relay refuses the device", async () => {
    const own: ChatDraftTarget = { hostId: MACHINE, supervisorId: "default", threadId: "thr" };
    const other: ChatDraftTarget = { ...own, hostId: "another" };
    for (const target of [own, other]) saveDraft(localStorage, target, { text: "private", attachments: [] });
    vi.stubGlobal("fetch", vi.fn<typeof fetch>(async () => Response.json({}, { status: 401, headers: { [RELAY_E2E_AWARE_HEADER]: "1" } })));
    await act(async () => { render(<RemoteApp />); });
    await waitFor(() => expect(loadDraft(localStorage, own).text).toBe(""));
    expect(loadDraft(localStorage, other).text).toBe("private");
  });

  it("gives the preview proxy the relay that issued its session", async () => {
    await act(async () => { render(<RemoteApp />); });
    await openPreview();
    await waitFor(() => expect(previewMachines[previewMachines.length - 1]).toMatchObject({ relayOrigin: NODE, sessionId: "from-node" }));
  });

  it("gives the preview proxy a canonical session once the node is gone", async () => {
    nodeAlive = false;
    await act(async () => { render(<RemoteApp />); });
    await openPreview();
    await waitFor(() => expect(previewMachines[previewMachines.length - 1]).toMatchObject({ relayOrigin: RELAY, sessionId: "from-canonical" }));
  });
});
