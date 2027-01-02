import { act, render } from "@testing-library/react-native";

import type { Clock } from "../../../connection/types";
import type { ChatLane } from "../transcript/contract";
import type { Asked } from "./prompt";
import { type Answered, usePrompt } from "./usePrompt";

let mockSendCalls = 0;
let mockSend: () => Promise<{ readonly problem: string } | "unknown" | null> = async () => null;

jest.mock("./prompt", () => ({
  followPrompt: () => ({ look: async () => undefined, answered: () => undefined, close: () => undefined }),
  resolvePrompt: async () => "done",
  sendAnswer: () => {
    mockSendCalls += 1;
    return mockSend();
  },
}));

const lane = { target: null, session: { sessionId: "s1" }, link: null, onFrame: () => () => undefined } as unknown as ChatLane;
const clock = {} as unknown as Clock;
const asked: Asked = {
  prompt: {
    id: "p1",
    agent: "claude",
    title: "Approve",
    question: "Run?",
    kind: "approval",
    body: null,
    options: [{ label: "Yes", description: null }],
    multiSelect: false,
    customOptionIndex: null,
    steps: [],
    fallback: false,
  },
  revision: "r1",
};

test("clears busy and sending guard if sendAnswer rejects", async () => {
  mockSendCalls = 0;
  let answeredCount = 0;
  const box: { current: ReturnType<typeof usePrompt> | null } = { current: null };
  function Harness() {
    box.current = usePrompt(lane, () => lane, clock, () => {
      answeredCount += 1;
    });
    return null;
  }

  await render(<Harness />);
  mockSend = () => Promise.reject(new Error("boom"));
  await act(async () => {
    await expect(box.current?.answer(asked, { optionIndex: 0 })).rejects.toThrow("boom");
  });

  expect(box.current?.busy).toBe(false);

  mockSend = async () => null;
  let second: Answered | undefined;
  await act(async () => {
    second = await box.current?.answer(asked, { optionIndex: 0 });
  });

  expect(second).toBeNull();
  expect(mockSendCalls).toBe(2);
  expect(answeredCount).toBe(1);
});
