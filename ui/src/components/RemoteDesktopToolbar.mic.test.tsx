import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invoke, events } = vi.hoisted(() => ({
  invoke: vi.fn(),
  events: new Map<string, (event: { payload: unknown }) => void>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke, isTauri: () => true, Channel: class {} }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    events.set(name, handler);
    return () => undefined;
  }),
}));

import fixtures from "../devtools/fixtures/rd-mic-states.json";
import { __resetRdMicForTests, RD_MIC_STATE_EVENT } from "../lib/remoteDesktop";
import { RemoteDesktopToolbar } from "./RemoteDesktopToolbar";

function emit(name: keyof typeof fixtures, overrides: Record<string, unknown> = {}) {
  act(() => {
    events.get(RD_MIC_STATE_EVENT)?.({ payload: { ...fixtures[name], rdSessionId: "rd-1", ...overrides } });
  });
}

function toolbar(connected: boolean) {
  return (
    <RemoteDesktopToolbar
      rdSessionId="rd-1"
      connected={connected}
      playoutMode="immediate"
      scaleMode="fit"
      audioMuted={false}
      audioVolume={1}
      statsOpen={false}
      pointerLocked={false}
      onPlayoutModeChange={() => undefined}
      onScaleModeChange={() => undefined}
      onAudioChange={() => undefined}
      onToggleStats={() => undefined}
      onTogglePointerLock={() => undefined}
    />
  );
}

const mount = () => render(toolbar(true));

const mic = () => screen.getByTestId("rd-mic-toggle");
const micCalls = () => invoke.mock.calls.filter(([command]) => command === "cmd_rd_set_mic");

beforeEach(() => {
  invoke.mockReset().mockResolvedValue(undefined);
  events.clear();
  __resetRdMicForTests();
});
afterEach(cleanup);

describe("RemoteDesktopToolbar microphone", () => {
  it("is off and inert until the backend reports a microphone", () => {
    mount();
    expect(mic()).toHaveAttribute("aria-disabled", "true");
    expect(mic()).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(mic());
    expect(micCalls()).toEqual([]);
  });

  it.each(["peer_unsupported", "not_granted", "not_installed", "needs_update", "host_unsupported"] as const)(
    "blocks the switch and explains %s",
    (reason) => {
      mount();
      emit(reason);
      expect(mic()).toHaveAttribute("aria-disabled", "true");
      expect(mic()).toHaveAccessibleDescription(screen.getByTestId("rd-mic-notice").textContent ?? "missing");
      expect(screen.getByTestId("rd-mic-notice")).toHaveAttribute("data-mic-reason", reason);
      fireEvent.click(mic());
      expect(micCalls()).toEqual([]);
    },
  );

  it("gives every reason its own text", () => {
    mount();
    const texts = Object.keys(fixtures)
      .filter((name) => name !== "off" && name !== "on")
      .map((name) => {
        emit(name as keyof typeof fixtures);
        return mic().getAttribute("title");
      });
    expect(new Set(texts).size).toBe(8);
  });

  it.each(["permission_denied", "device_error", "other_pane_active"] as const)("lets the viewer switch it on after %s", (reason) => {
    mount();
    emit(reason);
    expect(mic()).toHaveAttribute("aria-disabled", "false");
    fireEvent.click(mic());
    expect(micCalls()).toEqual([["cmd_rd_set_mic", { rdSessionId: "rd-1", enabled: true }]]);
  });

  it("turns on only on a click and off on the next", () => {
    mount();
    emit("off");
    expect(micCalls()).toEqual([]);
    fireEvent.click(mic());
    expect(micCalls()).toEqual([["cmd_rd_set_mic", { rdSessionId: "rd-1", enabled: true }]]);
    emit("on");
    fireEvent.click(mic());
    expect(micCalls()[1]).toEqual(["cmd_rd_set_mic", { rdSessionId: "rd-1", enabled: false }]);
  });

  it("shows a live state with a level ring that follows the input", () => {
    mount();
    emit("on");
    expect(mic()).toHaveAttribute("data-mic-live", "true");
    expect(mic()).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("rd-mic-level")).toHaveAttribute("data-level", "0.70");
    emit("on", { levelDb: -60 });
    expect(screen.getByTestId("rd-mic-level")).toHaveAttribute("data-level", "0.00");
    emit("off");
    expect(mic()).toHaveAttribute("data-mic-live", "false");
    expect(screen.queryByTestId("rd-mic-level")).toBeNull();
  });

  it("does not stay pressed or live once the session is gone", () => {
    const view = mount();
    emit("on");
    view.rerender(toolbar(false));
    expect(mic()).toHaveAttribute("aria-pressed", "false");
    expect(mic()).toHaveAttribute("data-mic-live", "false");
  });

  it("opens the OS microphone privacy setting when access is refused", async () => {
    invoke.mockResolvedValue({ opened: true, target: "microphone", reason: null });
    mount();
    emit("permission_denied");
    fireEvent.click(screen.getByRole("button", { name: "Open microphone settings" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("cmd_permissions_open_settings", { target: "microphone" }));
  });

  it("ignores another session's microphone state", () => {
    mount();
    emit("on", { rdSessionId: "rd-2" });
    expect(mic()).toHaveAttribute("aria-pressed", "false");
  });
});
