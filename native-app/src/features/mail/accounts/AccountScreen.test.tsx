import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { act, create, type ReactTestRenderer } from "react-test-renderer";

import { Loading } from "../../../ui";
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

jest.mock("../data", () => ({
  mailError: () => ({ code: "UNKNOWN", message: "" }),
  useAccounts: () => ({ value: [{ id: "acc-1" }, { id: "acc-2" }] }),
  useMailStore: () => ({ source: { kind: "phone", call: mockCall } }),
}));

jest.mock("./GraphOffer", () => ({
  GraphOffer: () => null,
}));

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

    let tree: ReactTestRenderer | undefined;
    await act(async () => {
      tree = create(<AccountScreen {...makeProps("acc-1")} />);
      await Promise.resolve();
    });

    expect(tree!.root.findByProps({ testID: "mail-account" })).toBeTruthy();

    await act(async () => {
      tree!.update(<AccountScreen {...makeProps("acc-2")} />);
      await Promise.resolve();
    });

    expect(tree!.root.findAllByProps({ testID: "mail-account" })).toHaveLength(0);
    expect(tree!.root.findByType(Loading)).toBeTruthy();

    act(() => {
      tree?.unmount();
    });
  });
});
