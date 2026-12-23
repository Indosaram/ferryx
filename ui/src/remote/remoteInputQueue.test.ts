import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createRemoteInputQueue, type RemoteInput } from "./remoteInputQueue";

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
});

describe("remote input queue", () => {
  it("merges what arrives while an input is in flight and keeps the order", async () => {
    const sent: RemoteInput[] = [];
    const push = createRemoteInputQueue(async (input) => sent.push(input), vi.fn());
    push({ command: "insertText", text: "a" });
    push({ command: "insertText", text: "b" });
    push({ command: "insertText", text: "c" });
    push({ command: "keypress", key: "Backspace", repeat: 1 });
    push({ command: "keypress", key: "Backspace", repeat: 1 });
    push({ command: "scroll", u: 0.1, v: 0.1, deltaX: 0, deltaY: 10 });
    push({ command: "scroll", u: 0.2, v: 0.2, deltaX: 1, deltaY: 20 });
    await vi.runAllTimersAsync();
    expect(sent).toEqual([
      { command: "insertText", text: "a" },
      { command: "insertText", text: "bc" },
      { command: "keypress", key: "Backspace", repeat: 2 },
      { command: "scroll", u: 0.2, v: 0.2, deltaX: 1, deltaY: 30 },
    ]);
  });

  it("drops what was waiting when an input fails, then accepts new input", async () => {
    const send = vi.fn().mockRejectedValueOnce(new Error("gone")).mockResolvedValue(undefined);
    const onError = vi.fn();
    const push = createRemoteInputQueue(send, onError);
    push({ command: "insertText", text: "a" });
    push({ command: "insertText", text: "b" });
    await vi.runAllTimersAsync();
    expect(onError).toHaveBeenCalledTimes(1);
    push({ command: "insertText", text: "c" });
    await vi.runAllTimersAsync();
    expect(send.mock.calls.map(([input]) => input.text)).toEqual(["a", "c"]);
  });
});
