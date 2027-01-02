import { act, fireEvent, screen } from "@testing-library/react-native";

import { deferred } from "../../../connection/testing/fakes";
import type { ResponseLike } from "../../../connection/types";
import { strings } from "../../../strings";
import { SIGNED_IN } from "../../testing/phone";
import { agent } from "../../worktrees/screenTesting";
import { answer, refusal } from "../../worktrees/testing";
import { press as key, willPick } from "../composer/testing/phoneParts";
import { approval, chatPhone, composerOf, lost, question } from "../testing/chatPhone";

const mockBytes = jest.fn(async () => new Uint8Array([1, 2, 3]));
jest.mock("expo-file-system", () => ({ File: class { bytes = () => mockBytes(); delete = () => undefined; } }));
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

const answers = (chat: Awaited<ReturnType<typeof chatPhone>>["chat"]) => chat.of("POST answer").map(({ body }) => body?.params);
const ACCESS = { id: "permission", label: "Permission", values: ["supervised", "auto-accept-edits", "full-access", "plan"], current: "supervised", apply: "command" };

it("an approval shows the command and is answered once", async () => {
  const gate = deferred<ResponseLike>();
  const { phone, chat, ask } = await chatPhone();
  await ask(approval());
  screen.getByText("rm -rf build");
  chat.has.routes["POST answer"] = () => gate.promise;
  const button = screen.getByTestId("prompt-approve");
  await fireEvent.press(button);
  await fireEvent.press(button);
  chat.has.prompt = null;
  await act(async () => gate.resolve(answer({ ok: true, data: {} })));
  await phone.settled();
  expect(answers(chat)).toEqual([{ promptId: "p2", screenRevision: "r1", answer: { optionIndex: 0 } }]);
  expect(screen.queryByTestId("prompt-card")).toBeNull();
});

it("declining can go with a note, which is the next message", async () => {
  const { phone, chat, ask, press } = await chatPhone();
  await ask(approval());
  await phone.choose("prompt-more", say.prompt.declineNote);
  await fireEvent.changeText(screen.getByTestId("prompt-own"), "use git clean");
  await press("prompt-send-own");
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { optionIndex: 2 } })]);
  expect(chat.of("POST submit")[0]?.body?.params?.text).toBe("use git clean");
});

it("a note is not sent when the refusal did not arrive", async () => {
  const { phone, chat, ask, press } = await chatPhone();
  await ask(approval());
  chat.has.routes["POST answer"] = lost;
  await phone.choose("prompt-more", say.prompt.declineNote);
  await fireEvent.changeText(screen.getByTestId("prompt-own"), "use git clean");
  await press("prompt-send-own");
  expect(chat.of("POST submit")).toEqual([]);
  screen.getByText(say.prompt.unknown);
  expect(screen.getByTestId("prompt-own").props.value).toBe("use git clean");
});

it("more options warn when a choice also covers later requests", async () => {
  const { phone, chat, ask } = await chatPhone();
  await ask(approval());
  await phone.choose("prompt-more", `Yes, and don't ask again for rm (${say.prompt.remembers})`);
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { optionIndex: 1 } })]);
});

it("tapping an option answers a question", async () => {
  const { chat, ask, press } = await chatPhone();
  await ask(question());
  await press("prompt-option-1");
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { optionIndex: 1 } })]);
});

it("several options are ticked and then submitted", async () => {
  const { chat, ask, press } = await chatPhone();
  await ask(question({ multiSelect: true }));
  await press("prompt-option-1");
  await press("prompt-option-0");
  screen.getByText(say.prompt.submitCount(2));
  await press("prompt-submit");
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { optionIndices: [0, 1] } })]);
});

it("an answer of one's own can be typed in the card or in the message box", async () => {
  const { chat, ask, press, type, text } = await chatPhone();
  await ask(question());
  await fireEvent.changeText(screen.getByTestId("prompt-own"), "Green");
  await press("prompt-send-own");
  await ask(question({ promptId: "p3" }), "r2");
  await type("Violet");
  await press("send");
  expect(answers(chat).map((params) => params?.answer)).toEqual([{ customText: "Green" }, { customText: "Violet" }]);
  expect(text()).toBe("");
  expect(chat.of("POST submit")).toEqual([]);
});

it("a typed answer to an approval has to be confirmed", async () => {
  const { chat, ask, press, type, pressText, text } = await chatPhone();
  await ask(approval());
  await type("yes");
  await press("send");
  screen.getByText(say.prompt.confirmQuestion("Yes"));
  expect(answers(chat)).toEqual([]);
  await pressText(say.prompt.cancel);
  expect(text()).toBe("yes");
  await press("send");
  await pressText(say.prompt.confirm);
  expect(answers(chat)).toHaveLength(1);
  expect(text()).toBe("");
});

it("a question this app cannot show is answered in the terminal", async () => {
  const { ask } = await chatPhone();
  await ask(question({ fallback: true }));
  screen.getByText(say.prompt.noTerminal);
  expect(screen.queryByTestId("prompt-option-0")).toBeNull();
});

it("an answer without confirmation is not repeated and can be dismissed", async () => {
  const { chat, ask, press, pressText } = await chatPhone();
  await ask(question());
  chat.has.routes["POST answer"] = () => {
    chat.has.prompt = question({ answerStatus: "outcomeUnknown" });
    return lost();
  };
  await press("prompt-option-0");
  screen.getAllByText(say.prompt.unknown);
  expect(screen.queryByTestId("prompt-option-0")).toBeNull();
  await pressText(say.prompt.unknownDismiss);
  expect(screen.queryByTestId("prompt-card")).toBeNull();
  expect(chat.of("POST answer")).toHaveLength(1);
});

it("files go with an answer; one that failed blocks it until it is retried or removed", async () => {
  const { chat, ask, press, pressText } = await chatPhone();
  await ask(question());
  willPick({ files: [{ uri: "cache:log.txt", name: "log.txt", type: "text/plain", size: 3 }] });
  chat.has.routes["POST files"] = lost;
  await pressText(say.prompt.attach);
  screen.getByTestId("answer-file");
  await press("prompt-option-0");
  expect(answers(chat)).toEqual([]);
  delete chat.has.routes["POST files"];
  await pressText(say.prompt.retry);
  await press("prompt-option-0");
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { customText: expect.stringContaining(".ferryx/log.txt") } })]);
});

it("an answer file can be removed", async () => {
  const { ask, pressText, phone } = await chatPhone();
  await ask(question());
  willPick({ files: [{ uri: "cache:log.txt", name: "log.txt", type: "text/plain", size: 3 }] });
  await pressText(say.prompt.attach);
  await fireEvent.press(screen.getByLabelText(say.files.remove("log.txt")));
  await phone.settled();
  expect(screen.queryByTestId("answer-file")).toBeNull();
});

it("the question folds away and comes back, and a new one shows itself", async () => {
  const { ask, press } = await chatPhone();
  await ask(question());
  await press("shelf-later");
  expect(screen.queryByTestId("prompt-card")).toBeNull();
  await press("shelf-show");
  screen.getByTestId("prompt-card");
  await press("shelf-later");
  await ask(question({ promptId: "p9", question: "Another?" }), "r2");
  screen.getByText("Another?");
});

it("several decisions are turned over one by one", async () => {
  const { ask, press, type } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await type("deploy it");
  await press("send");
  await ask(question());
  screen.getByText(say.prompt.position(1, 2));
  await press("shelf-next");
  screen.getByText(say.prompt.position(2, 2));
  await press("shelf-previous");
  screen.getByText(say.prompt.position(1, 2));
});

it("digits answer, arrows turn over and Escape folds on a real keyboard", async () => {
  const { chat, ask, phone } = await chatPhone();
  await ask(question());
  await act(async () => key("escape"));
  screen.getByTestId("shelf-show");
  await fireEvent.press(screen.getByTestId("shelf-show"));
  await act(async () => key("2"));
  await phone.settled();
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { optionIndex: 1 } })]);
});

it("the settings of the chat open as a sheet and change the model once", async () => {
  const { chat, press } = await chatPhone({ facts: { composer: composerOf() } });
  await press("chat-settings");
  await press("model:haiku");
  expect(chat.of("POST control").map(({ body }) => [body?.controlId, body?.valueId])).toEqual([["model", "haiku"]]);
  screen.getByText(say.controls.applied("Haiku"));
});

it("a change without an answer is not sent a second time", async () => {
  const { chat, press } = await chatPhone({ facts: { composer: composerOf() }, before: ({ has }) => void (has.routes["POST control"] = lost) });
  await press("chat-settings");
  await press("model:haiku");
  screen.getByText(say.controls.unknown("Haiku"));
  await press("chat-settings");
  await press("model:haiku");
  expect(chat.of("POST control")).toHaveLength(1);
});

it("the effort of the running agent can be changed", async () => {
  const { chat, press } = await chatPhone({ facts: { composer: composerOf() } });
  await press("chat-settings");
  await press("effort:high");
  expect(chat.of("POST control").map(({ body }) => [body?.controlId, body?.valueId])).toEqual([["effort", "high"]]);
});

it("access and the other options of the agent can be changed", async () => {
  const thinking = { id: "thinking", label: "Thinking", values: ["on", "off"], current: "on", apply: "command" };
  const { phone, chat, press } = await chatPhone({ facts: { composer: composerOf({ options: [ACCESS, thinking] }) } });
  await press("chat-settings");
  for (const mode of ["Supervised", "Auto-accept edits", "Full access", "Plan"]) screen.getByText(mode);
  await press("permission:plan");
  await press("chat-settings");
  await press("thinking:off");
  await act(async () => key("a", { command: true, shift: true }));
  await phone.settled();
  expect(chat.of("POST control").map(({ body }) => [body?.controlId, body?.valueId])).toEqual([["permission", "plan"], ["thinking", "off"], ["permission", "auto-accept-edits"]]);
});

it("a setting that only the agent's own list has is not claimed to be changed", async () => {
  const { chat, press } = await chatPhone({ facts: { composer: composerOf({ models: { apply: "agent-picker", current: "opus", choices: [{ id: "haiku", label: "Haiku", efforts: [] }] } }) } });
  await press("chat-settings");
  await press("model:haiku");
  screen.getByText(say.controls.picker);
  expect(chat.of("POST control")).toEqual([]);
});

it("models are searched, and favorites come first and are kept", async () => {
  const choices = Array.from({ length: 8 }, (_, index) => ({ id: `m${index}`, label: `Model ${index}`, efforts: [] }));
  const { phone, press } = await chatPhone({ facts: { composer: composerOf({ models: { apply: "command", current: "m0", choices } }) } });
  await press("chat-settings");
  await press("favorite:m6");
  expect(phone.data.preference("favoriteModels")).toEqual(["claude:m6"]);
  expect(screen.getAllByTestId(/^model:/)[0]?.props.testID).toBe("model:m6");
  await press("only-favorites");
  expect(screen.getAllByTestId(/^model:/)).toHaveLength(1);
  await press("only-favorites");
  await fireEvent.changeText(screen.getByTestId("search-models"), "model 3");
  expect(screen.getAllByTestId(/^model:/).map(({ props }) => props.testID)).toEqual(["model:m3"]);
});

const launches = (studio: Awaited<ReturnType<typeof chatPhone>>["studio"]) => studio.asked.filter(({ method, path }) => method === "POST" && path === "/api/v1/sessions").map(({ body }) => body as { startup: object });

it("a new chat starts with the chosen agent, model, effort and access, which are kept for the next", async () => {
  const { phone, studio, press } = await chatPhone({ stored: { ...SIGNED_IN, "ferryx.native.knownModels.v1": JSON.stringify({ claude: [{ id: "opus", label: "Opus" }] }) } });
  studio.has.routes["POST /api/v1/sessions"] = () => answer({ sessionId: "three", daemonEpoch: "7" });
  await press("chat-settings");
  await press("new-chat-options");
  expect(screen.getByTestId("agent:omo").props.accessibilityState).toMatchObject({ checked: true });
  await press("agent:claude");
  await press("model:opus");
  await press("next-effort:high");
  await press("access:supervised");
  await press("start-chat");
  expect(launches(studio)).toHaveLength(1);
  const startup = JSON.stringify(launches(studio)[0]?.startup);
  for (const part of ["claude", "opus", "high", "supervised"]) expect(startup).toContain(part);
  expect(["preferredHarness", "preferredEffort", "preferredPermissionMode"].map((name) => phone.data.preference(name as "preferredHarness"))).toEqual(["claude", "high", "supervised"]);
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Session", params: { sessionId: "three" } });
});

it("a chat that did not start says why and can be tried again with its message", async () => {
  const { studio, press } = await chatPhone();
  studio.has.routes["POST /api/v1/sessions"] = () => refusal("AGENT_NOT_INSTALLED", 409);
  await press("chat-settings");
  await press("new-chat-options");
  await fireEvent.changeText(screen.getByTestId("first-message"), "hello");
  await press("start-chat");
  screen.getByText(strings.sessions.startFailed.notInstalled("OMO", "studio"));
  expect(screen.getByTestId("first-message").props.value).toBe("hello");
  await press("start-chat");
  expect(launches(studio)).toHaveLength(2);
});

it("a start without an answer is not repeated and leads to the sessions", async () => {
  const { phone, studio, press } = await chatPhone();
  studio.has.routes["POST /api/v1/sessions"] = lost;
  await press("chat-settings");
  await press("new-chat-options");
  await press("start-chat");
  screen.getByText(say.newChat.unknown);
  await press("start-chat");
  expect(launches(studio)).toHaveLength(1);
  await press("show-sessions");
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Sessions");
});

it("an old computer is not asked to start an agent", async () => {
  const { studio, press } = await chatPhone();
  studio.has.capabilities = [];
  await act(async () => studio.drop());
  await press("chat-settings");
  await press("new-chat-options");
  if (screen.getByTestId("start-chat").props.accessibilityState.disabled !== true) await press("start-chat");
  expect(launches(studio)).toEqual([]);
});

it("where no agent runs, the message starts a new chat and arrives there once", async () => {
  const { phone, chat, studio, type, press, text } = await chatPhone({ before: ({ has }) => void (has.routes["POST submit"] = () => refusal("AGENT_NOT_RUNNING", 409)) });
  studio.has.routes["POST /api/v1/sessions"] = () => {
    studio.has.sessions = [agent("one"), agent("three")];
    return answer(agent("three"));
  };
  await type("fix the login");
  await press("send");
  expect(text()).toBe("fix the login");
  await press("chat-notice-action");
  expect(screen.getByTestId("first-message").props.value).toBe("fix the login");
  await press("start-chat");
  await phone.settled();
  const enqueued = chat.of("POST queue").filter(({ body }) => body?.params?.action === "enqueue");
  expect(enqueued.map(({ body }) => body?.params?.text)).toEqual(["fix the login"]);
  expect([...phone.kept].filter(([, value]) => value.includes("fix the login"))).toEqual([]);
});

it("the conversation can go on as a copy in a new session", async () => {
  const { phone, studio, press } = await chatPhone({ capabilities: ["terminalContinueV1"], providerSession: { key: "session_id", id: "abc-123" } });
  studio.has.routes["POST /api/v1/sessions"] = () => answer({ sessionId: "three", daemonEpoch: "7" });
  await press("chat-settings");
  await press("continue-fork");
  expect(launches(studio).map(({ startup }) => startup)).toEqual([expect.objectContaining({ kind: "agentContinue", mode: "fork" })]);
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ params: { sessionId: "three" } });
});

it("a sheet closes with its button", async () => {
  const { phone, press } = await chatPhone();
  await press("chat-settings");
  await fireEvent.press(screen.getByLabelText("Close"));
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Session");
});

it("an answer whose result got lost cannot be given a second time until the person looked", async () => {
  const { chat, ask, press, pressText } = await chatPhone();
  await ask(question());
  chat.has.routes["POST answer"] = lost;
  await press("prompt-option-0");
  // The computer does not know of the answer and still shows the question as open.
  expect(screen.queryByTestId("prompt-option-0")).toBeNull();
  screen.getByText(say.prompt.unknown);
  chat.has.routes["POST prompt/resolve"] = () => refusal("REQUEST_CONFLICT", 409);
  await pressText(say.prompt.unknownDismiss);
  screen.getByTestId("prompt-option-0");
  expect(chat.of("POST answer")).toHaveLength(1);
});

it("a question that is still open long after its answer was taken comes back", async () => {
  const { phone, chat, ask, press } = await chatPhone();
  await ask(question());
  chat.has.routes["POST answer"] = () => answer({ ok: true, data: {} });
  await press("prompt-option-0");
  await phone.settled();
  expect([1, screen.queryByTestId("prompt-card") !== null, chat.of("POST answer").length, chat.of("GET prompt").length, phone.clock?.now?.()]).toEqual([1, false, 1, expect.anything(), expect.anything()]);
  await phone.pass(3_000);
  expect([2, screen.queryByTestId("prompt-card") !== null, chat.of("POST answer").length, chat.of("GET prompt").length, phone.clock?.now?.()]).toEqual([2, false, 1, expect.anything(), expect.anything()]);
  for (let passed = 0; passed < 4; passed += 1) await phone.pass(3_000);
  screen.getByTestId("prompt-card");
});

it("a note is not sent while another answer is on its way", async () => {
  const gate = deferred<ResponseLike>();
  const { phone, chat, ask, press } = await chatPhone();
  await ask(approval());
  chat.has.routes["POST answer"] = () => gate.promise;
  await phone.choose("prompt-more", say.prompt.declineNote);
  await fireEvent.changeText(screen.getByTestId("prompt-own"), "use git clean");
  const send = screen.getByTestId("prompt-send-own");
  await fireEvent.press(screen.getByTestId("prompt-approve"));
  await fireEvent.press(send);
  await phone.settled();
  expect(chat.of("POST submit")).toEqual([]);
  await act(async () => gate.resolve(answer({ ok: true, data: {} })));
  await phone.settled();
  expect(answers(chat)).toEqual([expect.objectContaining({ answer: { optionIndex: 0 } })]);
  expect(chat.of("POST submit")).toEqual([]);
});

it("the last favorite can be removed while only favorites are shown", async () => {
  const choices = Array.from({ length: 8 }, (_, index) => ({ id: `m${index}`, label: `Model ${index}`, efforts: [] }));
  const { press } = await chatPhone({ facts: { composer: composerOf({ models: { apply: "command", current: "m0", choices } }) } });
  await press("chat-settings");
  await press("favorite:m6");
  await press("only-favorites");
  expect(screen.getAllByTestId(/^model:/)).toHaveLength(1);
  await press("favorite:m6");
  expect(screen.getAllByTestId(/^model:/).length).toBeGreaterThan(1);
});
