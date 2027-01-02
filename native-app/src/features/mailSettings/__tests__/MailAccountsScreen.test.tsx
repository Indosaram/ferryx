import { fireEvent, render, waitFor } from "@testing-library/react-native";
import { Text, useWindowDimensions, View } from "react-native";

import { MailAccountsScreen } from "../MailAccountsScreen";
import type {
  AccountDisplayState,
  MailAccountsActions,
  MailAccountsExternalComponents,
  MailAccountsHelpers,
  MailAccountsScreenProps,
} from "../types";

jest.mock("react-native/Libraries/Utilities/useWindowDimensions", () => ({
  __esModule: true,
  default: jest.fn(() => ({ width: 390, height: 844, scale: 3, fontScale: 1 })),
}));

const mockedUseWindowDimensions = useWindowDimensions as jest.MockedFunction<
  typeof useWindowDimensions
>;

const BASE_DISPLAY: AccountDisplayState = {
  colors: { a1: "#2563EB" },
  aliases: { a1: "Work" },
  aiExcluded: [],
  order: ["a1"],
};

function makeProps(overrides?: Partial<MailAccountsScreenProps>): MailAccountsScreenProps {
  const trustReset = jest.fn();
  const actions: MailAccountsActions = {
    mailListAccounts: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([
        { id: "a1", email: "alice@example.com", display_name: "Alice", provider: "gmail", status: "ok" },
      ]),
    }),
    mailBeginOAuth: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify({ state: "st-1", auth_url: "https://accounts.example.com/auth" }),
    }),
    mailOAuthCancel: jest.fn().mockResolvedValue(undefined),
    mailOAuthStatus: jest.fn().mockResolvedValue({ completed: false }),
    mailProbeServerCertificate: jest.fn().mockResolvedValue({ ok: true, resultJson: "{}" }),
    mailTestConnection: jest.fn().mockResolvedValue({ ok: true, resultJson: "{}" }),
    mailAddAccount: jest.fn().mockResolvedValue({ ok: true }),
    mailDeleteAccount: jest.fn().mockResolvedValue({ ok: true }),
    mailReconnectAccount: jest.fn().mockResolvedValue({ ok: true }),
    loadAccountDisplay: jest.fn().mockResolvedValue(BASE_DISPLAY),
    setAccountColor: jest.fn().mockResolvedValue(undefined),
    setAccountAlias: jest.fn().mockResolvedValue(undefined),
    setAccountAiAccess: jest.fn().mockResolvedValue(undefined),
    setAccountOrder: jest.fn().mockResolvedValue(undefined),
    subscribeAccountsChanged: jest.fn(() => jest.fn()),
    openAuthUrl: jest.fn().mockResolvedValue(undefined),
    confirm: jest.fn().mockResolvedValue(true),
  };

  const helpers: MailAccountsHelpers = {
    t: (key, params) => (params ? `${key}:${JSON.stringify(params)}` : key),
    accountPalette: ["#2563EB", "#16A34A"],
    inkOn: () => "#FFFFFF",
    orderAccounts: ids => ids,
    classifyFailure: (_err, fallback) => ({ status: "error", message: fallback }),
    localizedOAuthError: () => null,
    mailSettingsFailureKey: (_err, fallbackKey) => fallbackKey,
    errorDetail: () => null,
    useMailServerTrust: () => ({
      blocked: false,
      pin: null,
      reset: trustReset,
      noteFailure: () => false,
    }),
  };

  const components: MailAccountsExternalComponents = {
    ExchangeSetup: ({ onBack }) => (
      <View testID="exchange-setup">
        <Text onPress={onBack}>Back</Text>
      </View>
    ),
    EditAccountModal: ({ accountId }) => <Text testID="edit-modal">{accountId}</Text>,
    IncomingProtocolFields: () => <View testID="protocol-fields" />,
    MailServerTrustPanel: () => <View testID="trust-panel" />,
  };

  return {
    isOffline: false,
    actions,
    helpers,
    components,
    ...overrides,
  };
}

describe("MailAccountsScreen", () => {
  beforeEach(() => {
    mockedUseWindowDimensions.mockReturnValue({ width: 390, height: 844, scale: 3, fontScale: 1 });
  });

  it("renders initial loading state before accounts resolve", () => {
    const props = makeProps();
    (props.actions.mailListAccounts as jest.Mock).mockReturnValue(new Promise(() => {}));
    const { getByLabelText } = render(<MailAccountsScreen {...props} />);
    expect(getByLabelText("mailSettings.accounts.loading")).toBeTruthy();
  });

  it("renders empty state when no accounts exist", async () => {
    const props = makeProps();
    (props.actions.mailListAccounts as jest.Mock).mockResolvedValue({
      ok: true,
      resultJson: "[]",
    });
    const { findByText } = render(<MailAccountsScreen {...props} />);
    expect(await findByText("mailSettings.accounts.empty")).toBeTruthy();
  });

  it("renders error state and retries on press", async () => {
    const props = makeProps();
    (props.actions.mailListAccounts as jest.Mock)
      .mockResolvedValueOnce({ ok: false, error: { code: "E_FAIL" } })
      .mockResolvedValueOnce({ ok: true, resultJson: "[]" });

    const { findByText } = render(<MailAccountsScreen {...props} />);
    const retry = await findByText("mailSettings.common.retry");
    fireEvent.press(retry);

    expect(await findByText("mailSettings.accounts.empty")).toBeTruthy();
  });

  it("shows offline banner and disables mutating actions when offline", async () => {
    const props = makeProps({ isOffline: true });
    const { findByTestId } = render(<MailAccountsScreen {...props} />);
    expect(await findByTestId("mail-accounts-offline-banner")).toBeTruthy();
    const removeBtn = await findByTestId("account-remove-a1");
    expect(removeBtn.props.accessibilityState?.disabled).toBe(true);
  });

  it("skips malformed account entries instead of failing the whole list (Defect #11)", async () => {
    const props = makeProps();
    (props.actions.mailListAccounts as jest.Mock).mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([
        { id: "a1", email: "valid@example.com", status: "connected" },
        { id: 123, email: null },
      ]),
    });

    const { findByTestId } = render(<MailAccountsScreen {...props} />);
    expect(await findByTestId("account-row-a1")).toBeTruthy();
  });

  it("escapes OAuth waiting view even when mailOAuthCancel rejects (Defect #3)", async () => {
    const props = makeProps();
    (props.actions.mailOAuthCancel as jest.Mock).mockRejectedValue(new Error("network"));

    const { findByTestId, queryByTestId } = render(<MailAccountsScreen {...props} />);
    fireEvent.press(await findByTestId("add-account-button"));
    fireEvent.press(await findByTestId("provider-gmail"));
    fireEvent.press(await findByTestId("oauth-cancel"));

    await waitFor(() => {
      expect(queryByTestId("mail-accounts-oauth")).toBeNull();
    });
  });

  it("clears email and host when navigating back from IMAP form (Defect #13)", async () => {
    const props = makeProps();
    const { findByTestId } = render(<MailAccountsScreen {...props} />);

    fireEvent.press(await findByTestId("add-account-button"));
    fireEvent.press(await findByTestId("provider-imap"));
    fireEvent.changeText(await findByTestId("imap-email-input"), "user@example.com");
    fireEvent.changeText(await findByTestId("imap-host-input"), "imap.example.com");
    fireEvent.press(await findByTestId("imap-back-button"));
    fireEvent.press(await findByTestId("provider-imap"));

    expect((await findByTestId("imap-email-input")).props.value).toBe("");
    expect((await findByTestId("imap-host-input")).props.value).toBe("");
  });

  it("commits alias on native submitEditing without IME keydown hack (Defect #1)", async () => {
    const props = makeProps();
    const { findByTestId } = render(<MailAccountsScreen {...props} />);

    const input = await findByTestId("account-alias-a1");
    fireEvent.changeText(input, "개인메일");
    fireEvent(input, "submitEditing");

    await waitFor(() => {
      expect(props.actions.setAccountAlias).toHaveBeenCalledWith("a1", "개인메일");
    });
  });

  it("stacks account action buttons vertically at largest text scale", async () => {
    mockedUseWindowDimensions.mockReturnValue({ width: 390, height: 844, scale: 3, fontScale: 2.0 });
    const props = makeProps();
    const { findByTestId } = render(<MailAccountsScreen {...props} />);
    const actionsRow = await findByTestId("account-actions-a1");
    expect(actionsRow.props.style).toEqual(expect.objectContaining({ flexDirection: "column" }));
  });
});
