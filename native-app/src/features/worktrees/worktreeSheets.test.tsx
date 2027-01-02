import { act, fireEvent, screen } from "@testing-library/react-native";

import { deferred } from "../../connection/testing/fakes";
import type { ResponseLike } from "../../connection/types";
import { strings } from "../../strings";
import type * as deletion from "./deletion";
import { studioPhone } from "./screenTesting";
import { answer } from "./testing";

let mockDeleteWorktree: typeof deletion.deleteWorktree | null = null;

jest.mock("./deletion", () => {
  const actual = jest.requireActual<typeof import("./deletion")>("./deletion");
  return {
    ...actual,
    readPreview: async () => null,
    asksTwice: () => false,
    blockerOf: () => null,
    deleteWorktree: (...args: Parameters<typeof actual.deleteWorktree>) =>
      mockDeleteWorktree ? mockDeleteWorktree(...args) : actual.deleteWorktree(...args),
  };
});

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => {
  mockDeleteWorktree = null;
  jest.restoreAllMocks();
});

test("NewWorktreeSheet blocks back navigation while creating and closes once done", async () => {
  const pending = deferred<ResponseLike>();
  const { phone } = await studioPhone({ routes: { "POST /api/v1/workspace/worktrees": () => pending.promise } });
  await phone.header(strings.home.newWorktree);
  expect(phone.navigation.getCurrentRoute()?.name).toBe("NewWorktree");
  await fireEvent.changeText(screen.getByTestId("worktree-name"), "fix");
  await fireEvent.press(screen.getByTestId("create-worktree"));
  await act(async () => phone.navigation.goBack());
  expect(phone.navigation.getCurrentRoute()?.name).toBe("NewWorktree");
  pending.resolve(answer({}));
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
});

test("DeleteWorktreeSheet blocks back navigation while deleting and allows closing once done", async () => {
  const pending = deferred<Awaited<ReturnType<typeof deletion.deleteWorktree>>>();
  mockDeleteWorktree = jest.fn(() => pending.promise);
  const { phone } = await studioPhone({});
  await phone.choose("worktree:login", strings.worktrees.menu.remove);
  expect(phone.navigation.getCurrentRoute()?.name).toBe("DeleteWorktree");
  await fireEvent.press(screen.getByTestId("confirm-delete"));
  await act(async () => phone.navigation.goBack());
  expect(phone.navigation.getCurrentRoute()?.name).toBe("DeleteWorktree");
  pending.resolve({ kind: "confirm" });
  await phone.settled();
  await act(async () => phone.navigation.goBack());
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
});
