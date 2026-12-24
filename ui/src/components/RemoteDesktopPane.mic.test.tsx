import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invoke, events, renders, channels } = vi.hoisted(() => ({
  invoke: vi.fn(),
  channels: [] as Array<(payload: unknown) => void>,
  events: new Map<string, (event: { payload: unknown }) => void>(),
  renders: { pane: 0 },
}));
// The pane reads the platform on every render, which makes this a render counter for it.
vi.mock("../lib/shortcuts", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/shortcuts")>()),
  isMacShortcutPlatform: () => {
    renders.pane += 1;
    return false;
  },
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  isTauri: () => true,
  Channel: class {
    constructor(handler: (payload: unknown) => void) {
      channels.push(handler);
    }
  },
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    events.set(name, handler);
    return () => undefined;
  }),
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ isFullscreen: async () => false, setFullscreen: async () => undefined }),
}));

import fixtures from "../devtools/fixtures/rd-mic-states.json";
import { __resetRdMicForTests, RD_FRAME_KIND_STATUS, RD_MIC_STATE_EVENT } from "../lib/remoteDesktop";
import { RD_MIC_DEVICE_STORAGE_KEY } from "../lib/storageKeys";
import { remoteDesktopStore } from "../state/remoteDesktopStore";
import { RemoteDesktopPane } from "./RemoteDesktopPane";

function emit(name: keyof typeof fixtures, overrides: Record<string, unknown> = {}) {
  act(() => {
    events.get(RD_MIC_STATE_EVENT)?.({ payload: { ...fixtures[name], rdSessionId: "rd-1", ...overrides } });
  });
}

const calls = (name: string) => invoke.mock.calls.filter(([command]) => command === name).map(([, args]) => args);

async function mount() {
  const view = render(<RemoteDesktopPane hostId="host-1" label="Studio" visible />);
  await waitFor(() => expect(remoteDesktopStore.getSession("host-1")?.rdSessionId).toBe("rd-1"));
  const status = new TextEncoder().encode(JSON.stringify({ state: "connected", reason: null }));
  act(() => channels.at(-1)?.(Uint8Array.of(RD_FRAME_KIND_STATUS, ...status)));
  return view;
}

beforeEach(() => {
  window.localStorage.clear();
  events.clear();
  channels.length = 0;
  __resetRdMicForTests();
  invoke.mockReset().mockImplementation(async (command: string) => {
    if (command === "cmd_rd_connect") return { rdSessionId: "rd-1" };
    if (command === "cmd_rd_surface_attach") return { backend: "canvas2d", reason: "mock" };
    if (command === "cmd_rd_list_mic_devices") return [{ name: "Desk Mic", isDefault: true }, { name: "Headset", isDefault: false }];
    return undefined;
  });
});
afterEach(() => {
  cleanup();
  remoteDesktopStore.reset();
  window.localStorage.clear();
});

describe("RemoteDesktopPane microphone", () => {
  it("never turns the microphone on by itself, on a new session or a restored pane", async () => {
    window.localStorage.setItem(RD_MIC_DEVICE_STORAGE_KEY, "Headset");
    const first = await mount();
    emit("off");
    first.unmount();
    await mount();
    emit("not_granted");
    emit("off");
    expect(calls("cmd_rd_set_mic")).toEqual([]);
  });

  it("applies the saved device once the session's microphone exists, without enabling it", async () => {
    window.localStorage.setItem(RD_MIC_DEVICE_STORAGE_KEY, "Headset");
    await mount();
    expect(calls("cmd_rd_set_mic_device")).toEqual([]);
    emit("off");
    expect(calls("cmd_rd_set_mic_device")).toEqual([{ rdSessionId: "rd-1", deviceName: "Headset" }]);
    emit("off", { levelDb: -20 });
    expect(calls("cmd_rd_set_mic_device")).toHaveLength(1);
    expect(calls("cmd_rd_set_mic")).toEqual([]);
  });

  it("lists input devices with Session details and remembers the choice", async () => {
    await mount();
    emit("off");
    expect(calls("cmd_rd_list_mic_devices")).toEqual([]);
    fireEvent.click(screen.getByTestId("rd-session-details-toggle"));
    const picker = screen.getByRole("combobox", { name: "Microphone input device" });
    await waitFor(() => expect(screen.getByRole("option", { name: "Desk Mic (Default)" })).toBeInTheDocument());
    fireEvent.change(picker, { target: { value: "Headset" } });
    await waitFor(() => expect(window.localStorage.getItem(RD_MIC_DEVICE_STORAGE_KEY)).toBe("Headset"));
    expect(calls("cmd_rd_set_mic_device")).toEqual([{ rdSessionId: "rd-1", deviceName: "Headset" }]);
  });

  it("re-renders the microphone controls, not the pane, for a level update", async () => {
    await mount();
    emit("on");
    const before = renders.pane;
    emit("on", { levelDb: -6 });
    expect(screen.getAllByTestId("rd-mic-level")[0]).toHaveAttribute("data-level", "0.90");
    expect(renders.pane).toBe(before);
  });
});
