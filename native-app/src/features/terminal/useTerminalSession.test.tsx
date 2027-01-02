import { act, renderHook } from "@testing-library/react-native";

import type { Link } from "../../connection/link";
import { type Clock } from "../../connection/types";
import { createTerminalSession } from "./session";
import { useTerminalSession } from "./useTerminalSession";

jest.mock("./session", () => ({ createTerminalSession: jest.fn() }));
jest.mock("../../connection/ConnectionProvider", () => {
  const engine = { input: () => ({}) };
  return { useEngine: () => engine };
});

const handlers = { current: { onGrid() {}, onSearch() {}, onReady() {} } };
const link = {} as Link;
const clock = {} as Clock;
const SMALL = { cols: 50, rows: 30 };
const WIDE = { cols: 90, rows: 20 };

const made: { told: unknown[]; typed: string[]; closed: boolean }[] = [];
beforeEach(() => {
  made.length = 0;
  jest.mocked(createTerminalSession).mockImplementation(() => {
    const one: (typeof made)[number] = { told: [], typed: [], closed: false };
    made.push(one);
    return {
      subscribe: () => () => undefined,
      view: () => null,
      size: () => one.told.at(-1),
      fit: (size: unknown) => void one.told.push(size),
      send: (text: string) => void one.typed.push(text),
      close: () => void (one.closed = true),
    } as unknown as ReturnType<typeof createTerminalSession>;
  });
});

const used = () =>
  renderHook(({ sessionId, followsHost }: { sessionId: string; followsHost: boolean }) => useTerminalSession(link, { kind: "account", sessionId, daemonEpoch: "7" }, handlers, clock, followsHost), {
    initialProps: { sessionId: "one", followsHost: false },
  });

it("what is typed while the terminal opens reaches it, in order", async () => {
  const { result } = await used();
  const before = result.current;
  before.send("a");
  await act(async () => before.fit(SMALL, false));
  before.send("b");
  result.current.send("c");
  expect(made.map(({ typed }) => typed.join(""))).toEqual(["abc"]);
});

it("what was typed for one terminal never goes to another", async () => {
  const { result, rerender } = await used();
  result.current.send("rm -rf build");
  await rerender({ sessionId: "two", followsHost: false });
  await act(async () => result.current.fit(SMALL, false));
  expect(made.map(({ typed }) => typed)).toEqual([[]]);
});

it("what is typed as the terminal opens anew goes to the new one", async () => {
  const { result, rerender } = await used();
  await act(async () => result.current.fit(SMALL, false));
  const before = result.current;
  await rerender({ sessionId: "one", followsHost: true });
  before.send("a");
  expect(made.map(({ typed, closed }) => [typed, closed])).toEqual([[[], true], [["a"], false]]);
});

it("the terminal that is opened anew starts with the size the view has now", async () => {
  const { result, rerender } = await used();
  const before = result.current;
  await act(async () => before.fit(SMALL, false));
  before.fit(WIDE, false);
  await rerender({ sessionId: "one", followsHost: true });
  expect(made.map(({ told }) => told)).toEqual([[SMALL, WIDE], [WIDE]]);
});
