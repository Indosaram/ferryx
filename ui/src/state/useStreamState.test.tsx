import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invoke, channels } = vi.hoisted(() => ({
  invoke: vi.fn(),
  channels: [] as Array<{ onmessage: (payload: unknown) => void }>,
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  isTauri: () => true,
  Channel: class {
    onmessage: (payload: unknown) => void;
    constructor(handler: (payload: unknown) => void) {
      this.onmessage = handler;
      channels.push(this);
    }
  },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));

import { RemoteDesktopStatsOverlay } from "../components/RemoteDesktopStatsOverlay";
import { RD_FRAME_KIND_META, RD_FRAME_KIND_STATUS } from "../lib/remoteDesktop";
import { remoteDesktopStore, useRemoteDesktopSession } from "./remoteDesktopStore";
import { useStreamState } from "./useStreamState";

/** Delivers one JSON frame on the newest session's channel, as the backend does. */
function push(kind: number, payload: object): void {
  const body = new TextEncoder().encode(JSON.stringify(payload));
  const bytes = new Uint8Array(1 + body.length);
  bytes[0] = kind;
  bytes.set(body, 1);
  act(() => channels[channels.length - 1].onmessage(bytes));
}
const pushStatus = (state: string) => push(RD_FRAME_KIND_STATUS, { state, reason: null });
const pushRoute = (route: string, routeReason?: string) => push(RD_FRAME_KIND_META, { route, routeReason });

function Hud() {
  const session = useRemoteDesktopSession("host-1");
  const streamState = useStreamState("host-1");
  return <RemoteDesktopStatsOverlay rdSessionId={session?.rdSessionId ?? null} open visible streamState={streamState} />;
}

const connect = () => act(() => remoteDesktopStore.connect("host-1", "Studio"));
const badge = () => screen.queryByTestId("remote-desktop-stream-path");
const reconnecting = () => screen.queryByTestId("remote-desktop-stream-reconnecting");

beforeEach(() => {
  invoke.mockImplementation((command: string) => {
    if (command === "cmd_rd_connect") return Promise.resolve({ rdSessionId: `rd-${channels.length}` });
    // Telemetry never answers, so the badge cannot be depending on it.
    if (command === "cmd_rd_stats") return new Promise(() => undefined);
    return Promise.resolve(undefined);
  });
});

afterEach(() => {
  cleanup();
  remoteDesktopStore.reset();
  invoke.mockReset();
  channels.length = 0;
});

describe("useStreamState in the stats HUD", () => {
  it("shows the relay path with its reason, then the direct path once it takes over", async () => {
    render(<Hud />);
    await connect();
    pushStatus("connected");
    expect(badge()).toBeNull();

    pushRoute("relay", "direct probe failed");
    expect(badge()).toHaveTextContent(/^Relay \(direct probe failed\)$/);
    expect(reconnecting()).toBeNull();

    pushRoute("direct");
    expect(badge()).toHaveTextContent(/^Direct$/);
  });

  it("keeps the last path and marks it reconnecting while the channel is down", async () => {
    render(<Hud />);
    await connect();
    pushStatus("connected");
    pushRoute("relay", "direct probe failed");

    pushStatus("reconnecting");
    expect(badge()).toHaveTextContent(/^Relay \(direct probe failed\)$/);
    expect(reconnecting()).toHaveTextContent("Reconnecting…");

    pushStatus("connected");
    expect(badge()).toHaveTextContent(/^Relay \(direct probe failed\)$/);
    expect(reconnecting()).toBeNull();
  });

  it("does not carry an ended session's path into the next one", async () => {
    render(<Hud />);
    await connect();
    pushStatus("connected");
    pushRoute("relay", "direct probe failed");
    pushStatus("ended");

    await connect();
    pushStatus("connected");
    expect(screen.getByTestId("remote-desktop-stats-overlay")).toBeInTheDocument();
    expect(badge()).toBeNull();
  });
});
