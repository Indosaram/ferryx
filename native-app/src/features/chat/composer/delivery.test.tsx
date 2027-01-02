import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import { deferred, manualClock } from "../../../connection/testing/fakes";
import type { ResponseLike } from "../../../connection/types";
import { strings } from "../../../strings";
import { openPhone, SIGNED_IN } from "../../testing/phone";
import { agent } from "../../worktrees/screenTesting";
import { answer, refusal } from "../../worktrees/testing";
import { chatPhone, lost, question } from "../testing/chatPhone";
import { storesOf } from "./stores";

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

const DRAFT = "ferryx.referenceChat.draft:host-1|one";
const OUTBOX = "ferryx.native.chatOutbox:host-1|one";
const pressAlert = (label: string) => jest.spyOn(Alert, "alert").mockImplementation((_title, _detail, buttons) => buttons?.find(({ text }) => text === label)?.onPress?.());

it("a message is sent once, leaves the box and shows in the conversation", async () => {
  const { chat, type, press, text, outgoing } = await chatPhone();
  await type("  fix the login  ");
  await press("send");
  expect(chat.of("POST submit").map(({ body }) => body?.params)).toEqual([{ text: "fix the login", attachmentIds: [], origin: "chat" }]);
  expect(outgoing().map((message) => message.text)).toEqual(["fix the login"]);
  expect(text()).toBe("");
});

it("a second press while the first is on its way sends nothing", async () => {
  const gate = deferred<ResponseLike>();
  const { phone, chat, type, press, text } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = () => gate.promise) });
  await type("one");
  const button = screen.getByTestId("send");
  await fireEvent.press(button);
  expect(screen.queryByTestId("send")).toBeNull();
  await type("two");
  expect(screen.queryByTestId("send")).toBeNull();
  await act(async () => gate.resolve(answer({ ok: true, data: {} })));
  await phone.settled();
  expect(chat.of("POST submit")).toHaveLength(1);
  expect(text()).toBe("two");
  await press("send");
  expect(chat.of("POST submit")).toHaveLength(2);
});

it("a refused message is back in the box with the reason, above what was typed since", async () => {
  const gate = deferred<ResponseLike>();
  const { phone, type, text, outgoing } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = () => gate.promise) });
  await type("first");
  await fireEvent.press(screen.getByTestId("send"));
  await type("second");
  await act(async () => gate.resolve(refusal("FORBIDDEN", 403)));
  await phone.settled();
  expect(text()).toBe("first\nsecond");
  screen.getByText(say.refusals.viewOnly);
  expect(outgoing()).toEqual([]);
});

it("a message whose answer got lost is never sent again on its own", async () => {
  const { phone, chat, studio, type, press, text } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  screen.getByText(say.unknown.title);
  screen.getByText("deploy it");
  expect(text()).toBe("");
  await phone.pass(120_000);
  await act(async () => studio.drop());
  await phone.pass(120_000);
  expect(chat.of("POST submit")).toHaveLength(1);
  // Nothing may overtake it, and nothing typed is lost over it.
  await type("and then this");
  if (screen.queryByTestId("send")) await press("send");
  expect(chat.of("POST submit")).toHaveLength(1);
  expect(text()).toBe("and then this");
});

it("checking only reads, and finds a message that did arrive", async () => {
  const { chat, type, press } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  await press("unconfirmed-check");
  screen.getByText(say.unknown.notFound);
  const posts = chat.asked.filter(({ method }) => method === "POST").map(({ path }) => path);
  expect(posts.filter((path) => path === "submit")).toHaveLength(1);
  chat.has.turns = [{ id: "t1", role: "user", startedAt: new Date(1e15).toISOString(), parts: [{ kind: "text", text: "deploy it" }] }];
  await press("unconfirmed-check");
  expect(screen.queryByText(say.unknown.title)).toBeNull();
  screen.getByText(say.unknown.arrived);
  expect(chat.of("POST submit")).toHaveLength(1);
});

it("the same words from before do not count as the lost message", async () => {
  const { chat, type, press } = await chatPhone({
    facts: { sentPrompts: ["continue"] },
    before({ has }) {
      has.routes["POST submit"] = lost;
      has.turns = [{ id: "t1", role: "user", parts: [{ kind: "text", text: "continue" }] }];
    },
  });
  await type("continue");
  await press("send");
  await press("unconfirmed-check");
  screen.getByText(say.unknown.notFound);
  expect(chat.of("POST submit")).toHaveLength(1);
});

it("the conversation showing the lost message settles it", async () => {
  const { type, press, say: tell } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  await tell({ sentPrompts: ["deploy it"] });
  expect(screen.queryByText(say.unknown.title)).toBeNull();
});

it("sending a lost message again asks first and repeats the same request", async () => {
  const { phone, chat, type, press } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  const asking = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  await phone.choose("unconfirmed-more", say.unknown.again);
  expect(asking).toHaveBeenCalledWith(say.unknown.againQuestion, say.unknown.againDetail, expect.anything());
  expect(chat.of("POST submit")).toHaveLength(1);
  // The computer still works on the first one: that is no refusal.
  chat.has.routes["POST submit"] = () => refusal("REQUEST_CONFLICT", 409);
  pressAlert(say.unknown.again);
  await phone.choose("unconfirmed-more", say.unknown.again);
  screen.getByText(say.unknown.title);
  chat.has.routes["POST submit"] = () => answer({ ok: true, data: {} });
  await phone.choose("unconfirmed-more", say.unknown.again);
  expect(screen.queryByText(say.unknown.title)).toBeNull();
  expect(new Set(chat.of("POST submit").map(({ body }) => body?.requestId)).size).toBe(1);
});

it("a lost message can be edited or discarded", async () => {
  const { phone, type, press, text } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  await press("unconfirmed-edit");
  expect(text()).toBe("deploy it");
  expect(screen.queryByText(say.unknown.title)).toBeNull();
  await press("send");
  await phone.choose("unconfirmed-more", say.unknown.discard);
  expect(screen.queryByText(say.unknown.title)).toBeNull();
  expect(text()).toBe("");
});

it("an app that was closed during a send shows the message as not confirmed and sends nothing", async () => {
  const { chat } = await chatPhone({ stored: { ...SIGNED_IN, [OUTBOX]: JSON.stringify([{ id: "r-1", text: "deploy it", at: 1, kind: "message", repeated: false }]) } });
  screen.getByText(say.unknown.title);
  screen.getByText("deploy it");
  expect(chat.of("POST submit")).toEqual([]);
});

it("a message is on the phone's disk before it leaves the phone", async () => {
  let atSend: string | undefined;
  const { phone, chat, type, press } = await chatPhone();
  chat.has.routes["POST submit"] = () => {
    atSend = phone.kept.get(OUTBOX);
    return answer({ ok: true, data: {} });
  };
  await type("deploy it");
  await press("send");
  expect(atSend).toContain("deploy it");
  expect(phone.kept.get(OUTBOX)).toBeUndefined();
  expect(phone.kept.get(DRAFT)).toBeUndefined();
});

it("while the computer is away a message stays in the box", async () => {
  const { chat, type, press, text, studio, phone } = await chatPhone();
  await type("deploy it");
  await act(async () => phone.network.change(false));
  await act(async () => studio.drop());
  await phone.settled();
  await press("send");
  expect(text()).toBe("deploy it");
  screen.getByText(say.refusals.offline);
  expect(chat.of("POST submit")).toEqual([]);
});

it("the texts of the previous app are there after the upgrade", async () => {
  const { text } = await chatPhone({ stored: {
    ...SIGNED_IN,
    "ferryx.referenceChat.draft:host-1|one": "half a thought",
    "ferryx.referenceChat.queue:host-1|one": JSON.stringify({ version: 1, messages: [{ id: "h1", text: "later" }] }),
  } });
  expect(text()).toBe("half a thought");
  screen.getByText(say.held.title(1));
});

it("each chat keeps its own draft, also over a restart", async () => {
  const { phone, type, text, open } = await chatPhone();
  await type("for one");
  await phone.pass(400);
  expect(phone.kept.get(DRAFT)).toContain("for one");
  await act(async () => phone.navigation.goBack());
  await phone.settled();
  await open("session:two");
  expect(text()).toBe("");
  await act(async () => phone.navigation.goBack());
  await phone.settled();
  await open("session:one");
  expect(text()).toBe("for one");
});

it("signing out takes the drafts away, also one that was not written yet", async () => {
  const { phone, type } = await chatPhone();
  await type("secret");
  await act(async () => void (await phone.data.signOut()));
  await phone.pass(1_000);
  expect([...phone.kept].filter(([key, value]) => key.startsWith("ferryx.referenceChat") || value.includes("secret"))).toEqual([]);
});

it("a phone that cannot store the draft says so", async () => {
  const { phone, type } = await chatPhone();
  jest.spyOn(phone.data.chatTexts, "set").mockRejectedValue(new Error("full"));
  await type("precious");
  await phone.pass(400);
  screen.getByText(say.unsaved);
});

it("text that does not answer the open question is held, not typed into it", async () => {
  const { chat, type, press, ask, text } = await chatPhone();
  await ask(question({ customOptionIndex: null }));
  await type("do something else");
  await press("send");
  expect(chat.of("POST submit")).toEqual([]);
  expect(chat.of("POST answer")).toEqual([]);
  screen.getByText(say.refusals.promptHeld);
  screen.getByText(say.held.title(1));
  expect(text()).toBe("");
});

it("an answer from a server in between that gave up is no answer", async () => {
  const { type, press, text } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = () => ({ status: 502, headers: {}, body: new TextEncoder().encode("Bad gateway") })) });
  await type("deploy it");
  await press("send");
  screen.getByText(say.unknown.title);
  expect(text()).toBe("");
});

it("a send that the person signed out of brings nothing back", async () => {
  const gate = deferred<ResponseLike>();
  const { phone, type } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = () => gate.promise) });
  await type("secret");
  await fireEvent.press(screen.getByTestId("send"));
  await phone.settled();
  await act(async () => void (await phone.data.signOut()));
  await act(async () => gate.resolve(refusal("FORBIDDEN", 403)));
  await phone.pass(1_000);
  expect([...phone.kept.values()].filter((value) => value.includes("secret"))).toEqual([]);
});

it("a session that the service ended keeps what was just typed", async () => {
  const { phone, type } = await chatPhone();
  await type("precious");
  await act(async () => phone.data.sessionEnded({ token: "account-1" }));
  await phone.settled();
  expect(phone.kept.get(DRAFT)).toContain("precious");
});

it("unsent texts follow a session that its computer restored under another id", async () => {
  const old = "ferryx.referenceChat.draft:host-1|old";
  const { phone, text } = await chatPhone({
    sessions: [agent("one", { continuity: { state: "restored", owned: true, recoveredFrom: "old" } })],
    stored: { ...SIGNED_IN, [old]: "half a thought" },
  });
  expect(text()).toBe("half a thought");
  expect(phone.kept.has(old)).toBe(false);
});

it("a lost message that turns up while the person is asked is not sent again", async () => {
  const { phone, chat, type, press, say: tell } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  let sendAgain = () => {};
  jest.spyOn(Alert, "alert").mockImplementation((_title, _detail, buttons) => void (sendAgain = () => buttons?.find(({ text }) => text === say.unknown.again)?.onPress?.()));
  await phone.choose("unconfirmed-more", say.unknown.again);
  await tell({ sentPrompts: ["deploy it"] });
  await act(async () => sendAgain());
  await phone.settled();
  expect(chat.of("POST submit")).toHaveLength(1);
});

it("another message with only a file does not settle a lost one", async () => {
  const mention = (name: string) => `@.ferryx-reference-chat-files/${name}/${name}.png`;
  const { type, press, say: tell } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type(mention("one"));
  await press("send");
  await tell({ sentPrompts: [mention("two")] });
  screen.getByText(say.unknown.title);
  await tell({ sentPrompts: [mention("two"), mention("one")] });
  expect(screen.queryByText(say.unknown.title)).toBeNull();
});

it("a computer that ran out of time did not refuse the message", async () => {
  const { type, press, text } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = () => refusal("REQUEST_TIMEOUT", 408)) });
  await type("deploy it");
  await press("send");
  screen.getByText(say.unknown.title);
  expect(text()).toBe("");
});

it("the next account sees nothing of what was typed before", async () => {
  const { phone, type } = await chatPhone();
  await type("secret");
  const stores = storesOf(phone.data, manualClock());
  const place = { target: { hostId: "host-1", ownerId: "", epoch: "", backendSessionId: "one" } };
  expect(stores.drafts.read(place).text).toBe("secret");
  await act(async () => void (await phone.data.signOut()));
  expect(stores.drafts.read(place).text).toBe("");
});
