import { beforeEach, describe, expect, it, vi } from "vitest";

import { remoteHostStore } from "../state/remoteHostStore";
import { openPairedBrowserSocket } from "./pairedBrowserSocket";

const { invoke, channels } = vi.hoisted(() => ({
  invoke: vi.fn(),
  channels: [] as Array<(message: ArrayBuffer) => void>,
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  isTauri: () => true,
  Channel: class {
    constructor(handler: (message: ArrayBuffer) => void) {
      channels.push(handler);
    }
  },
}));

const message = (kind: number, text = "") => new Uint8Array([kind, ...new TextEncoder().encode(text)]).buffer;

beforeEach(() => {
  channels.length = 0;
  invoke.mockReset();
  remoteHostStore.setHosts([{
    hostId: "pro", name: "Pro", address: "", transport: "relay", authStatus: "paired", online: true, generation: "3",
  }]);
});

describe("paired browser socket", () => {
  it("keeps the greeting that arrives before a handler, then reports the close once", async () => {
    invoke.mockImplementation(async () => {
      channels[0]!(message(2, "hello"));
      return "stream-1";
    });
    const socket = await openPairedBrowserSocket("pro", "tab-1");
    expect(invoke).toHaveBeenCalledWith("cmd_paired_browser_attach", expect.objectContaining({
      hostId: "pro", generation: "3", browserId: "tab-1",
    }));
    const received: unknown[] = [];
    socket.onmessage = (event) => received.push(typeof event.data === "string" ? event.data : [...(event.data as Uint8Array)]);
    channels[0]!(message(1, "frame"));
    expect(received).toEqual(["hello", [...new TextEncoder().encode("frame")]]);

    const onclose = vi.fn();
    socket.onclose = onclose;
    channels[0]!(message(0));
    channels[0]!(message(0));
    expect(onclose).toHaveBeenCalledTimes(1);
    expect(socket.readyState).toBe(3);
  });

  it("sends one message at a time, in order", async () => {
    let releaseFirst = () => {};
    const sent: string[] = [];
    invoke.mockImplementation((command: string, args: { text: string }) => {
      if (command !== "cmd_paired_browser_send") return Promise.resolve("stream-1");
      sent.push(args.text);
      return args.text === "a" ? new Promise<void>((resolve) => { releaseFirst = resolve; }) : Promise.resolve();
    });
    const socket = await openPairedBrowserSocket("pro", "tab-1");
    socket.send("a");
    socket.send("b");
    await vi.waitFor(() => expect(sent).toEqual(["a"]));
    releaseFirst();
    await vi.waitFor(() => expect(sent).toEqual(["a", "b"]));
  });

  it("keeps the code of a refused attach", async () => {
    invoke.mockRejectedValue({ code: "DAEMON_UPDATE_REQUIRED", machineError: null, requestId: null, ambiguous: false });
    await expect(openPairedBrowserSocket("pro", "tab-1")).rejects.toMatchObject({ code: "DAEMON_UPDATE_REQUIRED" });
  });

  it("reads a refusal of one tab as a tab the host no longer shares", async () => {
    invoke.mockRejectedValue({ code: "BROWSER_FORBIDDEN" });
    await expect(openPairedBrowserSocket("pro", "tab-1")).rejects.toMatchObject({ code: "BROWSER_NOT_FOUND" });
  });
});
