import { describe, expect, it, vi } from "vitest";

const core = vi.hoisted(() => ({
  invoke: vi.fn(async (_command: string, _args?: unknown) => undefined),
}));

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => true,
  invoke: core.invoke,
  Channel: class {},
}));

const backend = vi.hoisted(() => ({
  setTerminalOutputListening: vi.fn(async (_sessionId: string, _listening: boolean) => undefined),
}));

vi.mock("./tauri", () => ({
  attachTerminal: vi.fn(),
  onTerminalLifecycle: vi.fn(async () => () => undefined),
  setTerminalOutputListening: backend.setTerminalOutputListening,
}));

import { TerminalEventBus } from "./terminalEvents";

function settled(bus: TerminalEventBus): Promise<void> {
  return (bus as unknown as { outputInterestQueue: Promise<void> }).outputInterestQueue;
}

function listeningCalls(sessionId: string) {
  return backend.setTerminalOutputListening.mock.calls.filter(([id]) => id === sessionId);
}

describe("terminalEventBus output listener registration", () => {
  it("asks the backend for a session's bytes once, after registering the binary channel", async () => {
    const bus = new TerminalEventBus();
    const first = bus.subscribeOutput("interest-once", () => undefined, false);
    const second = bus.subscribeOutput("interest-once", () => undefined, false);
    await settled(bus);

    expect(listeningCalls("interest-once")).toEqual([["interest-once", true]]);
    const channelCall = core.invoke.mock.calls.findIndex(([command]) => command === "cmd_terminal_output_channel");
    expect(channelCall).toBeGreaterThanOrEqual(0);
    const listenCall = backend.setTerminalOutputListening.mock.calls.findIndex(([id]) => id === "interest-once");
    expect(core.invoke.mock.invocationCallOrder[channelCall]).toBeLessThan(
      backend.setTerminalOutputListening.mock.invocationCallOrder[listenCall]!,
    );

    first();
    await settled(bus);
    expect(listeningCalls("interest-once")).toHaveLength(1);

    second();
    await settled(bus);
    expect(listeningCalls("interest-once")).toEqual([["interest-once", true], ["interest-once", false]]);
  });

  it("sends nothing for a listener that left before its update ran", async () => {
    const bus = new TerminalEventBus();
    const unsubscribe = bus.subscribeOutput("interest-brief", () => undefined, false);
    unsubscribe();
    await settled(bus);

    expect(listeningCalls("interest-brief")).toEqual([]);
  });

  it("releases the backend byte stream when the session is cleared", async () => {
    const bus = new TerminalEventBus();
    bus.subscribeOutput("interest-cleared", () => undefined, false);
    await settled(bus);
    bus.clearSession("interest-cleared");
    await settled(bus);

    expect(listeningCalls("interest-cleared")).toEqual([["interest-cleared", true], ["interest-cleared", false]]);
  });
});
