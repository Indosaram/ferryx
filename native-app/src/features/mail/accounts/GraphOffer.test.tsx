import { fireEvent, render, screen } from "@testing-library/react-native";
import type { ReactNode } from "react";

import { strings } from "../../../strings";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { GraphOffer } from "./GraphOffer";

const mockCall = jest.fn<Promise<{ switch_offered: boolean; imap: string; smtp: string }>, [string, string]>();
const mockSignIn = jest.fn<Promise<void>, [string, string]>();
const mockCancelSignIn = jest.fn<Promise<boolean>, []>();

jest.mock("../data", () => {
  const store = { source: { kind: "phone", call: (method: string, account: string) => mockCall(method, account) } };
  const phoneMail = { phone: { signIn: (provider: string, account: string) => mockSignIn(provider, account), cancelSignIn: () => mockCancelSignIn() } };
  return {
    mailError: (error: unknown) => ({ code: error instanceof Error ? error.message : "UNKNOWN", message: "" }),
    useMailStore: () => store,
    usePhoneMail: () => phoneMail,
  };
});

const Themed = ({ children }: { children: ReactNode }) => <ThemeProvider storage={createMemoryThemeStorage()}>{children}</ThemeProvider>;
const show = () => render(<GraphOffer account="acc-ms" />, { wrapper: Themed });

describe("GraphOffer", () => {
  beforeEach(() => {
    mockCall.mockReset();
    mockSignIn.mockReset();
    mockCancelSignIn.mockReset();
    mockCall.mockResolvedValue({ switch_offered: true, imap: "disabled", smtp: "enabled" });
  });

  it("returns to offered state when cancelSignIn resolves false", async () => {
    mockSignIn.mockReturnValue(new Promise<void>(() => {}));
    mockCancelSignIn.mockResolvedValue(false);

    const { unmount } = await show();

    await fireEvent.press(await screen.findByTestId("graph-accept"));
    expect(screen.queryByTestId("graph-accept")).toBeNull();

    await fireEvent.press(screen.getByText(strings.mail.cancel));

    expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
    expect(await screen.findByTestId("graph-accept")).toBeOnTheScreen();

    await unmount();
  });

  it("cancels an in-flight Graph sign-in on unmount", async () => {
    mockSignIn.mockReturnValue(new Promise<void>(() => {}));
    mockCancelSignIn.mockResolvedValue(true);

    const { unmount } = await show();

    await fireEvent.press(await screen.findByTestId("graph-accept"));
    expect(mockCancelSignIn).not.toHaveBeenCalled();

    await unmount();

    expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
  });
});
