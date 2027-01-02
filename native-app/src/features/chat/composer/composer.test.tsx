import { act, fireEvent, screen } from "@testing-library/react-native";

import { deferred } from "../../../connection/testing/fakes";
import { strings } from "../../../strings";
import { SIGNED_IN } from "../../testing/phone";
import { agent } from "../../worktrees/screenTesting";
import { answer, refusal } from "../../worktrees/testing";
import { chatPhone, composerOf, lost } from "../testing/chatPhone";
import { press as key, willPick } from "./testing/phoneParts";

const mockFiles = new Map<string, Uint8Array>();
jest.mock("expo-file-system", () => ({
  File: function (uri: string) {
    return { bytes: async () => mockFiles.get(uri), delete: () => void mockFiles.delete(uri) };
  },
}));
jest.mock("expo-clipboard", () => ({ hasImageAsync: jest.fn(async () => false), getImageAsync: jest.fn(), getStringAsync: jest.fn(async () => ""), setStringAsync: jest.fn() }));
// The transcript is not part of this: its place is taken by the message box alone.
jest.mock("../../worktrees/sessionContent", () => ({ ...jest.requireActual("../../worktrees/sessionContent"), contentOf: () => jest.requireActual("../testing/chatPhone").TestChat }));
jest.mock("expo-crypto", () => ({
  ...jest.requireActual("expo-crypto"),
  randomUUID: jest.requireActual("node:crypto").randomUUID,
  digest: async (_algorithm: string, bytes: Uint8Array) => new Uint8Array(jest.requireActual("node:crypto").createHash("sha256").update(bytes).digest()).buffer,
}));

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

const say = strings.chatWriting;

const clipboard = jest.requireMock<{ hasImageAsync: jest.Mock; getImageAsync: jest.Mock; getStringAsync: jest.Mock }>("expo-clipboard");
afterEach(() => {
  mockFiles.clear();
  willPick({});
});
function picked(name: string, type: string, text = "content", size?: number) {
  const bytes = new TextEncoder().encode(text);
  mockFiles.set(`cache:${name}`, bytes);
  return { uri: `cache:${name}`, name, type, size: size ?? bytes.byteLength };
}
const QUEUED = { id: "q1", text: "then the tests", state: "queued" };

it("the message box takes many lines and grows up to 220 points", async () => {
  const { type, text } = await chatPhone();
  await type("one\ntwo\nthree");
  expect(text()).toBe("one\ntwo\nthree");
  const { multiline, style } = screen.getByTestId("message").props;
  expect(multiline).toBe(true);
  expect(style).toContainEqual(expect.objectContaining({ maxHeight: 220 }));
});

it("Return never sends, also not while a Korean syllable is being composed", async () => {
  const { chat, type } = await chatPhone();
  await type("안녕하세");
  const box = screen.getByTestId("message");
  expect(box.props.submitBehavior).toBe("newline");
  await fireEvent(box, "submitEditing", { nativeEvent: { text: "안녕하세" } });
  await act(async () => key("enter"));
  expect(chat.of("POST submit")).toEqual([]);
});

it("the previous messages come back with the arrow keys and from the menu", async () => {
  const { phone, text } = await chatPhone({ facts: { sentPrompts: ["first", "second"] } });
  await fireEvent(screen.getByTestId("message"), "focus");
  await phone.choose("attach", say.recall);
  expect(text()).toBe("second");
  await act(async () => key("up"));
  expect(text()).toBe("first");
  await act(async () => key("down"));
  expect(text()).toBe("second");
});

it("a draft is saved for later, listed with its files and used again", async () => {
  const { phone, type, text, press } = await chatPhone();
  await type("write the release notes");
  await act(async () => key("s", { command: true }));
  await phone.settled();
  expect(text()).toBe("");
  screen.getByText(say.saved.done);
  expect(phone.kept.get("ferryx.chat.composerStash:v1")).toContain("write the release notes");
  await phone.choose("attach", say.saved.open);
  await press(savedRow());
  expect(text()).toBe("write the release notes");
  expect(phone.kept.get("ferryx.chat.composerStash:v1") ?? "[]").not.toContain("release notes");
});
const savedRow = () => screen.getByTestId(/^saved:/).props.testID as string;

it("a saved draft can be removed by touch", async () => {
  const { phone, type } = await chatPhone();
  await type("old idea");
  await phone.choose("attach", say.saved.save);
  await phone.choose("attach", say.saved.open);
  await phone.choose(savedRow(), say.saved.remove);
  screen.getByText(say.saved.none);
});

it("a text that is too long is not sent", async () => {
  const { chat, type, press, text } = await chatPhone();
  const long = "a ".repeat(60_001);
  await type(`${long.slice(0, 20_001)}`);
  await press("send");
  screen.getByText(say.tooLong);
  expect(text()).toHaveLength(20_001);
  expect(chat.of("POST submit")).toEqual([]);
});

it("a long paste becomes a file and the typed text stays", async () => {
  const { chat, type, text, phone } = await chatPhone();
  await type("look at this: ");
  await fireEvent.changeText(screen.getByTestId("message"), `look at this: ${"x".repeat(40_000)}`);
  await phone.settled();
  expect(chat.of("POST files").map(({ body }) => body?.params?.name)).toEqual(["pasted_text.txt"]);
  expect(text()).toContain("look at this:");
  expect(text()).toContain("@.ferryx/pasted_text.txt");
  expect(text()).not.toContain("xxx");
  screen.getByText(say.files.pastedText);
});

it("a long paste that cannot be attached is back in the text", async () => {
  const { text, phone } = await chatPhone({ before: ({ has }) => void (has.routes["POST files"] = lost) });
  await fireEvent.changeText(screen.getByTestId("message"), "x".repeat(40_000));
  await phone.settled();
  expect(text()).toHaveLength(40_000);
});

it("pictures and files are uploaded, named in the message and sent with it", async () => {
  const { phone, chat, type, text, press } = await chatPhone();
  await type("compare");
  willPick({ photos: [picked("a.png", "image/png"), picked("b.png", "image/png", "other")] });
  await phone.choose("attach", say.files.photos);
  expect(screen.getAllByTestId("tile")).toHaveLength(2);
  screen.getByText("a.png");
  expect(text()).toContain("@.ferryx/a.png");
  await press("send");
  expect(chat.of("POST submit")[0]?.body?.params?.text).toContain("@.ferryx/b.png");
  expect(screen.queryByTestId("tile")).toBeNull();
  expect(mockFiles.size).toBe(0);
});

it("a picture on the clipboard is attached, and short text goes into the message", async () => {
  const { phone, chat, text } = await chatPhone();
  clipboard.hasImageAsync.mockResolvedValueOnce(true);
  clipboard.getImageAsync.mockResolvedValueOnce({ data: `data:image/png;base64,${btoa("png")}` });
  await phone.choose("attach", say.files.paste);
  expect(chat.of("POST files")[0]?.body?.params?.mediaType).toBe("image/png");
  clipboard.getStringAsync.mockResolvedValueOnce("npm test");
  await phone.choose("attach", say.files.paste);
  expect(text()).toContain("npm test");
});

it("a file over the limits is refused by name and the others still go", async () => {
  const { phone } = await chatPhone();
  willPick({ files: [picked("huge.zip", "application/zip", "x", 11 * 1024 * 1024), picked("notes.txt", "text/plain")] });
  await phone.choose("attach", say.files.files);
  expect(screen.getAllByTestId("tile")).toHaveLength(1);
  screen.getByText(say.files.tooLarge("huge.zip"));
});

it("a device without a camera says so", async () => {
  const { phone } = await chatPhone();
  willPick({ camera: Object.assign(new Error("none"), { code: "CAMERA_UNAVAILABLE" }) } as never);
  await phone.choose("attach", say.files.camera);
  screen.getByText(say.files.noCamera);
});

it("removing a file takes it off the computer and out of the text; one in use stays", async () => {
  const { phone, chat, text } = await chatPhone();
  willPick({ files: [picked("notes.txt", "text/plain")] });
  await phone.choose("attach", say.files.files);
  chat.has.routes["DELETE files/id"] = () => refusal("REQUEST_CONFLICT", 409);
  await fireEvent.press(screen.getByLabelText(say.files.remove("notes.txt")));
  await phone.settled();
  screen.getByText(say.files.removeFailed);
  screen.getByTestId("tile");
  chat.has.routes["DELETE files/id"] = () => answer({});
  await fireEvent.press(screen.getByLabelText(say.files.remove("notes.txt")));
  await phone.settled();
  expect(screen.queryByTestId("tile")).toBeNull();
  expect(text()).not.toContain("notes.txt");
});

it("nothing is attached while the computer is away", async () => {
  const { phone, studio } = await chatPhone();
  await act(async () => phone.network.change(false));
  await act(async () => studio.drop());
  await phone.settled();
  willPick({ files: [picked("notes.txt", "text/plain")] });
  await phone.choose("attach", say.files.files);
  screen.getByText(say.files.offline);
});

it("a quote is a tile that goes before the message and can be taken off", async () => {
  const { chat, type, press, handle, phone } = await chatPhone();
  await act(async () => handle().quote({ messageId: "m1", text: "the cache is stale" }));
  await phone.settled();
  await type("why?");
  await press("send");
  const sent = String(chat.of("POST submit")[0]?.body?.params?.text);
  expect(sent).toContain("ferryx://cite/");
  expect(sent.endsWith("why?")).toBe(true);
  await act(async () => handle().quote({ messageId: "m1", text: "the cache is stale" }));
  await phone.settled();
  await fireEvent.press(screen.getByLabelText(/^Remove /));
  await phone.settled();
  expect(screen.queryByTestId("tile")).toBeNull();
});

it("@ offers files of the worktree and puts the chosen one into the text", async () => {
  const { chat, type, text, phone, press } = await chatPhone({
    capabilities: ["sendQueueV1", "referenceWorkspaceFilesV1"],
    before: ({ has }) => void (has.routes["GET workspace-files"] = () => answer({ files: Array.from({ length: 40 }, (_, index) => `src/login${index}.ts`) })),
  });
  await type("look at @log");
  await phone.pass(150);
  expect(chat.of("GET workspace-files").map(({ query }) => query.get("q"))).toEqual(["log"]);
  expect(screen.getAllByTestId(/^suggestion:/)).toHaveLength(25);
  await press("suggestion:src/login3.ts");
  expect(text()).toBe("look at @src/login3.ts ");
  expect(screen.queryByTestId("suggestions")).toBeNull();
});

it("# offers the other sessions and $ the pull requests", async () => {
  const { type, press, chat, text } = await chatPhone({ pullRequest: true, sessions: [agent("one"), agent("two", { title: "Fix cache" })] });
  await type("as in #");
  await press("suggestion:two");
  await type("as in $12");
  await press("suggestion:https://github.com/me/app/pull/12");
  expect(text()).toBe("as in ");
  expect(screen.getAllByTestId("tile")).toHaveLength(2);
  await type("as in both");
  await press("send");
  const sent = String(chat.of("POST submit")[0]?.body?.params?.text);
  expect(sent.match(/ferryx:\/\/chip\//g)).toHaveLength(2);
});

it("/ offers the commands of the agent and completes the chosen one", async () => {
  const { type, press, text } = await chatPhone({ facts: { composer: composerOf({ slashCommands: [{ name: "compact", description: "Shorten the context" }, { name: "clear", description: null }] }) } });
  await type("/com");
  expect(screen.getAllByTestId(/^suggestion:/)).toHaveLength(1);
  await press("suggestion:compact");
  expect(text()).toBe("/compact ");
});

it("Stop needs two taps within three seconds and goes out once", async () => {
  const { phone, chat, press } = await chatPhone({ facts: { running: true } });
  await press("stop");
  screen.getByText(say.stopArmed);
  await phone.pass(3_000);
  expect(screen.queryByText(say.stopArmed)).toBeNull();
  await press("stop");
  await press("stop");
  expect(chat.of("POST stop").map(({ body }) => body?.params)).toEqual([{ capability: "providerInterrupt" }]);
});

it("a stop without an answer says so and is not repeated", async () => {
  const { chat, press } = await chatPhone({ facts: { running: true }, before: ({ has }) => void (has.routes["POST stop"] = lost) });
  await press("stop");
  await press("stop");
  screen.getByText(say.stopUnknown);
  expect(chat.of("POST stop")).toHaveLength(1);
});

it("while the agent works a message waits on the computer for the end of the turn", async () => {
  const { chat, type, press, text } = await chatPhone({ facts: { running: true } });
  await type("then the tests");
  await press("send");
  expect(chat.of("POST submit")).toEqual([]);
  expect(chat.of("POST queue").map(({ body }) => body?.params).filter((params) => params?.action === "enqueue")).toEqual([{ action: "enqueue", text: "then the tests" }]);
  expect(text()).toBe("");
  screen.getByText(say.queue.title(1));
  screen.getByText(say.queue.waiting);
});

it("an old computer without a queue keeps the message in the box", async () => {
  const { type, press, text } = await chatPhone({ facts: { running: true }, capabilities: [] });
  await type("then the tests");
  await press("send");
  screen.getByText(say.queue.unsupported);
  expect(text()).toBe("then the tests");
});

it("a message can go into the turn, or be kept on the phone", async () => {
  const { phone, chat, type } = await chatPhone({ facts: { running: true, composer: composerOf() } });
  await type("use the other branch");
  await phone.choose("send", say.now);
  expect(chat.of("POST submit")).toHaveLength(1);
  await type("for tomorrow");
  await phone.choose("send", say.hold);
  screen.getByText(say.held.title(1));
  expect(chat.of("POST submit")).toHaveLength(1);
});

it("queued messages show what became of them", async () => {
  await chatPhone({ before: ({ has }) => void (has.queue = [QUEUED, { id: "q2", text: "b", state: "sending" }, { id: "q3", text: "c", state: "unknown" }, { id: "q4", text: "d", state: "failed", reason: "The agent ended" }]) });
  for (const text of [say.queue.waiting, say.queue.unknown, "The agent ended"]) screen.getByText(text);
  expect(screen.getAllByLabelText(say.queue.sending).length).toBeGreaterThan(0);
});

it("a queued message can be sent now, edited, sent again and removed", async () => {
  const { phone, chat, press } = await chatPhone({ before: ({ has }) => void (has.queue = [QUEUED, { id: "q2", text: "b", state: "failed" }]) });
  const actions = () => chat.of("POST queue").map(({ body }) => body?.params).filter((params) => params?.action !== "list");
  await phone.choose("queue-more:q1", say.queue.edit);
  await fireEvent.changeText(screen.getByTestId("queue-edit"), "then all tests");
  await press("queue-save");
  expect(screen.queryByTestId("queue-edit")).toBeNull();
  await phone.choose("queue-more:q2", say.queue.retry);
  await phone.choose("queue-more:q2", say.queue.remove);
  await phone.choose("queue-more:q1", say.queue.sendNow);
  expect(actions()).toEqual([{ action: "edit", id: "q1", text: "then all tests" }, { action: "retry", id: "q2" }, { action: "remove", id: "q2" }, { action: "sendNow", id: "q1" }]);
});

it("an edit that the computer refused stays in the field", async () => {
  const { phone, chat, press } = await chatPhone({ before: ({ has }) => void (has.queue = [QUEUED]) });
  await phone.choose("queue-more:q1", say.queue.edit);
  await fireEvent.changeText(screen.getByTestId("queue-edit"), "changed");
  chat.has.routes["POST queue"] = () => refusal("REQUEST_CONFLICT", 409);
  await press("queue-save");
  expect(screen.getByTestId("queue-edit").props.value).toBe("changed");
  screen.getByText(say.queue.failedAct);
});

it("a queued message can stop the turn and go at once", async () => {
  const { phone, chat } = await chatPhone({ facts: { running: true }, before: ({ has }) => void (has.queue = [QUEUED]) });
  await phone.choose("queue-more:q1", say.queue.interrupt);
  const order = chat.asked.filter(({ path, body }) => path === "stop" || body?.params?.action === "sendNow").map(({ path }) => path);
  expect(order).toEqual(["stop", "queue"]);
});

it("held messages open, and each can be sent, edited or removed with a way back", async () => {
  const held = JSON.stringify({ version: 1, messages: [{ id: "h1", text: "alpha" }, { id: "h2", text: "beta" }, { id: "h3", text: "gamma" }] });
  const { phone, chat, press, text } = await chatPhone({ stored: { ...SIGNED_IN, "ferryx.referenceChat.queue:host-1|one": held } });
  await press("held-toggle");
  await press("held-send:h1");
  expect(chat.of("POST submit")[0]?.body?.params?.text).toBe("alpha");
  await phone.choose("held-more:h2", say.held.edit);
  expect(text()).toBe("beta");
  await phone.choose("held-more:h3", say.held.remove);
  expect(screen.queryByText("gamma")).toBeNull();
  await press("chat-notice-action");
  screen.getByText("gamma");
  await phone.choose(screen.getByTestId(/^held-more:/).props.testID, say.held.remove);
  await phone.pass(5_000);
  expect(screen.queryByText(say.undo)).toBeNull();
});

it("a real keyboard sends, sends the oldest queued message and edits the newest", async () => {
  const { phone, chat, type } = await chatPhone({ before: ({ has }) => void (has.queue = [QUEUED, { ...QUEUED, id: "q2", text: "last" }]) });
  await type("hello");
  await act(async () => key("enter", { command: true }));
  await phone.settled();
  expect(chat.of("POST submit")).toHaveLength(1);
  await act(async () => key("up", { alt: true }));
  await phone.settled();
  expect(screen.getByTestId("queue-edit").props.value).toBe("last");
  await act(async () => key("enter", { command: true, shift: true }));
  await phone.settled();
  expect(chat.of("POST queue").map(({ body }) => body?.params)).toContainEqual({ action: "sendNow", id: "q1" });
});

it("the context ring tells how full the context is", async () => {
  await chatPhone({ facts: { composer: composerOf(), contextTokens: 184_000 } });
  expect(screen.getByTestId("context-ring").props.accessibilityLabel).toBe(say.context(92, "184k", "200k"));
});

it("spaces and empty lines at the start of the text stay beside a tile", async () => {
  const { handle, phone, type, text } = await chatPhone();
  await act(async () => handle().quote({ messageId: "m1", text: "stale" }));
  await phone.settled();
  await type("\n  - item");
  expect(text()).toBe("\n  - item");
});

it("typing after the cursor was placed leaves it to the keyboard", async () => {
  const { phone } = await chatPhone({ facts: { sentPrompts: ["first"] } });
  await phone.choose("attach", say.recall);
  const box = screen.getByTestId("message");
  expect(box.props.selection).toEqual({ start: 5, end: 5 });
  // The field already was there and tells only of the text.
  await fireEvent.changeText(box, "first!");
  expect(screen.getByTestId("message").props.selection).toBeUndefined();
});

it("a file that is uploaded after the chat was left belongs to the chat it was chosen in", async () => {
  const gate = deferred<void>();
  const { phone, chat, text, type, replaceSession } = await chatPhone();
  await type("look");
  const upload = chat.handle("POST files")!;
  chat.has.routes["POST files"] = async (asked) => {
    await gate.promise;
    return upload(asked);
  };
  willPick({ photos: [picked("a.png", "image/png")] });
  await phone.choose("attach", say.files.photos);
  await replaceSession("three");
  await type("other");
  await act(async () => gate.resolve());
  await phone.settled();
  expect(text()).toBe("other");
  expect(screen.queryByTestId("tile")).toBeNull();
  await replaceSession("one");
  expect(text()).toContain("@.ferryx/a.png");
  expect(screen.getAllByTestId("tile")).toHaveLength(1);
});

it("the copies of pictures that were not read are removed too", async () => {
  const { phone } = await chatPhone();
  willPick({ files: [picked("huge.zip", "application/zip", "x", 11 * 1024 * 1024)] });
  await phone.choose("attach", say.files.files);
  expect(mockFiles.size).toBe(0);
});

it("a chat that was opened while the computer was away shows its queue afterwards", async () => {
  const { phone, studio, chat, replaceSession } = await chatPhone();
  await act(async () => phone.network.change(false));
  await act(async () => studio.drop());
  chat.has.queue = [QUEUED];
  await replaceSession("three");
  expect(screen.queryByText(QUEUED.text)).toBeNull();
  await act(async () => phone.network.change(true));
  await phone.pass(5_000);
  await act(async () => studio.subscribed());
  await phone.pass(5_000);
  screen.getByText(QUEUED.text);
});
