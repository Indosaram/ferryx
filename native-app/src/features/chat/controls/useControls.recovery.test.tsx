import { act, render } from "@testing-library/react-native";

import { strings } from "../../../strings";
import type { Notice } from "../composer/Parts";
import type { ChatLane, TranscriptFacts } from "../transcript/contract";
import type { Control } from "./chatControls";
import { useControls } from "./useControls";
import type { Prompting } from "./usePrompt";

let mockApplyCalls = 0;
let mockApply: () => Promise<"applied" | "rejected" | "unknown" | "picker"> = async () => "applied";

jest.mock("../../../ui", () => ({ haptic: () => undefined }));
jest.mock("./chatControls", () => ({
  controlsOf: () => ({ model: null, effort: null, access: null, others: [] }),
  applyControl: () => {
    mockApplyCalls += 1;
    return mockApply();
  },
}));

const lane = {} as unknown as ChatLane;
const facts: TranscriptFacts = { empty: true, running: false, composer: null, contextTokens: null, sentPrompts: [] };
const prompting: Prompting = {
  asked: null,
  busy: false,
  answer: async () => null,
  resolve: async () => true,
};
const control: Control = {
  id: "model",
  label: "Model",
  values: [{ id: "v1", label: "One" }, { id: "v2", label: "Two" }],
  current: null,
  apply: "start-only",
};

test("clears pending and allows further control changes after a rejection", async () => {
  mockApplyCalls = 0;
  const notices: (Notice | null)[] = [];
  const box: { current: ReturnType<typeof useControls> | null } = { current: null };
  function Harness() {
    box.current = useControls(() => lane, facts, prompting, (notice) => notices.push(notice));
    return null;
  }

  await render(<Harness />);
  mockApply = () => Promise.reject(new Error("boom"));
  await act(async () => {
    box.current?.change(control, "v1");
    await Promise.resolve();
    await Promise.resolve();
  });

  expect(box.current?.pending).toBeNull();
  expect([invalid URL](-1)).toEqual({ text: strings.chatWriting.controls.unknown("One"), problem: true });

  mockApply = async () => "applied";
  await act(async () => {
    box.current?.change(control, "v2");
    await Promise.resolve();
    await Promise.resolve();
  });

  expect(mockApplyCalls).toBe(2);
  expect(box.current?.pending).toBeNull();
  expect([invalid URL](-1)).toEqual({ text: strings.chatWriting.controls.applied("Two"), problem: false });
});
