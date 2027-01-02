// The message box below the real transcript, as the app shows them.
import { act, fireEvent, screen } from "@testing-library/react-native";
import { Linking } from "react-native";

import { strings } from "../../../strings";
import { layOut } from "../../testing/phone";
import { answer } from "../../worktrees/testing";
import { chatPhone, lost } from "../testing/chatPhone";

jest.mock("expo-crypto", () => ({
  ...jest.requireActual("expo-crypto"),
  randomUUID: jest.requireActual("node:crypto").randomUUID,
  digest: async (_algorithm: string, bytes: Uint8Array) => new Uint8Array(jest.requireActual("node:crypto").createHash("sha256").update(bytes).digest()).buffer,
}));

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

const said = (id: string, text: string) => ({ id, role: "user", startedAt: "2027-01-01T10:00:00Z", source: "typed", parts: [{ kind: "text", text }] });

async function whole(turns: object[] = [], options: Parameters<typeof chatPhone>[0] = {}) {
  let generation = 1;
  const opened = await chatPhone({
    ...options,
    before(computer) {
      computer.has.turns = turns;
      computer.has.routes["GET history"] = () => answer({ source: "claude-transcript", availability: "native", turns: computer.has.turns, hasMore: false, generation: String(generation), cursor: { streamId: "s", offset: 100 } });
      options.before?.(computer);
    },
  });
  if (screen.queryByTestId("transcript")) await layOut("transcript");
  await opened.phone.settled();
  return { ...opened, next: () => void (generation += 1) };
}

it("a message shows at once below what was said, and once when the computer has it", async () => {
  const { chat, phone, studio, type, press, next } = await whole([said("u1", "hello")]);
  await type("deploy it");
  await press("send");
  expect(screen.getAllByText("deploy it")).toHaveLength(1);
  chat.has.turns = [said("u1", "hello"), said("u2", "deploy it")];
  next();
  await act(async () => studio.say({ type: "agentConversationChanged", sessionId: "one" }));
  await phone.pass(5_000);
  expect(screen.getAllByText("deploy it")).toHaveLength(1);
  expect(chat.of("POST submit")).toHaveLength(1);
});

it("a proposed first message goes through the message box, which keeps one without an answer", async () => {
  const { chat, phone } = await whole([], { before: ({ has }) => void (has.routes["POST submit"] = lost) });
  await fireEvent.press(screen.getAllByTestId("starter")[0]!);
  await phone.settled();
  expect(chat.of("POST submit")).toHaveLength(1);
  screen.getByText(strings.chatWriting.unknown.title);
});

it("the branch of the chat and its pull request show above it", async () => {
  const open = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
  const { press } = await whole([said("u1", "hello")], { pullRequest: true });
  expect(screen.getByTestId("branch-chip")).toHaveTextContent("ferryx/app/login");
  await press("pull-request-chip");
  expect(open).toHaveBeenCalledWith("https://github.com/me/app/pull/12");
});

it("how chats are shown is chosen once for the phone", async () => {
  const { phone, press } = await whole([said("u1", "hello")]);
  await press("chat-more");
  await press("calls-hide-all");
  await press("announce-everything");
  await fireEvent(screen.getByTestId("option-math"), "press");
  await phone.settled();
  expect([phone.data.preference("toolCallVisibility"), phone.data.preference("announceLevel")]).toEqual(["hide-all", "everything"]);
  expect(phone.kept.get("ferryx.paneChat.renderMath")).toBe("false");
});
