import { beforeEach, describe, expect, it, vi } from "vitest";

const toast = vi.fn();
const takeOverTerminalInput = vi.fn(() => Promise.resolve());
let report: (held: { sessionId: string; holder: string }) => void = () => {};

vi.mock("../components/ui/sonner", () => ({ toast: (...args: unknown[]) => toast(...args) }));
vi.mock("./tauri", () => ({
  listenInputHeld: (handler: typeof report) => {
    report = handler;
    return Promise.resolve(() => {});
  },
  takeOverTerminalInput: (id: string) => takeOverTerminalInput(...([id] as [])),
}));

const { initInputHeldToasts } = await import("./inputHeldToast");

describe("initInputHeldToasts", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("offers to take over the refused terminal, once per terminal", () => {
    initInputHeldToasts();
    report({ sessionId: "s1", holder: "phone" });
    report({ sessionId: "s1", holder: "phone" });

    const options = toast.mock.calls[1][1] as { id: string; action: { onClick: () => void } };
    expect(options.id).toBe((toast.mock.calls[0][1] as { id: string }).id);
    options.action.onClick();
    expect(takeOverTerminalInput).toHaveBeenCalledWith("s1");
  });
});
