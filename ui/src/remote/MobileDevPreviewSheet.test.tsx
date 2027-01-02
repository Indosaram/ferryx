import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  cliTunnelCommand,
  isLoopbackPreviewUrl,
  MobileDevPreviewSheet,
  NATIVE_COMPANION_DEEP_LINK,
  parseStartedPreview,
  PREVIEW_IFRAME_SANDBOX,
  PREVIEW_REQUIRES_MACHINE_SCOPE,
  PREVIEW_REQUIRES_NATIVE_COMPANION,
  PREVIEW_TICKET_NEEDED_EVENT,
  type MobileDevPreviewSheetProps,
  type PreviewMachine,
} from "./MobileDevPreviewSheet";

const TOKEN = "AbCdEfGhIjKlMnOpQrStUvWxYz012345";
const MACHINE: PreviewMachine = {
  machineId: "mach-1",
  sessionId: "sess-1",
  enrollmentEpoch: "epoch-1",
  machineAttachPublicKey: "a2V5",
  relayOrigin: "https://relay.ferryx.dev",
  directWsUrl: null,
};
const STARTED = { siteId: "site-1", port: 41234, host: "127.0.0.1:41234", url: `http://127.0.0.1:41234/__ferryx_preview/enter#t=${TOKEN}` };

function harness(overrides: Partial<MobileDevPreviewSheetProps> = {}) {
  const handlers = new Map<string, (payload: unknown) => void>();
  const unlisten = vi.fn();
  const invoke = vi.fn(async (command: string) => (command === "preview_start" ? STARTED : null));
  const listen = vi.fn(async (event: string, handler: (payload: unknown) => void) => {
    handlers.set(event, handler);
    return unlisten;
  });
  const mintPreviewTicket = vi.fn(async () => "ticket-1");
  const onClose = vi.fn();
  const props: MobileDevPreviewSheetProps = {
    open: true,
    onClose,
    machine: MACHINE,
    accessScope: "machine",
    mintPreviewTicket,
    runtime: "native",
    invoke,
    listen,
    ...overrides,
  };
  const view = render(<MobileDevPreviewSheet {...props} />);
  return { view, props, invoke, listen, handlers, unlisten, mintPreviewTicket, onClose };
}

afterEach(() => cleanup());

describe("preview URL guards", () => {
  it("accepts only the companion's own loopback entry URL on the reported port", () => {
    expect(isLoopbackPreviewUrl(STARTED.url, 41234)).toBe(true);
    expect(isLoopbackPreviewUrl(STARTED.url, 41235)).toBe(false);
    expect(isLoopbackPreviewUrl(`https://relay.ferryx.dev/preview#t=${TOKEN}`, 41234)).toBe(false);
    expect(isLoopbackPreviewUrl(`http://localhost:41234/__ferryx_preview/enter#t=${TOKEN}`, 41234)).toBe(false);
    expect(isLoopbackPreviewUrl(`http://127.0.0.1:41234/__ferryx_preview/enter?t=${TOKEN}`, 41234)).toBe(false);
  });

  it("parses a started preview and rejects a host that disagrees with the port", () => {
    expect(parseStartedPreview(STARTED)).toEqual(STARTED);
    expect(parseStartedPreview({ ...STARTED, host: "0.0.0.0:41234" })).toBeNull();
    expect(parseStartedPreview({ ...STARTED, port: 41234.5 })).toBeNull();
    expect(parseStartedPreview(null)).toBeNull();
  });

  it("builds the equivalent CLI loopback forward", () => {
    expect(cliTunnelCommand("mach-1", 5173)).toBe("ferryx-cli tunnel --host mach-1 -L 5173:127.0.0.1:5173");
  });
});

describe("MobileDevPreviewSheet in the PWA", () => {
  it("shows the typed native-companion card and never invokes or frames anything", () => {
    const { invoke, listen } = harness({ runtime: "pwa" });
    const card = screen.getByTestId("preview-requires-native");
    expect(card).toHaveAttribute("data-code", PREVIEW_REQUIRES_NATIVE_COMPANION);
    expect(screen.getByTestId("preview-open-native")).toHaveAttribute("href", NATIVE_COMPANION_DEEP_LINK);
    expect(NATIVE_COMPANION_DEEP_LINK).toContain("package=com.ferryx.mobile");
    expect(screen.getByTestId("preview-cli-command")).toHaveTextContent("ferryx-cli tunnel --host mach-1 -L 5173:127.0.0.1:5173");
    expect(document.querySelector("iframe")).toBeNull();
    expect(document.body.innerHTML).not.toMatch(/relay\.ferryx\.dev/);
    expect(invoke).not.toHaveBeenCalled();
    expect(listen).not.toHaveBeenCalled();
  });
});

describe("MobileDevPreviewSheet in the native companion", () => {
  it.each(["mirror", "view"] as const)("refuses a %s-scoped pairing without starting a proxy", (scope) => {
    const { invoke } = harness({ accessScope: scope });
    expect(screen.getByTestId("preview-scope-refused")).toHaveAttribute("data-code", PREVIEW_REQUIRES_MACHINE_SCOPE);
    expect(screen.queryByRole("button", { name: "Start preview" })).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("starts the loopback proxy with a fresh ticket and frames it sandboxed", async () => {
    const { invoke, mintPreviewTicket } = harness({ portHints: [3000] });
    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    const frame = await screen.findByTitle("Dev server preview");
    expect(mintPreviewTicket).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("preview_start", {
      request: {
        machineId: "mach-1",
        targetHost: "127.0.0.1",
        targetPort: 3000,
        relayOrigin: "https://relay.ferryx.dev",
        sessionId: "sess-1",
        enrollmentEpoch: "epoch-1",
        pinnedMachineAttachPublicKey: "a2V5",
        previewSocketTicket: "ticket-1",
        directWsUrl: null,
      },
    });
    expect(frame).toHaveAttribute("src", STARTED.url);
    expect(frame).toHaveAttribute("sandbox", PREVIEW_IFRAME_SANDBOX);
    expect(frame).toHaveAttribute("referrerpolicy", "no-referrer");
    expect(screen.getByTestId("preview-host")).toHaveTextContent("127.0.0.1:41234");
  });

  it("refuses to frame a non-loopback URL and stops the site it was handed", async () => {
    const invoke = vi.fn(async (command: string) =>
      command === "preview_start" ? { ...STARTED, url: `https://relay.ferryx.dev/x#t=${TOKEN}` } : null,
    );
    harness({ invoke });
    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    expect(await screen.findByRole("alert")).toHaveAttribute("data-code", "PREVIEW_FAILED");
    expect(document.querySelector("iframe")).toBeNull();
    expect(invoke).toHaveBeenCalledWith("preview_stop", { siteId: "site-1" });
  });

  it("maps a typed native error to its message", async () => {
    const invoke = vi.fn(async () => {
      throw { code: "MACHINE_KEY_CHANGED", message: "raw" };
    });
    harness({ invoke });
    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveAttribute("data-code", "MACHINE_KEY_CHANGED");
    expect(alert).toHaveTextContent("Add it again");
  });

  it("supplies a fresh ticket only for the running site", async () => {
    const { invoke, handlers, mintPreviewTicket } = harness();
    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    await screen.findByTitle("Dev server preview");
    const needTicket = handlers.get(PREVIEW_TICKET_NEEDED_EVENT);
    expect(needTicket).toBeDefined();
    mintPreviewTicket.mockResolvedValueOnce("ticket-2");
    act(() => needTicket?.({ siteId: "other" }));
    act(() => needTicket?.({ siteId: "site-1" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("preview_supply_ticket", { siteId: "site-1", ticket: "ticket-2" }));
    expect(invoke.mock.calls.filter(([command]) => command === "preview_supply_ticket")).toHaveLength(1);
  });

  it("stops the running site on Stop and on close", async () => {
    const { invoke, onClose } = harness();
    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    await screen.findByTitle("Dev server preview");
    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("preview_stop", { siteId: "site-1" }));
    expect(document.querySelector("iframe")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    await screen.findByTitle("Dev server preview");
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(invoke.mock.calls.filter(([command]) => command === "preview_stop")).toHaveLength(2));
  });

  it("stops the running site and drops the ticket listener when the sheet unmounts", async () => {
    const { view, invoke, unlisten } = harness();
    fireEvent.click(screen.getByRole("button", { name: "Start preview" }));
    await screen.findByTitle("Dev server preview");
    view.unmount();
    expect(unlisten).toHaveBeenCalled();
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("preview_stop", { siteId: "site-1" }));
  });

  it("disables start for an out-of-range port", () => {
    harness();
    fireEvent.change(screen.getByLabelText(/Port on the computer/), { target: { value: "0" } });
    expect(screen.getByRole("button", { name: "Start preview" })).toBeDisabled();
  });

  it("auto-starts once machine resolves for initialRequest and forwards IPv6 ::1 targetHost without re-triggering after Stop", async () => {
    const req = { id: 1, port: 4000, targetHost: "::1" as const, autoStart: true };
    const { view, props, invoke } = harness({ machine: null, initialRequest: req });
    expect(invoke).not.toHaveBeenCalled();

    view.rerender(<MobileDevPreviewSheet {...props} machine={MACHINE} initialRequest={req} />);
    await screen.findByTitle("Dev server preview");
    expect(invoke).toHaveBeenCalledWith("preview_start", {
      request: expect.objectContaining({ targetHost: "::1", targetPort: 4000 }),
    });

    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("preview_stop", { siteId: "site-1" }));
    // Stopping must NOT re-trigger autoStart for the same request id.
    expect(invoke.mock.calls.filter(([cmd]) => cmd === "preview_start")).toHaveLength(1);
  });
});
