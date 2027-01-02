import { act, fireEvent, screen } from "@testing-library/react-native";
import { selectionAsync } from "expo-haptics";
import { Linking } from "react-native";
import { KeyboardEvents } from "react-native-keyboard-controller";

import { event, shown } from "../../../modules/ferryx-terminal/testing";
import { strings } from "../../strings";
import type { FakeSocket } from "../../connection/testing/fakes";
import { openRow } from "../testing/phone";
import { agent, studioPhone } from "../worktrees/screenTesting";
import { answer, session } from "../worktrees/testing";
import { SYMBOL_KEYS } from "./keys";
import * as links from "./links";
import type { TerminalHost } from "./Terminal";

jest.mock("expo-haptics", () => ({ ...jest.requireActual("expo-haptics"), selectionAsync: jest.fn(async () => undefined) }));

/** Takes the place of what the screens around it offer the terminal. */
let mockHost: TerminalHost = {};
jest.mock("./SessionTerminal", () => {
  const { SessionTerminal } = jest.requireActual("./SessionTerminal");
  const { createElement } = jest.requireActual("react");
  return { SessionTerminal: (props: object) => createElement(SessionTerminal, { ...props, ...mockHost }) };
});

const say = strings.terminal;
const { dock } = say;
const GRID = '{"type":"grid","cols":50,"rows":30}';

beforeEach(() => void (mockHost = {}));
beforeEach(() => void Object.assign(shown, { frames: [], calls: [], clipboard: null, matches: [], copied: [] }));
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
  // An agent opens in its chat.
  await phone.header(strings.sessions.showTerminal);
  await phone.settled();
  const socket = () => sockets.at(-1)!;
  const sent = (type: string) => socket().sent.map((text) => (text.startsWith("{") ? JSON.parse(text) : { type: "write", data: text })).filter((message) => message.type === type);
  const written = () => sent("write").map(({ data }) => data).join("");
  const measured = async () => {
    await fireEvent(screen.getByTestId("terminal"), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 390, height: 500 } } });
    await act(async () => shown.props.onGeometryChange?.(event({ cols: 50, rows: 30 })));
    await phone.settled();
  };
  await measured();
  const say_ = async (...messages: (object | string)[]) => {
    await act(async () => messages.forEach((message) => socket().say(message)));
    await phone.settled();
  };
  if (attach) await say_({ type: "attached", generation: 1, endSequence: "4", target: { sessionId: "one", daemonEpoch: "7" } }, GRID);
  return {
    phone, studio, socket, sent, written, measured, say: say_,
    async type(data: string) {
      await act(async () => shown.props.onInput(event({ data, timeStamp: 0, written: false })));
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
    screen.getByLabelText(say.connecting);
    expect(t.socket().path).toContain("/api/v1/terminal/one?daemonEpoch=7&render=grid");
    await t.say({ type: "attached", generation: 1, endSequence: "4", target: { sessionId: "one", daemonEpoch: "7" } }, GRID);
    expect(shown.frames).toEqual([GRID]);
    expect(t.sent("resize")).toEqual([{ type: "resize", cols: 50, rows: 30, generation: 1 }]);
    expect(screen.queryByLabelText(say.connecting)).toBeNull();
    expect(shown.calls).not.toContain("focus");
  });

  it("looks like the terminal of the computer", async () => {
    await opened({ routes: { "GET /api/v1/terminal/preferences": () => answer({ fontSize: 16, fontFamily: "Menlo", theme: { background: "#101010" } }) } });
    expect(shown.props).toMatchObject({ fontSize: 16, fontFamilies: ["Menlo"], theme: { background: "#101010" } });
  });

  it("says that output was skipped", async () => {
    const t = await opened();
    await t.say({ type: "replayGap" }, GRID);
    screen.getByText(say.skipped);
  });

  it("a swipe opens the next terminal of the worktree", async () => {
    const t = await opened();
    await t.does(() => shown.props.onSwipe?.(event({ direction: "previous" as const })));
    screen.getByText(strings.sessions.position(1, 2));
    await t.does(() => shown.props.onSwipe?.(event({ direction: "next" as const })));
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
    await t.does(() => shown.props.onInput(event({ data: "값\u0003", timeStamp: 0, written: true })));
    expect(t.written()).toBe("값");
    expect(t.sent("signal")).toHaveLength(2);
  });

  it("Ctrl+C from the keyboard or with Ctrl armed interrupts", async () => {
    const t = await opened();
    await t.type("\u0003");
    await tap(dock.ctrl);
    await t.type("c");
    expect(t.written()).toBe("");
    expect(t.sent("signal")).toEqual([
      { type: "signal", signal: "interrupt", generation: 1 },
      { type: "signal", signal: "interrupt", generation: 1 },
    ]);
  });

  it("rapid modifier taps before re-render are all kept and double-tap locks", async () => {
    await opened();
    await act(async () => {
      const ctrl = key(dock.ctrl);
      const alt = key(dock.alt);
      ctrl.props.onResponderGrant(touch());
      ctrl.props.onResponderRelease(touch());
      alt.props.onResponderGrant(touch());
      alt.props.onResponderRelease(touch());
    });
    expect(key(dock.ctrl).props.accessibilityValue).toEqual({ text: dock.armed });
    expect(key(dock.alt).props.accessibilityValue).toEqual({ text: dock.armed });
    await act(async () => {
      const shift = key(dock.shift);
      shift.props.onResponderGrant(touch());
      shift.props.onResponderRelease(touch());
      shift.props.onResponderGrant(touch());
      shift.props.onResponderRelease(touch());
    });
    expect(key(dock.shift).props.accessibilityValue).toEqual({ text: dock.locked });
  });

  it("More has the symbols, pages and chords, and the keys for agents", async () => {
    const t = await opened();
    await tap(dock.more);
    for (const name of ["|", dock.swipe.PgUp, "Ctrl+Z", "Shift+Tab"]) await tap(name);
    await tap("Agent / Q&A");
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

  it("one key brings the keyboard and puts it away, and it never shares the screen with every key", async () => {
    const keyboard = new Map<string, (event: { height: number }) => void>();
    jest.spyOn(KeyboardEvents, "addListener").mockImplementation((name, listener) => {
      keyboard.set(name, listener as (event: { height: number }) => void);
      return { remove: () => undefined } as ReturnType<typeof KeyboardEvents.addListener>;
    });
    const t = await opened();
    await tap(dock.more);
    expect(shown.calls).toContain("blur");
    shown.calls.length = 0;
    await tap(say.menu.showKeyboard);
    expect(shown.calls).toContain("focus");
    await t.does(() => keyboard.get("keyboardWillShow")?.({ height: 300 }));
    expect(screen.queryByLabelText(dock.customize)).toBeNull();
    await tap(dock.hideKeyboard);
    expect(shown.calls).toContain("blur");
  });

  it("the Alt key waits for one key", async () => {
    const t = await opened();
    await tap(dock.alt);
    expect(key(dock.alt).props.accessibilityValue).toEqual({ text: dock.armed });
    await t.type("b");
    await t.type("b");
    expect(t.written()).toBe("\u001bbb");
  });

  it("the Shift key waits for one key", async () => {
    const t = await opened();
    await tap(dock.shift);
    await tap(dock.tab);
    await tap(dock.tab);
    await t.phone.settled();
    expect(t.written()).toBe("\u001b[Z\t");
  });

  it("a held Backspace repeats", async () => {
    const t = await opened();
    jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] });
    await fireEvent(key(dock.backspace), "responderGrant", touch());
    await act(async () => jest.advanceTimersByTime(380 + 55));
    await fireEvent(key(dock.backspace), "responderRelease", touch());
    jest.useRealTimers();
    await t.phone.settled();
    expect(t.written()).toBe("\u007f\u007f");
  });

  it("every key answers in the hand", async () => {
    await opened();
    const felt = jest.mocked(selectionAsync);
    felt.mockClear();
    await tap(dock.esc);
    await tap(dock.ctrl);
    expect(felt).toHaveBeenCalledTimes(2);
  });

  describe("under More", () => {
    it.each([...SYMBOL_KEYS.map((name) => [name, name] as const), [dock.swipe.PgUp, "\u001b[5~"], [dock.swipe.PgDn, "\u001b[6~"], [dock.swipe.Home, "\u001b[H"], [dock.swipe.End, "\u001b[F"],
      ["Ctrl+Z", "\u001a"], ["Ctrl+D", "\u0004"], ["Ctrl+A", "\u0001"], ["Ctrl+E", "\u0005"], ["Ctrl+R", "\u0012"], ["Ctrl+L", "\u000c"], ["Ctrl+K", "\u000b"], ["Ctrl+W", "\u0017"], ["Shift+Tab", "\u001b[Z"]] as const)("%s is sent", async (name, bytes) => {
      const t = await opened();
      await tap(dock.more);
      await tap(name);
      await t.phone.settled();
      expect(t.written()).toBe(bytes);
    });

    it.each([["질문", "\u001ba"], ["다음", "\u001b[1;3B"], ["/answer", "/answer"]])("the keys for agents have %s", async (name, bytes) => {
      const t = await opened();
      await tap(dock.more);
      await tap("Agent / Q&A");
      await tap(name);
      await t.phone.settled();
      expect(t.written()).toBe(bytes);
    });
  });
});

describe("the keys a person chose", () => {
  const edit = say.customize;
  async function customizing() {
    const t = await opened();
    await tap(dock.more);
    await tap(dock.customize);
    await t.phone.settled();
    const press = async (element: ReturnType<typeof screen.getByText>) => {
      await fireEvent.press(element);
      await t.phone.settled();
    };
    return {
      ...t, press,
      stored: () => JSON.parse(t.phone.data.preference("keyDock") ?? '{"favorites":[]}').favorites.map(({ label }: { label: string }) => label),
      async add(label: string, sequence: string) {
        await fireEvent.changeText(screen.getByLabelText(edit.keyLabel), label);
        await fireEvent.changeText(screen.getByLabelText(edit.sequence), sequence);
        await press(screen.getByText(edit.add));
      },
    };
  }

  it("are made of a label and a chord; one that is none is refused", async () => {
    const t = await customizing();
    expect(screen.getByLabelText(edit.keyLabel).props.maxLength).toBe(24);
    await t.add("save", "Ctrl+");
    expect(t.stored()).toEqual([]);
    await t.add("save", "Ctrl+S");
    expect(t.stored()).toEqual(["save"]);
  });

  it("can be ready-made ones", async () => {
    const t = await customizing();
    await t.press(screen.getByText("Ctrl+L"));
    expect(t.stored()).toEqual(["Ctrl+L"]);
  });

  it("change places", async () => {
    const t = await customizing();
    await t.add("save", "Ctrl+S");
    await t.add("quit", "Ctrl+Q");
    await t.press(screen.getByLabelText(`${edit.moveUp}: quit`));
    expect(t.stored()).toEqual(["quit", "save"]);
    await t.press(screen.getByLabelText(`${edit.moveDown}: quit`));
    expect(t.stored()).toEqual(["save", "quit"]);
  });

  it("can be removed", async () => {
    const t = await customizing();
    await t.add("save", "Ctrl+S");
    await t.press(screen.getByLabelText(`${edit.remove}: save`));
    expect(t.stored()).toEqual([]);
  });

  it("go back to what the app came with", async () => {
    const t = await customizing();
    await t.add("save", "Ctrl+S");
    await t.press(screen.getByText(edit.reset));
    expect(t.phone.data.preference("keyDock")).toBeNull();
  });

  it("have a row of their own above the keyboard", async () => {
    const t = await customizing();
    await t.add("save", "Ctrl+S");
    await t.does(() => t.phone.navigation.goBack());
    await tap("save");
    await t.phone.settled();
    expect(t.written()).toBe("\u0013");
  });

  it("keeps the entered key when saving fails", async () => {
    const t = await customizing();
    jest.spyOn(t.phone.data, "setPreference").mockRejectedValueOnce(new Error("disk full"));
    await t.add("save", "Ctrl+S");
    screen.getByText(edit.notSaved);
    expect(screen.getByLabelText(edit.keyLabel).props.value).toBe("save");
    expect(screen.getByLabelText(edit.sequence).props.value).toBe("Ctrl+S");
  });
});

describe("the screens around it", () => {
  it("Alt+A jumps to the questions of the agent while there are some", async () => {
    const onJump = jest.fn();
    mockHost = { questions: { count: 2, onJump } };
    const t = await opened();
    await t.type("\u001ba");
    expect(onJump).toHaveBeenCalledTimes(1);
    expect(t.written()).toBe("");
  });

  it("a pill says how many questions wait, and leads to them", async () => {
    const onJump = jest.fn();
    mockHost = { questions: { count: 2, onJump } };
    await opened();
    await fireEvent.press(screen.getByText("Questions 2"));
    expect(onJump).toHaveBeenCalledTimes(1);
  });

  it("a terminal that ended leads back to the chat", async () => {
    const onBackToChat = jest.fn();
    mockHost = { onBackToChat };
    const t = await opened();
    await t.say({ type: "exit", target: { sessionId: "one", daemonEpoch: "7" }, exit: { code: 0 } });
    await fireEvent.press(screen.getByText(say.ended.backToChat));
    expect(onBackToChat).toHaveBeenCalledTimes(1);
  });

  it("the header goes to the chat of the agent and back to its terminal", async () => {
    const t = await opened();
    await t.phone.header(strings.sessions.showChat);
    await t.phone.settled();
    expect(screen.queryByTestId("terminal")).toBeNull();
    await t.phone.header(strings.sessions.showTerminal);
    await t.phone.settled();
    expect(screen.getByTestId("terminal")).toBeTruthy();
  });

  it("the questions of an agent that waits are answered in its chat", async () => {
    const t = await opened();
    await act(async () => t.studio.say({ type: "agent_state", target: { sessionId: "one", daemonEpoch: "7" }, state: "waiting", agent: "claude" }));
    await fireEvent.press(screen.getByText(say.questions(1)));
    expect(screen.queryByTestId("terminal")).toBeNull();
  });

  it("a file under the finger is opened at its line", async () => {
    const onOpenFile = jest.fn();
    mockHost = { onOpenFile };
    const t = await opened();
    await t.does(() => shown.props.onTap?.(event({ text: "at src/main.rs:12:5", offset: 8 })));
    expect(onOpenFile).toHaveBeenCalledWith("src/main.rs", 12, 5);
  });

  it("the arrows of the bar go to the terminals beside it", async () => {
    const t = await opened();
    await fireEvent.press(screen.getByLabelText(strings.sessions.next));
    await t.phone.settled();
    screen.getByText(strings.sessions.position(2, 2));
  });

  it("a daemon that restores its terminals is waited for", async () => {
    const t = await opened();
    t.studio.has.sessions = [agent("one", { continuity: { state: "restoring", owned: true } }), agent("two")];
    await t.does(() => t.studio.subscribed("restart"));
    screen.getByLabelText(strings.sessions.restoring);
    t.studio.has.sessions = [agent("one", { continuity: { state: "restored", owned: true } }), agent("two")];
    await t.does(() => t.studio.subscribed("restart"));
    screen.getByTestId("restored");
  });

  it("the list of terminals opens the one that is chosen", async () => {
    const t = await opened();
    await fireEvent.press(screen.getByTestId("session-switcher"));
    await openRow("open:two");
    await t.phone.settled();
    screen.getByText(strings.sessions.position(2, 2));
    await t.measured();
    expect(t.socket().path).toContain("/api/v1/terminal/two?");
  });

  it("a new terminal is made from the list and opened", async () => {
    const sessions = [agent("one"), agent("two")];
    const t = await opened({ sessions, routes: { "POST /api/v1/sessions": () => {
      t.studio.has.sessions = [...sessions, session("three", "app", "login")];
      return answer(session("three", "app", "login"), 201);
    } } });
    await fireEvent.press(screen.getByTestId("session-switcher"));
    await openRow("new-terminal");
    await t.phone.settled();
    expect(t.phone.navigation.getCurrentRoute()?.params).toMatchObject({ sessionId: "three" });
  });

  it("the bar says which terminal of how many it is", async () => {
    await opened({ sessions: [agent("one"), agent("two"), agent("three")] });
    screen.getByText(strings.sessions.position(1, 3));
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
    await t.does(() => shown.props.onSwipe?.(event({ direction: "next" as const })));
    expect(field().props.value).toBe("");
    await t.does(() => shown.props.onSwipe?.(event({ direction: "previous" as const })));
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

  it("repeated Shift+Enter after a selection does not delete text", async () => {
    await opened();
    await tap(dock.line);
    const field = () => screen.getByLabelText(say.line.label);
    await fireEvent.changeText(field(), "abcd");
    await fireEvent(field(), "selectionChange", { nativeEvent: { selection: { start: 1, end: 3 } } });
    await fireEvent(screen.getByTestId("line-keys"), "accessibilityAction");
    await fireEvent(screen.getByTestId("line-keys"), "accessibilityAction");
    expect(field().props.value).toBe("a\n\nd");
  });

  it("resets the compact dock when line mode is turned off while focused", async () => {
    const t = await opened();
    await tap(dock.line);
    await fireEvent(screen.getByLabelText(say.line.label), "focus");
    expect(screen.queryByLabelText(dock.up)).toBeNull();
    await tap(dock.line);
    await t.phone.settled();
    await tap(dock.line);
    await t.phone.settled();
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
    expect(shown.copied).toEqual(["ls\r"]);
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
    shown.clipboard = "a\u001b[201~b";
    await t.menu(say.menu.paste);
    expect(t.written()).toBe("a [201~b");
    await t.does(() => shown.props.onModes?.(event({ bracketedPaste: true, search: true })));
    await tap(dock.more);
    await tap(dock.paste);
    await t.phone.settled();
    expect(t.written()).toBe("a [201~b\u001b[200~a [201~b\u001b[201~");
  });

  it("with nothing to paste says so", async () => {
    const t = await opened();
    await t.menu(say.menu.paste);
    screen.getByText(say.nothingToPaste);
  });

  it("of a picture uploads it and writes its path; a refusal is explained", async () => {
    let status = 200;
    const t = await opened({ routes: { "POST /api/v1/workspace/paste-upload": () => answer({ remotePath: "/tmp/p.png" }, status) } });
    shown.clipboard = { token: "t", mimeType: "image/png", size: 3 };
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
    await t.does(() => shown.props.onScroll?.(event({ rows: -4 })));
    expect(t.sent("scroll")).toEqual([{ type: "scroll", rows: -4, generation: 1 }]);
  });

  it("a tap opens an address, or the keyboard", async () => {
    const open = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
    const t = await opened();
    await t.does(() => shown.props.onTap?.(event({ text: "see https://ferryx.dev ok", offset: 8 })));
    expect(open).toHaveBeenCalledWith("https://ferryx.dev");
    expect(shown.calls).not.toContain("focus");
    await t.does(() => shown.props.onTap?.(event({ text: "see https://ferryx.dev ok", offset: -1 })));
    expect(shown.calls).toContain("focus");
    open.mockRejectedValue(new Error("no app"));
    await t.does(() => shown.props.onTap?.(event({ text: "see https://ferryx.dev ok", offset: 8 })));
    screen.getByText(say.linkFailed);
  });

  it("the size of two fingers is shown and kept", async () => {
    const t = await opened();
    await t.does(() => shown.props.onFontSize?.(event({ size: 20, done: false })));
    screen.getByText(say.textSize(20));
    expect(t.phone.data.preference("terminalFontSize")).toBeNull();
    await t.does(() => shown.props.onFontSize?.(event({ size: 21, done: true })));
    expect(shown.props.fontSize).toBe(21);
    expect(t.phone.data.preference("terminalFontSize")).toBe(21);
    await t.menu(say.menu.resetFontSize);
    expect(shown.props.fontSize).toBe(13);
  });
});

describe("options", () => {
  it("copies the screen, shows the keyboard and keeps the display on", async () => {
    const t = await opened();
    await t.menu(say.menu.copyScreen);
    screen.getByText(say.copied);
    await t.menu(say.menu.showKeyboard);
    expect(shown.calls).toContain("focus");
    const before = shown.props.keepAwake;
    await t.menu(say.menu.keepAwake);
    expect(shown.props.keepAwake).toBe(!before);
    expect(t.phone.data.preference("keepScreenOn")).toBe(!before);
  });

  it("finds in all of the computer's history", async () => {
    const t = await opened();
    await t.does(() => shown.props.onModes?.(event({ bracketedPaste: false, search: true })));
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
    expect(shown.props.found).toMatchObject({ row: 4, startCol: 0 });
    await fireEvent.press(screen.getByLabelText(say.find.previous));
    await t.say({ type: "searchView", row: null, viewportRow: null });
    screen.getByText(say.find.gone);
    await fireEvent.press(screen.getByLabelText(say.find.close));
    expect(t.sent("searchJump").at(-1)).toMatchObject({ row: null });
    expect(shown.props.found).toBeUndefined();
  });

  it("ignores a stale search result after editing the query or closing Find", async () => {
    const t = await opened();
    await t.does(() => shown.props.onModes?.(event({ bracketedPaste: false, search: true })));
    await t.menu(say.menu.find);
    jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] });
    await fireEvent.changeText(screen.getByLabelText(say.find.label), "err");
    await act(async () => jest.advanceTimersByTime(200));
    const [{ id: firstId }] = t.sent("search");
    await fireEvent.changeText(screen.getByLabelText(say.find.label), "error");
    await t.say({ type: "searchResult", id: firstId, matches: [{ row: 3, text: "err", startCol: 0, endCol: 2 }], truncated: false });
    screen.getByText(say.find.searching);
    expect(t.sent("searchJump")).toEqual([]);
    await act(async () => jest.advanceTimersByTime(200));
    jest.useRealTimers();
    const { id: secondId } = t.sent("search").at(-1)!;
    await fireEvent.press(screen.getByLabelText(say.find.close));
    await t.say({ type: "searchResult", id: secondId, matches: [{ row: 9, text: "error", startCol: 0, endCol: 4 }], truncated: false });
    expect(t.sent("searchJump").at(-1)).toMatchObject({ row: null });
  });

  it("finds on the screen where the computer cannot search", async () => {
    const t = await opened();
    shown.matches = [{ row: 1, text: "err", startCol: 0, endCol: 2 }];
    await t.menu(say.menu.find);
    await fireEvent.changeText(screen.getByLabelText(say.find.label), "err");
    await t.phone.settled();
    screen.getByText(say.find.position(1, 1));
    screen.getByText(say.find.loaded);
    expect(shown.props.found).toMatchObject({ row: 1, startCol: 0 });
    shown.matches = [];
    await t.say(GRID);
    screen.getByText(say.find.none);
  });
});
