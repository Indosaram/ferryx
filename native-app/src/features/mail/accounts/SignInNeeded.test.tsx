import { act, create, type ReactTestRenderer } from "react-test-renderer";

import { strings } from "../../../strings";
import { Button, ErrorNote } from "../../../ui";
import { SignInNeeded } from "./SignInNeeded";

const mockCancelSignIn = jest.fn<Promise<boolean>, []>();
const mockReconnectAccount = jest.fn<Promise<void>, [unknown, string]>();

jest.mock("../data", () => ({
  mailError: (error: unknown) => ({ code: error instanceof Error ? error.message : "UNKNOWN", message: "" }),
  reconnectAccount: (source: unknown, account: string) => mockReconnectAccount(source, account),
  useAccounts: () => ({ value: [{ id: "acc-1", email: "user@example.com" }] }),
  useMailHealth: () => ({ signIn: new Map([["acc-1", { reason: "expired" }]]) }),
  useMailStore: () => ({ source: { kind: "phone" } }),
}));

jest.mock("../data/PhoneMailProvider", () => ({
  usePhoneMailNow: () => ({ phone: { cancelSignIn: mockCancelSignIn } }),
}));

describe("SignInNeeded", () => {
  beforeEach(() => {
    mockCancelSignIn.mockReset();
    mockReconnectAccount.mockReset();
  });

  it("offers a cancel button during phone reconnect and resets when cancelSignIn resolves false", async () => {
    mockReconnectAccount.mockReturnValue(new Promise<void>(() => {}));
    mockCancelSignIn.mockResolvedValue(false);

    let tree: ReactTestRenderer | undefined;
    act(() => {
      tree = create(<SignInNeeded />);
    });

    const note = tree!.root.findByType(ErrorNote);
    await act(async () => {
      (note.props.action as { onPress: () => void }).onPress();
      await Promise.resolve();
    });

    const cancelButton = tree!.root.findByProps({ label: strings.mail.cancel });
    expect(cancelButton.type).toBe(Button);

    await act(async () => {
      (cancelButton.props.onPress as () => void)();
      await Promise.resolve();
    });

    expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
    expect(tree!.root.findByType(ErrorNote)).toBeTruthy();

    act(() => {
      tree?.unmount();
    });
  });

  it("cancels an in-flight phone reconnect on unmount", async () => {
    mockReconnectAccount.mockReturnValue(new Promise<void>(() => {}));
    mockCancelSignIn.mockResolvedValue(true);

    let tree: ReactTestRenderer | undefined;
    act(() => {
      tree = create(<SignInNeeded />);
    });

    const note = tree!.root.findByType(ErrorNote);
    await act(async () => {
      (note.props.action as { onPress: () => void }).onPress();
      await Promise.resolve();
    });

    act(() => {
      tree?.unmount();
    });

    expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
  });
});
