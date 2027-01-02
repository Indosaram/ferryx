import { act, render } from "@testing-library/react-native";

const mockNavigate = jest.fn();
const mockBlurListeners = new Set<() => void>();
const mockNavigation = {
  navigate: mockNavigate,
  addListener: (event: string, listener: () => void) => {
    if (event === "blur") mockBlurListeners.add(listener);
    return () => {
      if (event === "blur") mockBlurListeners.delete(listener);
    };
  },
};

type Target = NonNullable<Parameters<import("./useWorktreeActions").WorktreeActions["show"]>[0]>;
const mockOpen = jest.fn<Promise<Target | null>, [unknown]>();
const mockStart = jest.fn<Promise<Target | null>, [unknown, string | null]>();
const mockChosenTarget = { sessionId: "chosen" } as unknown as Target;

jest.mock("@react-navigation/native", () => ({
  useNavigation: () => mockNavigation,
}));

jest.mock("expo-clipboard", () => ({
  setStringAsync: jest.fn(),
}));

jest.mock("../../ui", () => ({
  haptic: jest.fn(),
  useWide: () => false,
}));

jest.mock("../account/AccountProvider", () => ({
  useAccount: () => ({ data: { preference: () => null } }),
}));

jest.mock("./WorktreesProvider", () => ({
  useWorktrees: () => ({
    fleet: { computer: () => null, lanes: { act: jest.fn() } },
    messages: { say: jest.fn() },
    opener: { open: mockOpen, start: mockStart },
  }),
}));

jest.mock("./target", () => ({
  targetOf: () => mockChosenTarget,
}));

import { useWorktreeActions, type WorktreeActions } from "./useWorktreeActions";

type OpenPlace = Parameters<WorktreeActions["open"]>[0];
type OpenEntry = Parameters<WorktreeActions["openSession"]>[1];

function mountActions() {
  let latest: WorktreeActions | null = null;
  function Harness() {
    latest = useWorktreeActions();
    return null;
  }
  const view = render(<Harness />);
  return {
    actions: () => {
      if (!latest) throw new Error("actions not mounted");
      return latest;
    },
    unmount: view.unmount,
  };
}

beforeEach(() => {
  mockNavigate.mockClear();
  mockOpen.mockReset();
  mockStart.mockReset();
  mockBlurListeners.clear();
});

it("ignores a late open resolution after another session was opened", async () => {
  let resolveLate: (value: Target | null) => void = () => undefined;
  mockOpen.mockReturnValueOnce(new Promise<Target | null>((resolve) => {
    resolveLate = resolve;
  }));

  const place = {} as unknown as OpenPlace;
  const entry = {} as unknown as OpenEntry;
  const lateTarget = { sessionId: "late" } as unknown as Target;
  const { actions, unmount } = mountActions();

  const pending = actions().open(place);
  actions().openSession(place, entry, "Chosen");

  await act(async () => {
    resolveLate(lateTarget);
    await pending;
  });

  expect(mockNavigate).toHaveBeenCalledTimes(1);
  expect(mockNavigate).toHaveBeenCalledWith("Session", mockChosenTarget);
  unmount();
});

it("ignores a late start resolution after the screen blurs", async () => {
  let resolveLate: (value: Target | null) => void = () => undefined;
  mockStart.mockReturnValueOnce(new Promise<Target | null>((resolve) => {
    resolveLate = resolve;
  }));

  const place = {} as unknown as OpenPlace;
  const lateTarget = { sessionId: "late" } as unknown as Target;
  const { actions, unmount } = mountActions();

  const pending = actions().start(place, "omo");
  for (const listener of [...mockBlurListeners]) listener();

  await act(async () => {
    resolveLate(lateTarget);
    await pending;
  });

  expect(mockNavigate).not.toHaveBeenCalled();
  unmount();
});
