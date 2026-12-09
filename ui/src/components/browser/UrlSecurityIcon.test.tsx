import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { UrlSecurityIcon } from "./UrlSecurityIcon";

type Handler = (event: { payload: unknown }) => void;
const events = vi.hoisted(() => ({ handlers: new Map<string, Handler[]>() }));
const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: Handler) => {
    events.handlers.set(name, [...(events.handlers.get(name) ?? []), handler]);
    return () => events.handlers.set(name, (events.handlers.get(name) ?? []).filter((h) => h !== handler));
  }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc.invoke, isTauri: () => true }));

function hostState(browserId: string, certificateOverridden: boolean) {
  return { browserId, url: `https://${browserId}.test/`, loading: false, certificateOverridden };
}

function stateChanged(payload: unknown) {
  act(() => {
    for (const handler of events.handlers.get("browser_state_changed") ?? []) handler({ payload });
  });
}

const warning = { name: "Not secure (certificate error)" };
const lock = { name: "Secure connection" };

describe("UrlSecurityIcon certificate state", () => {
  beforeEach(() => {
    events.handlers.clear();
    ipc.invoke.mockReset();
  });
  afterEach(cleanup);

  it("reads a proceed made elsewhere from the host, as a second window or a reloaded app does", async () => {
    ipc.invoke.mockImplementation(async (command: string, args: { browserId: string }) =>
      command === "cmd_browser_get_state" ? hostState(args.browserId, args.browserId === "accepted") : null);
    render(
      <>
        <UrlSecurityIcon url="https://accepted.test/page" browserId="accepted" />
        <UrlSecurityIcon url="https://clean.test/" browserId="clean" />
      </>,
    );
    expect(await screen.findByRole("img", warning)).toBeInTheDocument();
    expect(screen.getAllByRole("img", lock)).toHaveLength(1);
  });

  it("follows the host's state changes for the tab", async () => {
    ipc.invoke.mockImplementation(async (command: string, args: { browserId: string }) =>
      command === "cmd_browser_get_state" ? hostState(args.browserId, false) : null);
    render(<UrlSecurityIcon url="https://self-signed.test/" browserId="b1" />);
    await vi.waitFor(() => expect(events.handlers.get("browser_state_changed")?.length ?? 0).toBeGreaterThan(0));
    await vi.waitFor(() => expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_get_state", { browserId: "b1" }));
    expect(screen.getByRole("img", lock)).toBeInTheDocument();

    stateChanged(hostState("other", true));
    expect(screen.getByRole("img", lock)).toBeInTheDocument();
    stateChanged(hostState("b1", true));
    expect(screen.getByRole("img", warning)).toBeInTheDocument();
    stateChanged(hostState("b1", false));
    expect(screen.getByRole("img", lock)).toBeInTheDocument();
  });

  it("shows the lock when the host cannot be asked", async () => {
    ipc.invoke.mockRejectedValue({ code: "BROWSER_NOT_FOUND", message: "gone" });
    render(<UrlSecurityIcon url="https://tls.test/" browserId="missing" />);
    await vi.waitFor(() => expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_get_state", { browserId: "missing" }));
    expect(screen.getByRole("img", lock)).toBeInTheDocument();
  });
});
