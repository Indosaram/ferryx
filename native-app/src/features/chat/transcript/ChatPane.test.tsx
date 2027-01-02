import { act, fireEvent, screen, within } from "@testing-library/react-native";
import { AccessibilityInfo, Linking, Platform } from "react-native";

import { strings } from "../../../strings";
import { webViews } from "../../testing/webview";
import { layOut, pressInList } from "../../testing/phone";
import { answer } from "../../worktrees/testing";
import { answered, composed, disk, openChat, PICTURE, said, tool, words } from "./testing";

const mockCopied = jest.fn(async (_: string) => true);
const mockPicture = jest.fn(async (_: string) => undefined);
const mockShared = jest.fn(async (_: string) => undefined);
jest.mock("expo-clipboard", () => ({ setStringAsync: (text: string) => mockCopied(text), setImageAsync: (base64: string) => mockPicture(base64) }));
jest.mock("expo-sharing", () => ({ shareAsync: (uri: string) => mockShared(uri) }));
jest.mock("expo-file-system", () => jest.requireActual("./testing").fakeFiles());
jest.mock("expo-crypto", () => jest.requireActual("./testing").fakeCrypto());
jest.mock("./ChatPane", () => {
  const actual = jest.requireActual<typeof import("./ChatPane")>("./ChatPane");
  const { FakeComposer } = jest.requireActual<typeof import("./testing")>("./testing");
  return { ...actual, ChatPane: (props: Parameters<typeof actual.ChatPane>[0]) => <actual.ChatPane {...props} composer={FakeComposer} /> };
});

const mockList: { current: { scrollToOffset(to: object): unknown; scrollToEnd(to: object): unknown } | null } = { current: null };
jest.mock("@legendapp/list/react-native", () => {
  const actual = jest.requireActual<typeof import("@legendapp/list/react-native")>("@legendapp/list/react-native");
  const LegendList = ({ ref, ...props }: { ref?: { current: unknown } }) => <actual.LegendList {...(props as unknown as Parameters<typeof actual.LegendList>[0])} ref={(list) => void (ref && (ref.current = mockList.current = list))} />;
  return { ...actual, LegendList };
});

const say = strings.chat;
beforeEach(() => {
  jest.spyOn(console, "warn").mockImplementation(() => undefined);
  disk.clear();
  webViews.length = 0;
  composed.calls.length = 0;
});
afterEach(() => {
  jest.restoreAllMocks();
  jest.clearAllMocks();
});
const press = async (testID: string, index = 0) => {
  await pressInList(screen.getAllByTestId(testID)[index]!);
};
const seen = (text: string | RegExp) => expect(screen.getAllByText(text).length).toBeGreaterThan(0);
const unseen = (text: string | RegExp) => expect(screen.queryByText(text)).toBeNull();

describe("opening", () => {
  it("shows the transcript of the session", async () => {
    await openChat([said("u1", "fix the tests"), answered("a1", [words("All **green** now.")])]);
    seen("fix the tests");
    seen(/All/);
    screen.getByTestId("beginning");
    expect(composed.props?.facts).toMatchObject({ empty: false, running: false, sentPrompts: ["fix the tests"] });
    expect(composed.props?.lane.target?.target).toMatchObject({ hostId: "studio", epoch: "7" });
  });

  it("says that it loads until the computer answers, and tries again after a failure", async () => {
    const chat = await openChat([], { refuse: "HOST_BUSY" });
    seen(say.problem.load);
    chat.world.refuse = null;
    await chat.write([said("u1", "hello")]);
    seen("hello");
    unseen(say.problem.load);
  });

  it("waits for a computer whose answer is not there yet", async () => {
    await openChat([], { routes: { "/api/v1/capabilities": () => new Promise(() => {}) } });
    expect(screen.getByLabelText(say.loading)).toBeOnTheScreen();
  });

  it("a conversation without a turn suggests how to begin, and a press sends it", async () => {
    await openChat([]);
    screen.getByTestId("hero");
    const review = say.empty.prompts("login").find((prompt) => prompt.startsWith("Review the uncommitted changes"))!;
    await fireEvent.press(screen.getByText(review));
    expect(composed.calls).toEqual([["send", review]]);
  });

  it("names where the chat works and opens its pull request", async () => {
    const opened = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
    const { studio, phone } = await openChat([said("u1", "hi")]);
    expect(screen.getByTestId("branch-chip")).toHaveTextContent("ferryx/app/login");
    const [project] = studio.has.projects;
    studio.has.projects = [{ ...project!, worktrees: project!.worktrees.map((node) => ({ ...node, pullRequest: { repo: "a/b", prNumber: 12, state: "open" as const, url: "https://github.com/a/b/pull/12" } })) }];
    await act(async () => studio.say({ type: "sidebarChanged" }));
    await phone.settled();
    await fireEvent.press(screen.getByTestId("pull-request-chip"));
    expect(opened).toHaveBeenCalledWith("https://github.com/a/b/pull/12");
  });

  it("says when the page is not the agent's own record", async () => {
    await openChat([answered("a1", [words("screen text")])], { page: { availability: "scrollback", unavailableReason: "no record" } });
    screen.getByTestId("disclosure");
    expect(screen.queryByTestId("beginning")).toBeNull();
  });

  it("shows the older kind of history with its tools and thoughts", async () => {
    await openChat([], {
      capabilities: { referenceOwnerId: undefined },
      routes: { "/api/v1/agent-history/one": () => ({ status: 200, headers: {}, body: new TextEncoder().encode(JSON.stringify({ items: [
        { ordinal: 1, role: "user", text: "old question" },
        { ordinal: 2, role: "assistant", text: "[thinking]\nlet me think" },
        { ordinal: 3, role: "assistant", text: "old answer" },
        { ordinal: 4, role: "system", text: "session restored" },
      ], sessionId: "one", nextCursor: null, partial: false, warnings: [] })) }) },
    });
    seen("old question");
    seen(/old answer/);
    screen.getByTestId("system");
  });
});

describe("the phone's own copy", () => {
  it("shows a chat at once without its computer, and replaces it when that answers", async () => {
    const first = await openChat([said("u1", "kept words")]);
    await first.phone.pass(4_000);
    first.phone.app.show(false);
    await first.phone.settled();
    expect(disk.size).toBe(1);
    first.phone.app.show(true);
    await act(async () => first.phone.navigation.goBack());
    await first.phone.settled();
    expect(screen.queryByText("kept words")).toBeNull();
    first.world.refuse = "HOST_BUSY";
    await pressInList(screen.getByTestId("session:one"));
    await first.phone.settled();
    await layOut("transcript");
    seen("kept words");
    screen.getByTestId("stored");
    expect(screen.queryByLabelText(say.loading)).toBeNull();
    first.world.refuse = null;
    await first.write([said("u1", "kept words"), answered("a1", [words("new words")])]);
    seen("new words");
    expect(screen.queryByTestId("stored")).toBeNull();
  });
});

describe("messages", () => {
  it("a message of the person has its files and pictures, and says when it was read", async () => {
    await openChat([said("u1", "look", { parts: [words("look"), { kind: "image", mediaType: "image/png", ref: "i1" }] }), answered("a1", [words("ok")])]);
    within(screen.getByTestId("user-message")).getByTestId("image-i1");
    expect(screen.getByTestId("receipt")).toHaveTextContent(/^Read · /);
  });

  it("a message on its way is there at once, goes to the end, and is replaced by the real one", async () => {
    const chat = await openChat([said("u1", "hi"), answered("a1", [words("hello")])]);
    await act(async () => composed.props!.transcript.showOutgoing({ id: "m1", text: "next", at: 0 }));
    seen("next");
    seen(say.sending);
    await chat.write([said("u1", "hi"), answered("a1", [words("hello")]), said("u2", "next")]);
    unseen(say.sending);
    expect(screen.getAllByText("next")).toHaveLength(1);
  });

  it("text grows in place with a cursor, and the sign of work shows what happens and for how long", async () => {
    const chat = await openChat([said("u1", "go")], { state: "working" });
    expect(screen.getByTestId("activity")).toHaveAccessibleName(say.activity.thinking);
    screen.getByTestId("rays");
    screen.getByTestId("stopwatch");
    await chat.write([said("u1", "go"), answered("a1", [words("Work")], { endedAt: null })], "working");
    seen(/Work\u258d/);
    expect(screen.getByTestId("activity")).toHaveAccessibleName(say.activity.writing);
    await chat.write([said("u1", "go"), answered("a1", [words("Working on"), tool("bash", { status: "running", input: "ls" })], { endedAt: null })], "working");
    expect(screen.getByTestId("activity")).toHaveAccessibleName(say.activity.tool);
    await chat.write([said("u1", "go"), answered("a1", [words("Working on")], { endedAt: null })], "waiting");
    expect(screen.getByTestId("activity")).toHaveAccessibleName(say.activity.waiting);
    await chat.write([said("u1", "go"), answered("a1", [words("Ready")])], "done");
    expect(screen.queryByTestId("activity")).toBeNull();
    unseen(/\u258d/);
  });

  it("every other kind of record has its own look and is never an answer", async () => {
    await openChat([
      said("r1", "tick", { source: "runtime" }),
      answered("a1", [
        { kind: "thinking", text: "hmm" },
        { kind: "skill", skill: { name: "deploy", evidence: "invocation", status: "loaded", path: "/skills/deploy" } },
        { kind: "compact", text: "short version" },
        { kind: "notice", text: "limit reached" },
      ], { abandoned: { count: 2, branches: 1, summary: null }, endedAt: "2027-01-01T10:00:01Z" }),
    ]);
    for (const id of ["runtime", "skill", "compact", "notice", "abandoned"]) screen.getByTestId(id);
    await press("compact");
    seen("short version");
    await press("skill");
    seen(say.skill.invokedDetail);
    await press("runtime");
    seen("tick");
    expect(screen.queryByTestId("message-copy")).toBeNull();
  });

  it("a thought opens and closes", async () => {
    await openChat([answered("a1", [{ kind: "thinking", text: "because of x" }], { endedAt: "2027-01-01T10:00:01Z" })]);
    unseen("because of x");
    await press("thinking");
    seen("because of x");
    await press("thinking");
    unseen("because of x");
  });

  it("the actions under an answer copy and quote it", async () => {
    await openChat([said("u1", "q"), answered("a1", [words("the **answer**")], { meta: { provider: "claude", model: "opus", usage: { inputTokens: 1200, outputTokens: 30, contextTokens: 9000 } } })]);
    await press("message-copy");
    expect(mockCopied).toHaveBeenCalledWith("the **answer**");
    await press("message-quote");
    expect(composed.calls).toEqual([["quote", { messageId: "a1", text: "the **answer**" }]]);
    expect(screen.getByTestId("usage")).toHaveTextContent(/opus · 1.2k in · 30 out$/);
    expect(composed.props?.facts.contextTokens).toBe(9000);
  });

  it("holding a message opens its text, and a selected part is quoted or copied", async () => {
    await openChat([said("u1", "one two three")]);
    await fireEvent(screen.getByText("one two three"), "longPress");
    await fireEvent.press(screen.getByTestId("copy-selection"));
    expect(mockCopied).toHaveBeenCalledWith("one two three");
    // Nobody can type here, and the test library takes that for a field that says nothing.
    await act(async () => screen.getByTestId("selectable").props.onSelectionChange({ nativeEvent: { selection: { start: 4, end: 7 } } }));
    await fireEvent.press(screen.getByTestId("quote-selection"));
    expect(composed.calls).toEqual([["quote", { messageId: "u1", text: "two" }]]);
    expect(screen.queryByTestId("select-text")).toBeNull();
  });

  it("keeps the message text intact when Android tries to edit the selection field", async () => {
    await openChat([said("u1", "one two three")]);
    const os = Platform.OS;
    Object.defineProperty(Platform, "OS", { value: "android", configurable: true });
    try {
      await fireEvent(screen.getByText("one two three"), "longPress");
      const field = screen.getByTestId("selectable");
      expect(field.props.onChangeText).toBeInstanceOf(Function);
      await act(async () => field.props.onSelectionChange({ nativeEvent: { selection: { start: 4, end: 7 } } }));
      await fireEvent.changeText(screen.getByTestId("selectable"), "one three");
      expect(screen.getByTestId("selectable").props.value).toBe("one two three");
      await fireEvent.press(screen.getByTestId("copy-selection"));
      expect(mockCopied).toHaveBeenCalledWith("one two three");
    } finally {
      Object.defineProperty(Platform, "OS", { value: os, configurable: true });
    }
  });
});

describe("work", () => {
  const turn = (parts: object[], more: object = {}) => [said("u1", "go"), answered("a1", parts, { endedAt: "2027-01-01T10:00:01Z", ...more })];

  it("a call names itself and its state, and opens its input, output and exit code", async () => {
    await openChat(turn([tool("bash", { input: "bun test", output: "ok\nExit code: 0" }), words("ok")]));
    unseen(say.tool.input);
    await press("tool-row");
    seen(say.tool.input);
    seen(say.tool.output);
    seen(/bun/);
  });

  it("a call that failed is open and says so; one that runs shows that", async () => {
    await openChat(turn([tool("bash", { status: "failed", error: true, input: "x", output: "boom" })]));
    seen(say.status.failed);
    seen("boom");
  });

  it("the whole output is loaded on demand, and a cut or lost one says so", async () => {
    await openChat(turn([tool("bash", { input: "x", output: "start", outputPayload: { ref: "p", byteLength: 2048, digest: "d", truncated: true } }), words("between"), tool("bash", { input: "y", outputRef: "gone" })]), {
      routes: { "/api/v1/reference-chat/one/payload": (query) => answer(query.get("ref") === "p" ? { status: "truncated", kind: "output", body: "start middle", byteLength: 2048, digest: "d", cap: 1024, truncated: true } : { error: { code: "NOT_FOUND" } }, query.get("ref") === "p" ? 200 : 404) },
    });
    await pressInList(screen.getByLabelText("Ran bash x"));
    seen(say.tool.whole("2 KB"));
    await press("load-output");
    await act(async () => undefined);
    seen("start middle");
    seen(say.tool.truncated("1 KB"));
    await pressInList(screen.getByLabelText("Ran bash y"));
    seen(say.tool.load);
    await press("load-output");
    await act(async () => undefined);
    seen(say.tool.expired);
  });

  it("steps in a row are one line with what they did; running and failed ones stay visible", async () => {
    await openChat(turn([tool("bash", { input: "a" }), tool("bash", { input: "b" }), tool("edit", { input: "c", status: "failed" })]));
    seen("Ran 2 commands and edited 1 file");
    expect(screen.getAllByTestId("tool-row")).toHaveLength(1);
    await press("work-group");
    expect(screen.getAllByTestId("tool-row")).toHaveLength(3);
    await press("work-group");
    expect(screen.getAllByTestId("tool-row")).toHaveLength(1);
  });

  it("tasks stand under the call that started them with the state of each", async () => {
    const states = ["running", "completed", "failed", "cancelled", "unverifiable"] as const;
    await openChat(turn([tool("task", { callId: "c1" }), { kind: "taskResult", tasks: states.map((status) => ({ id: status, title: `job ${status}`, status, result: status === "failed" ? "it broke" : "", parentCallId: "c1", agent: "scout", durationMs: 61_000, toolCalls: 2 })) }]));
    for (const status of states) seen(say.status[status]);
    seen("it broke");
    seen(/scout · .* · 2 tool calls/);
  });

  it("pictures of a call stand under it", async () => {
    await openChat(turn([tool("read", { images: [{ mediaType: "image/png", ref: "shot" }] })]));
    screen.getByTestId("image-shot");
  });

  it("the work of a finished turn folds away and keeps its pictures", async () => {
    await openChat(turn([tool("bash", { input: "a", images: [{ mediaType: "image/png", ref: "shot" }] }), words("done")], { endedAt: "2027-01-01T10:01:13Z" }));
    expect(screen.queryByTestId("tool-row")).toBeNull();
    screen.getByTestId("image-shot");
    await press("worked");
    screen.getByTestId("tool-row");
    await press("worked");
    expect(screen.queryByTestId("tool-row")).toBeNull();
  });

  it("failed requests of the agent are one notice with its details", async () => {
    await openChat(turn([words("Error: 529 overloaded"), words("Error: 529 overloaded")]));
    await press("notice");
    seen(/529/);
  });
});

describe("plans", () => {
  const long = `# Ship it\n\n${Array.from({ length: 30 }, (_, index) => `Line ${index}\n`).join("\n")}`;
  it("a plan is a card with its title that opens and is copied whole", async () => {
    await openChat([said("u1", "plan"), answered("a1", [tool("ExitPlanMode", { input: JSON.stringify({ plan: long }) })])]);
    within(screen.getByTestId("plan")).getByText("Ship it");
    unseen("Line 29");
    await fireEvent(screen.getByText(say.plan.more), "click", {});
    seen("Line 29");
    await press("plan-copy");
    expect(mockCopied).toHaveBeenCalledWith(long);
  });
});

describe("markdown", () => {
  const answerWith = (text: string) => openChat([said("u1", "q"), answered("a1", [words(text)])]);

  it("code is copied and its lines wrap on demand", async () => {
    await answerWith("```ts\nconst a = 1;\n```");
    await press("code-copy");
    expect(mockCopied).toHaveBeenCalledWith("const a = 1;");
    await press("code-wrap");
    screen.getByLabelText(say.code.noWrap);
  });

  it("a diff colors what was added and removed", async () => {
    await answerWith("```diff\n+++ b/a.ts\n+new\n-old\n```");
    const color = (text: RegExp) => (screen.getAllByText(text).at(-1)!.props.style as { color: string }).color;
    expect(new Set([color(/^\s*\+new$/), color(/^\s*-old$/), color(/^\+\+\+ b/)]).size).toBe(3);
  });

  it("a table is drawn and copied in three ways", async () => {
    await answerWith("| a | b |\n| --- | --- |\n| 1 | 2 |");
    seen("a");
    screen.getByTestId("table-copy");
  });

  it("formulas and diagrams are drawn by pages that have no network, as tall as they say", async () => {
    await answerWith("so $a^2$\n\n```mermaid\ngraph TD; A-->B\n```");
    const page = (id: string) => webViews.find(({ props }) => props.testID === id)!.props;
    for (const id of ["math-block", "mermaid-block"]) {
      const { source, onShouldStartLoadWithRequest } = page(id);
      expect((source as { html: string }).html).toMatch(/default-src 'none'/);
      expect(onShouldStartLoadWithRequest!({ url: "https://evil.test" } as never)).toBe(false);
    }
    await act(async () => page("mermaid-block").onMessage!({ nativeEvent: { data: '{"on":"height","height":321}' } } as never));
    expect(page("mermaid-block").style).toContainEqual({ height: 321 });
    await press("mermaid-toggle");
    seen(/graph TD/);
    await press("mermaid-toggle");
    await act(async () => page("mermaid-block").onMessage!({ nativeEvent: { data: '{"on":"failed","detail":"x"}' } } as never));
    seen(say.diagram.failed);
  });

  it("formulas stay text when they are not wanted", async () => {
    await answerWith("so $a^2$");
    await fireEvent.press(screen.getByTestId("chat-more"));
    await fireEvent.press(screen.getByTestId("option-math"));
    await fireEvent.press(screen.getByTestId("overlay-close"));
    expect(screen.queryByTestId("math-block")).toBeNull();
    seen("a^2");
  });

  it("links to files open the file at its line, others leave the app, and strange ones are refused", async () => {
    const opened = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
    // A press event of the test library needs a responder, which a text inside another text does not show.
    const follow = (text: string) => act(async () => screen.getByText(text).props.onPress());
    const { phone } = await answerWith("[code](src/a.ts:12) [site](https://a.test/) [bad](javascript:alert) [call](tel:110)");
    await follow("site");
    expect(opened).toHaveBeenCalledWith("https://a.test/");
    await follow("bad");
    await follow("call");
    expect(opened).toHaveBeenCalledTimes(1);
    await follow("code");
    expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "FileViewer", params: { path: "src/a.ts", line: 12, place: { sessionId: "one" } } });
  });
});

describe("pictures", () => {
  it("a picture opens large, zooms, and is shared and copied in its original size", async () => {
    const { of } = await openChat([answered("a1", [{ kind: "image", mediaType: "image/png", ref: "i1" }])]);
    await press("image-i1");
    await act(async () => undefined);
    screen.getByTestId("picture-viewer");
    expect(of("/image").map(({ searchParams }) => searchParams.get("thumbnail"))).toEqual(["true", null]);
    await fireEvent.press(screen.getByLabelText(strings.files.zoomIn));
    expect(webViews.find(({ props }) => props.testID === "viewer-page")!.scripts.join()).toContain('"to":"in"');
    await fireEvent.press(screen.getByTestId("picture-copy"));
    await fireEvent.press(screen.getByTestId("picture-share"));
    await act(async () => undefined);
    expect(mockPicture).toHaveBeenCalledWith(PICTURE);
    expect(mockShared).toHaveBeenCalledWith(expect.stringMatching(/ferryx-image-\d+\.png$/));
    await fireEvent(screen.getByTestId("picture-viewer"), "keyDown", { nativeEvent: { key: "Escape" } });
    expect(screen.queryByTestId("picture-viewer")).toBeNull();
  });

  it("holding a picture offers what can be done with it", async () => {
    const { phone } = await openChat([answered("a1", [{ kind: "image", mediaType: "image/png", ref: "i1" }])]);
    await phone.choose("image-i1", say.image.copy);
    expect(mockPicture).toHaveBeenCalledWith(PICTURE);
    await phone.choose("image-i1", say.image.open);
    screen.getByTestId("picture-viewer");
  });

  it("a picture that is gone says so", async () => {
    await openChat([answered("a1", [{ kind: "image", mediaType: "image/png", ref: "i1" }])], { routes: { "/api/v1/reference-chat/one/image": () => ({ status: 404, headers: {}, body: new TextEncoder().encode("{}") }) } });
    seen(say.image.failed);
  });
});

describe("sharing", () => {
  it("a picture that another app still reads stays when the next one is shared", async () => {
    const { phone } = await openChat([answered("a1", [{ kind: "image", mediaType: "image/png", ref: "i1" }])]);
    await phone.choose("image-i1", say.image.save);
    await act(async () => undefined);
    await phone.choose("image-i1", say.image.save);
    await act(async () => undefined);
    expect(mockShared).toHaveBeenCalledTimes(2);
    for (const [uri] of mockShared.mock.calls) expect(disk.has(uri)).toBe(true);
  });
});

describe("reading", () => {
  it("find knows a Korean word however its syllables were written", async () => {
    await openChat([said("u1", "한글 파일".normalize("NFD"))]);
    await fireEvent(screen.getByTestId("session"), "keyDown", { nativeEvent: { key: "f", ctrlKey: true } });
    await fireEvent.changeText(screen.getByTestId("find-input"), "파일");
    expect(screen.getByTestId("find-count")).toHaveTextContent("1 of 1");
  });

  const scroll = (y: number) => fireEvent.scroll(screen.getByTestId("transcript"), { nativeEvent: { contentOffset: { x: 0, y }, contentSize: { width: 390, height: 3_000 }, layoutMeasurement: { width: 390, height: 700 } } });

  it("away from the end a button goes there, and new messages are named on it", async () => {
    const chat = await openChat([said("u1", "hi"), answered("a1", [words("hello")])]);
    expect(screen.queryByTestId("scroll-to-end")).toBeNull();
    await scroll(0);
    expect(screen.getByTestId("scroll-to-end")).toHaveAccessibleName(say.toEnd);
    await chat.write([said("u1", "hi"), answered("a1", [words("hello")]), said("u2", "more")]);
    expect(screen.getByTestId("scroll-to-end")).toHaveAccessibleName(say.newMessages);
    await fireEvent.press(screen.getByTestId("scroll-to-end"));
    await scroll(2_300);
    expect(screen.queryByTestId("scroll-to-end")).toBeNull();
  });

  it("the page keys of a keyboard move by most of a screen", async () => {
    await openChat([said("u1", "hi"), answered("a1", [words("hello")])]);
    await scroll(1_000);
    const moved = jest.spyOn(mockList.current!, "scrollToOffset").mockReturnValue(undefined);
    await fireEvent(screen.getByTestId("session"), "keyDown", { nativeEvent: { key: "PageUp" } });
    await fireEvent(screen.getByTestId("session"), "keyDown", { nativeEvent: { key: "PageDown" } });
    expect(moved.mock.calls.map(([to]) => (to as { offset: number }).offset)).toEqual([405, 1_595]);
  });

  it("earlier messages come on demand until the beginning", async () => {
    await openChat([said("u2", "second")], { page: { hasMore: true }, older: { 100: { turns: [said("u1", "first")], cursor: null } } });
    if (screen.queryByTestId("load-older")) await press("load-older");
    await act(async () => undefined);
    seen("first");
    screen.getByTestId("beginning");
  });

  it("find opens from the keyboard, shows what is folded and steps through the matches", async () => {
    await openChat([said("u1", "needle"), answered("a1", [tool("bash", { input: "grep Needle" }), words("no")])]);
    await fireEvent(screen.getByTestId("session"), "keyDown", { nativeEvent: { key: "f", ctrlKey: true } });
    await fireEvent.changeText(screen.getByTestId("find-input"), "needle");
    expect(screen.getByTestId("find-count")).toHaveTextContent("2 of 2");
    screen.getByTestId("tool-row");
    await fireEvent.press(screen.getByLabelText(strings.files.next));
    expect(screen.getByTestId("find-count")).toHaveTextContent("1 of 2");
    await fireEvent.press(screen.getByLabelText(strings.files.previous));
    expect(screen.getByTestId("find-count")).toHaveTextContent("2 of 2");
    await fireEvent.press(screen.getByLabelText(strings.files.closeFind));
    expect(screen.queryByTestId("tool-row")).toBeNull();
  });

  it("the choice of tool calls holds for the chat", async () => {
    await openChat([said("u1", "q"), answered("a1", [tool("bash", { input: "x" }), words("final words")], { endedAt: "2027-01-01T10:00:01Z" })]);
    screen.getByTestId("tool-row");
    await fireEvent.press(screen.getByTestId("chat-more"));
    await fireEvent.press(screen.getByTestId("calls-zen"));
    await fireEvent.press(screen.getByTestId("overlay-close"));
    expect(screen.queryByTestId("tool-row")).toBeNull();
    seen("final words");
  });

  it("a screen reader hears that the agent works and ends", async () => {
    const heard = jest.spyOn(AccessibilityInfo, "announceForAccessibilityWithOptions").mockImplementation(() => undefined);
    const chat = await openChat([said("u1", "q")]);
    await chat.write([said("u1", "q")], "working");
    await chat.write([said("u1", "q"), answered("a1", [words("a")])], "done");
    expect(heard.mock.calls.map(([text]) => text)).toEqual([say.announce.started, say.announce.done]);
  });
});

describe("the history of all agents", () => {
  const SEARCH = "/api/v1/agent-history/search";
  const READ = "/api/v1/agent-history/read";
  const json = (body: object, status = 200) => ({ status, headers: {}, body: new TextEncoder().encode(JSON.stringify(body)) });
  const hit = (id: string, more: object = {}) => ({ entryKey: "e1", provider: "claude", providerSession: { id: "p1" }, messageId: id, role: "user", snippet: { text: "fix the bug", matches: [[0, 3]] }, timestampMs: 1_798_000_000_000, ...more });
  const page = (items: object[], more: object = {}) => json({ items, nextCursor: null, coverage: { indexedSources: 4, excludedRoots: ["x"], capReached: false }, ...more });
  async function search(routes: Parameters<typeof openChat>[1] & object = {}) {
    const chat = await openChat([said("u1", "hi"), said("m1", "there")], { ...routes, capabilities: { capabilities: ["historySearchV1", "historyReadV1"] } });
    await fireEvent.press(screen.getByTestId("chat-more"));
    await fireEvent.press(screen.getByTestId("option-history"));
    await fireEvent(screen.getByTestId("history-hits"), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 390, height: 1400 } } });
    await fireEvent.changeText(screen.getByTestId("history-query"), "fix");
    return chat;
  }
  const run = async () => {
    await fireEvent(screen.getByTestId("history-run"), "click", {});
    await act(async () => undefined);
  };

  it("is offered only by a computer that can search", async () => {
    await openChat([said("u1", "hi")]);
    await fireEvent.press(screen.getByTestId("chat-more"));
    expect(screen.getByTestId("option-history")).toBeDisabled();
    seen(say.history.unavailable);
  });

  it("finds messages, marks the match, says what was searched and loads more", async () => {
    const chat = await search({ routes: { [SEARCH]: (query) => (query.get("cursor") ? page([hit("m2")]) : page([hit("m1")], { nextCursor: "c" })) } });
    await run();
    expect(screen.getAllByTestId("history-match")[0]).toHaveTextContent("fix");
    expect(screen.getByTestId("history-coverage")).toHaveTextContent("Searched 4 conversations. 1 history folder was not indexed.");
    await press("history-more");
    await act(async () => undefined);
    expect(screen.getAllByTestId("history-hit")).toHaveLength(2);
    expect(chat.of("/search")[0]!.searchParams.get("humanOnly")).toBe("true");
  });

  it("narrows by who wrote, by agent and by tag, and refuses a tag that cannot be", async () => {
    const chat = await search({ routes: { [SEARCH]: () => page([]) } });
    await run();
    seen(say.history.none);
    await press("history-mine");
    await act(async () => undefined);
    expect(chat.of("/search").at(-1)!.searchParams.has("humanOnly")).toBe(false);
    await fireEvent.changeText(screen.getByTestId("history-tag"), "no spaces here");
    seen(say.history.tagInvalid);
    expect(screen.getByTestId("history-run")).toBeDisabled();
    await fireEvent.changeText(screen.getByTestId("history-tag"), "release");
    await run();
    expect(chat.of("/search").at(-1)!.searchParams.get("tags")).toBe("release");
  });

  it("a search that fails is not an empty one", async () => {
    await search({ routes: { [SEARCH]: () => json({}, 500) } });
    await run();
    seen(say.history.failed);
    unseen(say.history.none);
  });

  it("a hit shows its conversation at the match, and back returns to the hits", async () => {
    await search({ routes: {
      [SEARCH]: () => page([hit("m1")]),
      [READ]: (query) => (query.get("cursor") ? json({ items: [{ id: "m1", role: "user", text: "fix the bug" }], nextCursor: "z" }) : json({ items: [{ id: "m0", role: "assistant", text: "before" }], nextCursor: "y" })),
    } });
    await run();
    await press("history-hit");
    await act(async () => undefined);
    await act(async () => undefined);
    seen("before");
    screen.getByTestId("history-target");
    screen.getByTestId("history-read-more");
    await fireEvent.press(screen.getByTestId("history-back"));
    expect(screen.queryByTestId("history-conversation")).toBeNull();
    screen.getByTestId("history-hit");
  });

  it("a computer that names the same place again and again is not read for ever", async () => {
    let asked = 0;
    await search({ routes: {
      [SEARCH]: () => page([hit("gone")]),
      [READ]: () => ((asked += 1) > 20 ? json({}, 500) : json({ items: [{ id: `m${asked}`, role: "user", text: "around" }], nextCursor: "y" })),
    } });
    await run();
    await press("history-hit");
    for (let turn = 0; turn < 30; turn += 1) await act(async () => undefined);
    seen("around");
    expect(asked).toBeLessThan(4);
  });

  it("goes to the session that holds the conversation, or says that it is closed", async () => {
    const chat = await search({ routes: { [SEARCH]: () => page([hit("m1")]), [READ]: () => json({ items: [{ id: "m1", role: "user", text: "fix" }], nextCursor: null }) } });
    await run();
    await press("history-hit");
    await act(async () => undefined);
    chat.studio.has.sessions = [];
    await fireEvent.press(screen.getByTestId("history-open"));
    await act(async () => undefined);
    screen.getByTestId("history-closed");
  });
});
