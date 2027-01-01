import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RemoteTerminal, type WebSocketLike } from "./RemoteTerminal";
import type { TunnelCloseEvent, TunnelErrorEvent, TunnelMessageEvent } from "./attachTunnel";

class MockWebSocket implements WebSocketLike {
  static readonly OPEN = 1;
  binaryType = "arraybuffer";
  readyState = MockWebSocket.OPEN;
  send = vi.fn();
  close = vi.fn();
  onopen: ((event: Event) => void) | null = null;
  onclose: ((event: TunnelCloseEvent) => void) | null = null;
  onmessage: ((event: TunnelMessageEvent) => void) | null = null;
  onerror: ((event: TunnelErrorEvent) => void) | null = null;

  constructor(readonly url: string) {}
}

describe("remote terminal device access", () => {
  let sockets: MockWebSocket[] = [];
  const createWebSocket = (path: string) => {
    const socket = new MockWebSocket(path);
    sockets.push(socket);
    return socket;
  };
  const send = async (message: unknown) => {
    await act(async () => {
      sockets[sockets.length - 1].onmessage?.({ data: JSON.stringify(message) });
    });
  };
  const mount = async (onBack = vi.fn()) => {
    await act(async () => {
      render(
        <RemoteTerminal
          sessionId="s1"
          token="token"
          isAccountSession
          daemonEpoch="101"
          createWebSocket={createWebSocket}
          onBack={onBack}
        />,
      );
    });
  };

  afterEach(() => {
    cleanup();
    sockets = [];
  });

  it("asks for approval and redials on retry", async () => {
    await mount();
    expect(sockets[0].url).toContain("refusal=frame");

    await send({ type: "accessRefused", code: "SESSION_NOT_GRANTED_TO_DEVICE", action: "approve" });

    expect(screen.getByTestId("remote-terminal-outcome").textContent).toContain("approve this device");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    });
    expect(sockets.length).toBe(2);
  });

  it("sends an out-of-scope device back to choose another terminal", async () => {
    const onBack = vi.fn();
    await mount(onBack);

    await send({ type: "accessRefused", code: "SESSION_OUT_OF_DEVICE_SCOPE", action: "reselect" });
    fireEvent.click(screen.getByTestId("remote-terminal-reselect"));

    expect(onBack).toHaveBeenCalled();
  });

  it("shows who holds the input and takes over with the socket's generation", async () => {
    await mount();
    await send({ type: "attached", generation: "9", target: { sessionId: "s1", daemonEpoch: "101" } });

    await send({ type: "inputHeld", sessionId: "s1", code: "INPUT_HELD", holder: { holder: "desktop" } });
    fireEvent.click(screen.getByRole("button", { name: /take over/i }));

    expect(sockets[0].send).toHaveBeenCalledWith(
      JSON.stringify({ type: "inputTakeover", generation: "9" }),
    );
  });
});
