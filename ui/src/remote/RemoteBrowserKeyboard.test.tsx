import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { RemoteBrowserKeyboard } from "./RemoteBrowserKeyboard";

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function setup() {
  const log: string[] = [];
  render(<RemoteBrowserKeyboard onText={(text) => log.push(text)} onKey={(key) => log.push(`<${key}>`)} />);
  const field = screen.getByTestId<HTMLTextAreaElement>("remote-browser-keyboard");
  const type = (value: string) => fireEvent.input(field, { target: { value } });
  return { log, field, type };
}

describe("remote browser keyboard", () => {
  it("sends composed text once, when the composition ends", () => {
    const { log, field, type } = setup();
    fireEvent.compositionStart(field);
    type("ㅎ");
    type("한");
    expect(log).toEqual([]);
    fireEvent.compositionEnd(field);
    fireEvent.keyDown(field, { key: "Enter" });
    expect(log).toEqual(["한", "<Enter>"]);
  });

  it("holds back a Korean syllable that is rewritten in place without composition events", () => {
    const { log, type } = setup();
    type("ㅎ");
    type("하");
    type("한");
    type("한ㄱ");
    type("한글");
    expect(log).toEqual(["한"]);
    act(() => {
      vi.runAllTimers();
    });
    expect(log).toEqual(["한", "글"]);
  });

  it("leaves app shortcuts alone", () => {
    const { log, field } = setup();
    expect(fireEvent.keyDown(field, { key: "Backspace", metaKey: true })).toBe(true);
    expect(fireEvent.keyDown(field, { key: "Backspace" })).toBe(false);
    expect(log).toEqual(["<Backspace>"]);
  });
});
