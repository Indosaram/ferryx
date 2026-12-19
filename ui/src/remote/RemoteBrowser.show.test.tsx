import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RemoteBrowser } from "./RemoteBrowser";
import type { BrowserClient } from "./browserClient";
import type { BrowserStateMessage } from "./browserProtocol";
import type { UseRemoteBrowserResult } from "./useRemoteBrowser";
import { useRemoteBrowserDriver } from "./useRemoteBrowserDriver";

afterEach(cleanup);

function pausedSession(pauseReason: string | null): UseRemoteBrowserResult {
  return {
    status: "paused",
    frame: null,
    imageUrl: null,
    browserState: { pauseReason } as unknown as BrowserStateMessage,
    hello: null,
    error: null,
    client: null,
    reconnect: vi.fn(),
    sendAck: vi.fn(),
    confirmPresented: vi.fn(),
  };
}

describe("Show on computer (D17)", () => {
  it("offers Show on computer while the page is hidden, only when the host supports it", () => {
    const onShow = vi.fn();
    const { rerender } = render(<RemoteBrowser session={pausedSession("hidden")} onShowOnComputer={onShow} />);
    fireEvent.click(screen.getByTestId("remote-browser-show-on-computer"));
    expect(onShow).toHaveBeenCalledTimes(1);

    rerender(<RemoteBrowser session={pausedSession("hidden")} />);
    expect(screen.queryByTestId("remote-browser-show-on-computer")).toBeNull();

    rerender(<RemoteBrowser session={pausedSession(null)} onShowOnComputer={onShow} />);
    expect(screen.queryByTestId("remote-browser-show-on-computer")).toBeNull();
  });

  it("claims the driver lease and then sends show", async () => {
    const calls: string[] = [];
    const client = {
      sendCommand: vi.fn(async (request: { command: string; leaseEpoch: string }) => {
        calls.push(`command:${request.command}:${request.leaseEpoch}`);
        return { ok: true };
      }),
      claimDriver: vi.fn(async () => {
        calls.push("claim");
        return { leaseEpoch: "7" };
      }),
      releaseDriver: vi.fn().mockResolvedValue({}),
      onDriverChanged: vi.fn(() => () => {}),
      onError: vi.fn(() => () => {}),
      onClose: vi.fn(() => () => {}),
      heartbeat: vi.fn().mockResolvedValue({}),
    } as unknown as BrowserClient;
    let driver!: ReturnType<typeof useRemoteBrowserDriver>;
    function Harness() {
      driver = useRemoteBrowserDriver({
        client, browserId: "b1", subscriptionId: "sub-1", browserInstanceId: "bi1", desktopEpoch: "1", documentGeneration: "g1",
      });
      return null;
    }
    render(<Harness />);
    await act(async () => {
      await driver.show();
    });
    expect(calls).toEqual(["claim", "command:show:7"]);
  });
});
