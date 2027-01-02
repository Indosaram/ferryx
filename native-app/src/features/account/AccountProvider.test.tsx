import { act, render } from "@testing-library/react-native";

import type { PhoneData } from "../../../modules/ferryx-migration";
import type { AccountSession } from "../../connection/types";
import { AccountProvider } from "./AccountProvider";
import type { AccountService } from "./service";

const mockSignIn = {
  resume: jest.fn(),
  cancel: jest.fn(),
  dispose: jest.fn(),
};

jest.mock("../../connection/ConnectionProvider", () => ({
  useEngine: () => ({ app: {} }),
}));

jest.mock("../alerts/AlertsProvider", () => ({ useAlerts: () => ({ leaveAccount: async () => undefined }) }));

jest.mock("./signIn", () => ({
  createSignIn: () => mockSignIn,
}));

beforeEach(() => {
  jest.clearAllMocks();
});

test("cancels pending sign-in when a session becomes active externally", async () => {
  const listeners = new Set<() => void>();
  let current: AccountSession | null = null;
  const data = {
    session: () => current,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  } as unknown as PhoneData;
  const notify = () => {
    for (const listener of listeners) listener();
  };

  const { unmount } = await render(
    <AccountProvider data={data} service={{} as unknown as AccountService}>
      {null}
    </AccountProvider>,
  );

  await act(async () => {
    current = { token: "session-1" } as unknown as AccountSession;
    notify();
  });
  expect(mockSignIn.cancel).toHaveBeenCalledTimes(1);

  // Unrelated store updates while already signed in do not cancel again.
  await act(async () => {
    notify();
  });
  expect(mockSignIn.cancel).toHaveBeenCalledTimes(1);

  // Signing out and signing in externally again cancels the new attempt.
  await act(async () => {
    current = null;
    notify();
    current = { token: "session-2" } as unknown as AccountSession;
    notify();
  });
  expect(mockSignIn.cancel).toHaveBeenCalledTimes(2);

  await unmount();
  expect(mockSignIn.dispose).toHaveBeenCalledTimes(1);
  await act(async () => {
    current = null;
    notify();
    current = { token: "session-3" } as unknown as AccountSession;
    notify();
  });
  expect(mockSignIn.cancel).toHaveBeenCalledTimes(2);
});
