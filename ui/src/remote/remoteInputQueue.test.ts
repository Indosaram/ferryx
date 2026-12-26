// @vitest-environment node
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
    const { push } = createRemoteInputQueue(async (input) => sent.push(input), vi.fn());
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
    const { push } = createRemoteInputQueue(send, onError);
    push({ command: "insertText", text: "a" });
    push({ command: "insertText", text: "b" });
    await vi.runAllTimersAsync();
    expect(onError).toHaveBeenCalledTimes(1);
    push({ command: "insertText", text: "c" });
    await vi.runAllTimersAsync();
    expect(send.mock.calls.map(([input]) => input.text)).toEqual(["a", "c"]);
  });

  it("runs a click between the input before it and the input after it", async () => {
    const log: string[] = [];
    const { push, run } = createRemoteInputQueue(async (input) => {
      if (input.command === "insertText") log.push(input.text);
    }, vi.fn());
    push({ command: "insertText", text: "a" });
    push({ command: "insertText", text: "b" });
    const clicked = run(async () => log.push("<click>"));
    push({ command: "insertText", text: "c" });
    push({ command: "insertText", text: "d" });
    await vi.runAllTimersAsync();
    await clicked;
    expect(log).toEqual(["a", "b", "<click>", "cd"]);
  });

  it("rejects a waiting click when the input before it fails", async () => {
    const error = new Error("gone");
    const onError = vi.fn();
    const click = vi.fn().mockResolvedValue(undefined);
    const { push, run } = createRemoteInputQueue(vi.fn().mockRejectedValue(error), onError);
    push({ command: "insertText", text: "a" });
    const refused = expect(run(click)).rejects.toBe(error);
    await vi.runAllTimersAsync();
    await refused;
    expect(click).not.toHaveBeenCalled();
    expect(onError).toHaveBeenCalledTimes(1);
  });

  it("reports a failed click to its caller only and drops the text meant for its field", async () => {
    const error = new Error("refused");
    const send = vi.fn().mockResolvedValue(undefined);
    const onError = vi.fn();
    const { push, run } = createRemoteInputQueue(send, onError);
    const refused = expect(run(vi.fn().mockRejectedValue(error))).rejects.toBe(error);
    push({ command: "insertText", text: "a" });
    await vi.runAllTimersAsync();
    await refused;
    expect(send).not.toHaveBeenCalled();
    expect(onError).not.toHaveBeenCalled();
  });
});
