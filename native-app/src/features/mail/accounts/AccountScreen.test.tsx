import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { render, screen } from "@testing-library/react-native";
import type { ReactNode } from "react";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { AccountScreen } from "./AccountScreen";
import type { MailAccountParams } from "./screens";

type MockAccount = {
  id: string;
  email: string;
  display_name: string;
  username: string;
  auth_type: string;
  protocol: string;
  imap_host: string;
  imap_port: number;
  imap_encryption: string;
  smtp_host: string;
  smtp_port: number;
  smtp_encryption: string;
};

const mockCall = jest.fn<Promise<MockAccount>, [string, string]>();

jest.mock("../data", () => {
  const accounts = { value: [{ id: "acc-1" }, { id: "acc-2" }] };
  const store = { source: { kind: "phone", call: (method: string, id: string) => mockCall(method, id) } };
  return {
    mailError: () => ({ code: "UNKNOWN", message: "" }),
    useAccounts: () => accounts,
    useMailStore: () => store,
  };
});

jest.mock("./GraphOffer", () => ({
  GraphOffer: () => null,
}));

const metrics = initialWindowMetrics ?? { frame: { x: 0, y: 0, width: 390, height: 844 }, insets: { top: 0, left: 0, right: 0, bottom: 0 } };
const Wrapper = ({ children }: { children: ReactNode }) => (
  <SafeAreaProvider initialMetrics={metrics}>
    <ThemeProvider storage={createMemoryThemeStorage()}>{children}</ThemeProvider>
  </SafeAreaProvider>
);

describe("AccountScreen", () => {
  beforeEach(() => {
    mockCall.mockReset();
  });

  it("hides the previous account form while loading a different account ID", async () => {
    const first: MockAccount = {
      id: "acc-1",
      email: "first@example.com",
      display_name: "First",
      username: "first@example.com",
      auth_type: "password",
      protocol: "imap",
      imap_host: "imap.example.com",
      imap_port: 993,
      imap_encryption: "Tls",
      smtp_host: "smtp.example.com",
      smtp_port: 465,
      smtp_encryption: "Tls",
    };
    mockCall.mockResolvedValueOnce(first).mockReturnValueOnce(new Promise<MockAccount>(() => {}));

    const makeProps = (account: string) =>
      ({
        navigation: { isFocused: () => true, goBack: jest.fn() },
        route: { key: `MailAccount-${account}`, name: "MailAccount", params: { account } },
      }) as unknown as NativeStackScreenProps<MailAccountParams, "MailAccount">;

    const { rerender, unmount } = await render(<AccountScreen {...makeProps("acc-1")} />, { wrapper: Wrapper });

    expect(await screen.findByTestId("mail-account")).toBeOnTheScreen();

    await rerender(<AccountScreen {...makeProps("acc-2")} />);

    expect(screen.queryByTestId("mail-account")).toBeNull();
    expect(screen.getByLabelText(strings.mail.preparing)).toBeOnTheScreen();

    await unmount();
  });
});
