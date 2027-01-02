import { fireEvent, render, screen } from "@testing-library/react-native";

import { strings } from "../../../strings";
import { SignInNeeded } from "./SignInNeeded";

const mockCancelSignIn = jest.fn<Promise<boolean>, []>();
const mockReconnectAccount = jest.fn<Promise<void>, [unknown, string]>();

jest.mock("../data", () => {
  const store = { source: { kind: "phone" } };
  return {
    mailError: (error: unknown) => ({ code: error instanceof Error ? error.message : "UNKNOWN", message: "" }),
    reconnectAccount: (source: unknown, account: string) => mockReconnectAccount(source, account),
    useAccounts: () => ({ value: [{ id: "acc-1", email: "user@example.com" }] }),
    useMailHealth: () => ({ signIn: new Map([["acc-1", { reason: "expired" }]]) }),
    useMailStore: () => store,
  };
});

jest.mock("../data/PhoneMailProvider", () => {
  const now = { phone: { cancelSignIn: () => mockCancelSignIn() } };
  return { usePhoneMailNow: () => now };
});

const again = strings.mail.auth.reconnect;

beforeEach(() => {
  mockCancelSignIn.mockReset();
  mockReconnectAccount.mockReset().mockReturnValue(new Promise<void>(() => {}));
});

test("a sign-in that waits can be cancelled, and is offered again when the engine no longer has it", async () => {
  mockCancelSignIn.mockResolvedValue(false);
  await render(<SignInNeeded />);
  await fireEvent.press(screen.getByText(again));
  expect(screen.queryByText(again)).toBeNull();
  await fireEvent.press(screen.getByText(strings.mail.cancel));
  expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
  expect(await screen.findByText(again)).toBeOnTheScreen();
});

test("leaving while a sign-in waits gives its place in the engine back", async () => {
  mockCancelSignIn.mockResolvedValue(true);
  const { unmount } = await render(<SignInNeeded />);
  await fireEvent.press(screen.getByText(again));
  expect(mockCancelSignIn).not.toHaveBeenCalled();
  await unmount();
  expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
});
