import { act, fireEvent, screen } from "@testing-library/react-native";
import { Linking, View } from "react-native";

import type { PastedImage, TerminalRef, TerminalViewProps } from "../../../modules/ferryx-terminal";
import { strings } from "../../strings";
import type { FakeSocket } from "../../connection/testing/fakes";
import { openRow } from "../testing/phone";
import { agent, studioPhone } from "../worktrees/screenTesting";
import { answer, session } from "../worktrees/testing";

// The view is native. This one does what its tests in modules/ferryx-terminal hold the real ones to.
const mockView = {
  props: {} as TerminalViewProps,
  frames: [] as string[],
  calls: [] as string[],
  clipboard: null as string | PastedImage | null,
  matches: [] as { row: number; text: string; startCol: number; endCol: number }[],
  copied: [] as string[],
};
const event = <T,>(nativeEvent: T) => ({ nativeEvent }) as never;
jest.mock("../../../modules/ferryx-terminal", () => {
  const { createElement, useImperativeHandle } = jest.requireActual("react");
  const reactNative = jest.requireActual("react-native");
  return {
    Terminal: { copy: async (text: string) => void mockView.copied.push(text), readImage: async () => "AAAA", discardImage: async () => undefined },
    LineKeys: ({ onLineBreak, children, ...rest }: { onLineBreak: () => void; children: unknown }) =>
      createElement(reactNative.View, { ...rest, testID: "line-keys", onAccessibilityAction: onLineBreak }, children),
    TerminalView({ ref, ...props }: TerminalViewProps) {
      mockView.props = props;
      useImperativeHandle(ref, (): TerminalRef => ({
        async applyFrame(message) { mockView.frames.push(message); return 1; },
        async reset() {},
        async send(data) { if (data) mockView.props.onInput({ nativeEvent: { data, timeStamp: 0, written: true } } as never); else mockView.calls.push("flush"); },
        async focus() { mockView.calls.push("focus"); },
        async blur() { mockView.calls.push("blur"); },
        async copyScreen() { mockView.calls.push("copyScreen"); return mockView.frames.length > 0; },
        async pasteClipboard() {
          const { clipboard } = mockView;
          if (clipboard === null) return false;
          if (typeof clipboard === "string") mockView.props.onPaste?.({ nativeEvent: { text: clipboard } } as never);
          else mockView.props.onPasteImage?.({ nativeEvent: clipboard } as never);
          return true;
        },
        async find() { return mockView.matches; },
      }), []);
      return createElement(reactNative.View, { testID: props.testID });
    },
  };
});

const say = strings.terminal;
const { dock } = say;
const GRID = '{"type":"grid","cols":50,"rows":30}';

beforeEach(() => void Object.assign(mockView, { frames: [], calls: [], clipboard: null, matches: [], copied: [] }));
afterEach(() => jest.restoreAllMocks());

async function opened({ routes = {}, sessions = [agent("one"), agent("two")], attach = true }: { routes?: NonNullable<Parameters<typeof studioPhone>[0]>["routes"]; sessions?: ReturnType<typeof session>[]; attach?: boolean } = {}) {
  const { phone, studio } = await studioPhone({ sessions, routes });
  const sockets: FakeSocket[] = [];
  const openSocket = studio.connection.openSocket.bind(studio.connection);
  studio.connection.openSocket = async (path) => {
    const socket = (await openSocket(path)) as FakeSocket;
    if (path.includes("/terminal/")) sockets.push(socket);
    return socket;
  };
  await openRow("session:one");
  await screen.findByTestId("session");
  const socket = () => sockets.at(-1)!;
  const sent = (type: string) => socket().sent.map((text) => (text.startsWith("{") ? JSON.parse(text) : { type: "write", data: text })).filter((message) => message.type === type);
  const written = () => sent("write").map(({ data }) => data).join("");
  await fireEvent(screen.getByTestId("terminal"), "layout", {});
  await act(async () => mockView.props.onGeometryChange?.(event({ cols: 50, rows: 30 })));
  await phone.settled();
  const say_ = async (...messages: (object | string)[]) => {
    await act(async () => messages.forEach((message) => socket().say(message)));
    await phone.settled();
  };
  if (attach) await say_({ type: "attached", generation: 1, endSequence: "4", target: { sessionId: "one", daemonEpoch: "7" } }, GRID);
  return {
    phone, studio, socket, sent, written, say: say_,
    async type(data: string) {
      await act(async () => mockView.props.onInput(event({ data, timeStamp: 0, written: false })));
      await phone.settled();
    },
    async does(run: () => void) {
      await act(async () => run());
      await phone.settled();
    },
    async menu(entry: string) {
      await fireEvent(screen.getByTestId("terminal-options", { includeHiddenElements: true }).parent!, "accessibilityAction", { nativeEvent: { actionName: entry } });
      await phone.settled();
    },
  };
}

const touch = (pageY = 0, pageX = 0) => ({ nativeEvent: { pageX, pageY } });
const key = (name: string) => screen.getByLabelText(name, { exact: true });
async function tap(name: string) {
  await fireEvent(key(name), "responderGrant", touch());
  await fireEvent(key(name), "responderRelease", touch());
}

describe("opening", () => {
  it("attaches to the run of its session, tells the size and shows the screen", async () => {
    const t = await opened({ attach: false });
    screen.getByText(say.connecting);
    expect(t.socket().path).toContain("/api/v1/terminal/one?daemonEpoch=7&render=grid");
    await t.say({ type: "attached", generation: 1, endSequence: "4", target: { sessionId: "one", daemonEpoch: "7" } }, GRID);
    expect(mockView.frames).toEqual([GRID]);
    expect(t.sent("resize")).toEqual([{ type: "resize", cols: 50, rows: 30, generation: 1 }]);
    expect(screen.queryByText(say.connecting)).toBeNull();
    expect(mockView.calls).not.toContain("focus");
  });

  it("looks like the terminal of the computer", async () => {
    await opened({ routes: { "GET /api/v1/terminal/preferences": () => answer({ fontSize: 16, fontFamily: "Menlo", theme: { background: "#101010" } }) } });
    expect(mockView.props).toMatchObject({ fontSize: 16, fontFamilies: ["Menlo"], theme: { background: "#101010" } });
  });

  it("says that output was skipped", async () => {
    const t = await opened();
    await t.say({ type: "replayGap" }, GRID);
    screen.getByText(say.skipped);
  });

  it("a swipe opens the next terminal of the worktree", async () => {
    const t = await opened();
    await t.does(() => mockView.props.onSwipe?.(event({ direction: "previous" as const })));
    screen.getByText(strings.sessions.position(1, 2));
    await t.does(() => mockView.props.onSwipe?.(event({ direction: "next" as const })));
    screen.getByText(strings.sessions.position(2, 2));
  });
});

describe("the end of a terminal", () => {
  it("shows the exit code", async () => {
    const t = await opened();
    await t.say({ type: "exit", target: { sessionId: "one", daemonEpoch: "7" }, exit: { code: 2 } });
    screen.getByText("This terminal has exited (code 2).");
    expect(screen.queryByText(say.retry)).toBeNull();
  });

  it("names who holds it and takes it over when asked", async () => {
    const t = await opened({ attach: false });
    const refusal = Object.assign(new Error("held"), { code: "CONTROL_CONFLICT", status: 409, detail: "Mac Studio", takeoverSupported: true });
    t.studio.refuseSockets(refusal);
    await t.does(() => t.socket().end());
    await t.phone.pass(1_000);
    screen.getByText(say.ended.inUse);
    screen.getByText(/Held by Mac Studio/);
    t.studio.refuseSockets(null);
    await fireEvent.press(screen.getByText(say.ended.takeOver));
    await t.phone.settled();
    expect(t.socket().path).toContain("takeover=1");
  });
});

describe("keys", () => {
  it.each([[dock.esc, "\u001b"], [dock.tab, "\t"], [dock.up, "\u001b[A"], [dock.down, "\u001b[B"], [dock.left, "\u001b[D"], [dock.right, "\u001b[C"], [dock.backspace, "\u007f"], [dock.enter, "\r"]])("%s is sent", async (name, bytes) => {
    const t = await opened();
    await tap(name);
    await t.phone.settled();
    expect(t.written()).toBe(bytes);
  });

  it("the waiting modifiers change the next key or letter, and none after it", async () => {
    const t = await opened();
    await tap(dock.ctrl);
    await t.type("한");
    await t.type("a");
    await t.type("a");
    await tap(dock.alt);
    await tap(dock.left);
    await tap(dock.left);
    await t.phone.settled();
    expect(t.written()).toBe("한\u0001a\u001b[1;3D\u001b[D");
  });

  it("a modifier that is tapped twice stays until it is tapped again", async () => {
    const t = await opened();
    await tap(dock.ctrl);
    await tap(dock.ctrl);
    expect(key(dock.ctrl).props.accessibilityValue).toEqual({ text: dock.locked });
    await t.type("a");
    await t.type("b");
    await tap(dock.ctrl);
    await t.type("c");
    expect(t.written()).toBe("\u0001\u0002c");
  });

  it("a held modifier locks; a held arrow repeats after 380 ms, every 55 ms", async () => {
    const t = await opened();
    jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] });
    await fireEvent(key(dock.shift), "responderGrant", touch());
    await act(async () => jest.advanceTimersByTime(400));
    await fireEvent(key(dock.shift), "responderRelease", touch());
    expect(key(dock.shift).props.accessibilityValue).toEqual({ text: dock.locked });
    await tap(dock.shift);
    await fireEvent(key(dock.down), "responderGrant", touch());
    await act(async () => jest.advanceTimersByTime(379));
    expect(t.written()).toBe("");
    await act(async () => jest.advanceTimersByTime(1 + 55 * 2));
    await fireEvent(key(dock.down), "responderRelease", touch());
    await act(async () => jest.advanceTimersByTime(1_000));
    jest.useRealTimers();
    await t.phone.settled();
    expect(t.written()).toBe("\u001b[B".repeat(3));
  });

  it.each([[dock.left, "\u001b[H"], [dock.up, "\u001b[5~"], [dock.down, "\u001b[6~"], [dock.right, "\u001b[F"]])("a swipe up on %s", async (name, bytes) => {
    const t = await opened();
    await fireEvent(key(name), "responderGrant", touch(100));
    await fireEvent(key(name), "responderMove", touch(73));
    await fireEvent(key(name), "responderMove", touch(72));
    await fireEvent(key(name), "responderRelease", touch(60));
    await t.phone.settled();
    expect(t.written()).toBe(bytes);
  });

  it("Ctrl-C interrupts after what the keyboard still held", async () => {
    const t = await opened();
    await tap(dock.interrupt);
    await t.phone.settled();
    expect(t.sent("signal")).toEqual([{ type: "signal", signal: "interrupt", generation: 1 }]);
    await t.does(() => mockView.props.onInput(event({ data: "값\u0003", timeStamp: 0, written: true })));
    expect(t.written()).toBe("값");
    expect(t.sent("signal")).toHaveLength(2);
  });

  it("More has the symbols, pages and chords, and the keys for agents", async () => {
    const t = await opened();
    await tap(dock.more);
    for (const name of ["|", dock.swipe.PgUp, "Ctrl+Z", "Shift+Tab"]) await tap(name);
    await tap("Agent Q&A");
    await tap("/answer");
    await t.phone.settled();
    expect(t.written()).toMatch(/^\|\u001b\[5~\u001a\u001b\[Z\/answer/);
    await tap(dock.less);
    expect(screen.queryByLabelText("/answer")).toBeNull();
  });

  it("the arrow pad moves the cursor as far as the finger goes", async () => {
    const t = await opened();
    await tap(dock.more);
    await tap(dock.pad);
    const pad = screen.getByTestId("arrow-pad", { includeHiddenElements: true });
    await fireEvent(pad, "responderGrant", touch(0, 0));
    await fireEvent(pad, "responderMove", touch(0, 13));
    await fireEvent(pad, "responderMove", touch(0, 40));
    await fireEvent(pad, "responderMove", touch(0, 55));
    await t.phone.settled();
    expect(t.written()).toBe("\u001b[C".repeat(3));
  });

  it("the mini dock keeps four keys, goes to a side and opens the whole dock again", async () => {
    const t = await opened();
    await tap(dock.more);
    await tap(dock.mini);
    expect(screen.queryByLabelText(dock.tab)).toBeNull();
    await tap(dock.ctrl);
    await tap(dock.enter);
    const handle = screen.getByTestId("mini-dock-handle");
    await fireEvent(handle, "responderGrant", touch(0, 380));
    await fireEvent(handle, "responderRelease", touch(0, -1));
    expect(screen.getByTestId("mini-dock")).toHaveStyle({ left: 8 });
    await tap(dock.expand);
    key(dock.tab);
    await t.phone.settled();
    expect(t.written()).toBe("\r");
  });

  it("the keyboard can be hidden", async () => {
    await opened();
    await tap(dock.hideKeyboard);
    expect(mockView.calls).toContain("blur");
  });

  it("the keys a person chose get a row of their own, which is still there after a start", async () => {
    const t = await opened();
    await tap(dock.more);
    await tap(dock.customize);
    await t.phone.settled();
    const edit = say.customize;
    await fireEvent.changeText(screen.getByLabelText(edit.keyLabel), "save");
    await fireEvent.changeText(screen.getByLabelText(edit.sequence), "Ctrl+");
    await fireEvent.press(screen.getByText(edit.add));
    expect(screen.queryByTestId("favorite-save")).toBeNull();
    await fireEvent.changeText(screen.getByLabelText(edit.sequence), "Ctrl+S");
    await fireEvent.press(screen.getByText(edit.add));
    await fireEvent.press(screen.getByText("Ctrl+L"));
    await t.phone.settled();
    await fireEvent.press(screen.getByLabelText(`${edit.moveUp}: Ctrl+L`));
    await t.phone.settled();
    const labels = () => JSON.parse(t.phone.data.preference("keyDock")!).favorites.map(({ label }: { label: string }) => label);
    expect(labels()).toEqual(["Ctrl+L", "save"]);
    await fireEvent.press(screen.getByLabelText(`${edit.remove}: Ctrl+L`));
    await t.phone.settled();
    expect(labels()).toEqual(["save"]);
    await t.does(() => t.phone.navigation.goBack());
    await tap("save");
    await t.phone.settled();
    expect(t.written()).toBe("\u0013");
    await tap(dock.customize);
    await t.phone.settled();
    await fireEvent.press(screen.getByText(edit.reset));
    await t.phone.settled();
    expect(t.phone.data.preference("keyDock")).toBeNull();
  });
});

describe("a whole line", () => {
  it("is written in a field, sent with its Enter, and kept while another terminal is shown", async () => {
    const t = await opened();
    await tap(dock.line);
    await t.phone.settled();
    expect(t.phone.data.preference("terminalInputMode")).toBe("line");
    const field = () => screen.getByLabelText(say.line.label);
    await fireEvent.changeText(field(), "git status");
    await fireEvent(field(), "submitEditing", { nativeEvent: { text: "git\u00a0status" } });
    await t.phone.settled();
    expect(t.written()).toBe("git status\r");
    expect(field().props.value).toBe("");
    await fireEvent.changeText(field(), "half a line");
    await t.does(() => mockView.props.onSwipe?.(event({ direction: "next" as const })));
    expect(field().props.value).toBe("");
    await t.does(() => mockView.props.onSwipe?.(event({ direction: "previous" as const })));
    expect(field().props.value).toBe("half a line");
  });

  it("takes Shift+Enter as a line break, and leaves the dock one row", async () => {
    await opened();
    await tap(dock.line);
    const field = () => screen.getByLabelText(say.line.label);
    await fireEvent(field(), "focus");
    expect(screen.queryByLabelText(dock.up)).toBeNull();
    await fireEvent.changeText(field(), "ab");
    await fireEvent(field(), "selectionChange", { nativeEvent: { selection: { start: 1, end: 1 } } });
    await fireEvent(screen.getByTestId("line-keys"), "accessibilityAction");
    expect(field().props.value).toBe("a\nb");
    await fireEvent(field(), "blur");
    key(dock.up);
  });
});

describe("text that was not sent", () => {
  it("waits for the person", async () => {
    const t = await opened({ attach: false });
    await t.type("ls\r");
    screen.getByText("ls\u21b5");
    expect(screen.getByText(say.send)).toBeOnTheScreen();
    await fireEvent.press(screen.getByText(say.copy));
    expect(mockView.copied).toEqual(["ls\r"]);
    await t.say({ type: "attached", generation: 1, endSequence: "4", target: { sessionId: "one", daemonEpoch: "7" } }, GRID);
    expect(t.written()).toBe("");
    await fireEvent.press(screen.getByText(say.send));
    await t.phone.settled();
    expect(t.written()).toBe("ls\r");
    expect(screen.queryByText(say.unsent)).toBeNull();
  });
});

describe("paste", () => {
  it("is cleaned, and marked for a program that asked for that", async () => {
    const t = await opened();
    mockView.clipboard = "a\u001b[201~b\nc";
    await t.menu(say.menu.paste);
    expect(t.written()).not.toContain("\u001b");
    await t.does(() => mockView.props.onModes?.(event({ bracketedPaste: true, search: true })));
    await tap(dock.more);
    await tap(dock.paste);
    await t.phone.settled();
    expect(t.written().slice(t.written().indexOf("\u001b"))).toMatch(/^\u001b\[200~a.*b[\n\r]c\u001b\[201~$/s);
  });

  it("with nothing to paste says so", async () => {
    const t = await opened();
    await t.menu(say.menu.paste);
    screen.getByText(say.nothingToPaste);
  });

  it("of a picture uploads it and writes its path; a refusal is explained", async () => {
    let status = 200;
    const t = await opened({ routes: { "POST /api/v1/workspace/paste-upload": () => answer({ remotePath: "/tmp/p.png" }, status) } });
    mockView.clipboard = { token: "t", mimeType: "image/png", size: 3 };
    await t.menu(say.menu.paste);
    expect(t.written()).toContain("/tmp/p.png");
    status = 403;
    await t.menu(say.menu.paste);
    screen.getByText(say.image.notAllowed);
  });
});

describe("the screen under the fingers", () => {
  it("scrolls the output of the computer", async () => {
    const t = await opened();
    await t.does(() => mockView.props.onScroll?.(event({ rows: -4 })));
    expect(t.sent("scroll")).toEqual([{ type: "scroll", rows: -4, generation: 1 }]);
  });

  it("a tap opens an address, or the keyboard", async () => {
    const open = jest.spyOn(Linking, "openURL").mockResolvedValue(true);
    const t = await opened();
    await t.does(() => mockView.props.onTap?.(event({ text: "see https://ferryx.dev ok", offset: 8 })));
    expect(open).toHaveBeenCalledWith("https://ferryx.dev");
    expect(mockView.calls).not.toContain("focus");
    await t.does(() => mockView.props.onTap?.(event({ text: "see https://ferryx.dev ok", offset: -1 })));
    expect(mockView.calls).toContain("focus");
    open.mockRejectedValue(new Error("no app"));
    await t.does(() => mockView.props.onTap?.(event({ text: "see https://ferryx.dev ok", offset: 8 })));
    screen.getByText(say.linkFailed);
  });

  it("the size of two fingers is shown and kept", async () => {
    const t = await opened();
    await t.does(() => mockView.props.onFontSize?.(event({ size: 20, done: false })));
    screen.getByText(say.textSize(20));
    expect(t.phone.data.preference("terminalFontSize")).toBeNull();
    await t.does(() => mockView.props.onFontSize?.(event({ size: 21, done: true })));
    expect(mockView.props.fontSize).toBe(21);
    expect(t.phone.data.preference("terminalFontSize")).toBe(21);
    await t.menu(say.menu.resetFontSize);
    expect(mockView.props.fontSize).toBe(13);
  });
});

describe("options", () => {
  it("copies the screen, shows the keyboard and keeps the display on", async () => {
    const t = await opened();
    await t.menu(say.menu.copyScreen);
    screen.getByText(say.copied);
    await t.menu(say.menu.showKeyboard);
    expect(mockView.calls).toContain("focus");
    const before = mockView.props.keepAwake;
    await t.menu(say.menu.keepAwake);
    expect(mockView.props.keepAwake).toBe(!before);
    expect(t.phone.data.preference("keepScreenOn")).toBe(!before);
  });

  it("finds in all of the computer's history", async () => {
    const t = await opened();
    await t.does(() => mockView.props.onModes?.(event({ bracketedPaste: false, search: true })));
    await t.menu(say.menu.find);
    jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] });
    await fireEvent.changeText(screen.getByLabelText(say.find.label), "err");
    screen.getByText(say.find.searching);
    await act(async () => jest.advanceTimersByTime(200));
    jest.useRealTimers();
    const [{ id }] = t.sent("search");
    const match = (row: number) => ({ row, text: "err", startCol: 0, endCol: 2 });
    await t.say({ type: "searchResult", id, matches: [match(3), match(9)], truncated: false });
    screen.getByText(say.find.position(2, 2));
    screen.getByText(say.find.everything);
    expect(t.sent("searchJump").at(-1)).toMatchObject({ row: 9 });
    await t.say({ type: "searchView", row: 9, viewportRow: 4 });
    expect(mockView.props.found).toMatchObject({ row: 4, startCol: 0 });
    await fireEvent.press(screen.getByLabelText(say.find.previous));
    await t.say({ type: "searchView", row: null, viewportRow: null });
    screen.getByText(say.find.gone);
    await fireEvent.press(screen.getByLabelText(say.find.close));
    expect(t.sent("searchJump").at(-1)).toMatchObject({ row: null });
    expect(mockView.props.found).toBeUndefined();
  });

  it("finds on the screen where the computer cannot search", async () => {
    const t = await opened();
    mockView.matches = [{ row: 1, text: "err", startCol: 0, endCol: 2 }];
    await t.menu(say.menu.find);
    await fireEvent.changeText(screen.getByLabelText(say.find.label), "err");
    await t.phone.settled();
    screen.getByText(say.find.position(1, 1));
    screen.getByText(say.find.loaded);
    expect(mockView.props.found).toMatchObject({ row: 1, startCol: 0 });
    mockView.matches = [];
    await t.say(GRID);
    screen.getByText(say.find.none);
  });
});
