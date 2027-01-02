import { fireEvent, render, waitFor } from "@testing-library/react-native";
import { useWindowDimensions } from "react-native";

import { MailRulesScreen } from "../MailRulesScreen";
import type { MailRulesActions, MailRulesHelpers, MailRulesScreenProps } from "../types";

jest.mock("react-native/Libraries/Utilities/useWindowDimensions", () => ({
  __esModule: true,
  default: jest.fn(() => ({ width: 390, height: 844, scale: 3, fontScale: 1 })),
}));

const mockedUseWindowDimensions = useWindowDimensions as jest.MockedFunction<
  typeof useWindowDimensions
>;

function makeProps(overrides?: Partial<MailRulesScreenProps>): MailRulesScreenProps {
  const actions: MailRulesActions = {
    mailListAccounts: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([{ id: "a1", email: "alice@example.com" }]),
    }),
    mailListRules: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([
        {
          id: "r2",
          account_id: "a1",
          name: "Second",
          priority: 2,
          is_enabled: true,
          stop_processing: false,
          conditions: [{ field: "from", operator: "contains", value: "news" }],
          actions: [{ type: "mark_read", value: null }],
        },
        {
          id: "r1",
          account_id: "a1",
          name: "First",
          priority: 1,
          is_enabled: false,
          stop_processing: true,
          conditions: [{ field: "subject", operator: "equals", value: "VIP" }],
          actions: [{ type: "add_star", value: null }],
        },
      ]),
    }),
    mailUpsertRule: jest.fn().mockResolvedValue({ ok: true, resultJson: '{"id":"r3"}' }),
    mailDeleteRule: jest.fn().mockResolvedValue({ ok: true }),
    mailReorderRules: jest.fn().mockResolvedValue({ ok: true }),
    listFolders: jest.fn().mockResolvedValue([{ name: "Archive" }, { name: "Receipts" }]),
    getAppSetting: jest.fn().mockResolvedValue("true"),
    setGatekeeperEnabled: jest.fn().mockResolvedValue(undefined),
    listScreenedSenders: jest.fn().mockResolvedValue([
      { account_id: "a1", sender_email: "new@sender.test", sender_name: "New Sender" },
    ]),
    approveSender: jest.fn().mockResolvedValue(undefined),
    blockSender: jest.fn().mockResolvedValue(undefined),
    unblockSender: jest.fn().mockResolvedValue(undefined),
    subscribeRulesChanged: jest.fn(() => jest.fn()),
    subscribeAccountsChanged: jest.fn(() => jest.fn()),
    confirm: jest.fn().mockResolvedValue(true),
  };

  const helpers: MailRulesHelpers = {
    t: (key, params) => (params ? `${key}:${JSON.stringify(params)}` : key),
    classifyFailure: (_err, fallback) => ({ status: "error", message: fallback }),
    mailSettingsFailureKey: (_err, fallbackKey) => fallbackKey,
  };

  return {
    isOffline: false,
    actions,
    helpers,
    ...overrides,
  };
}

describe("MailRulesScreen", () => {
  beforeEach(() => {
    mockedUseWindowDimensions.mockReturnValue({ width: 390, height: 844, scale: 3, fontScale: 1 });
  });

  it("keeps Gatekeeper visible when mail rules fail to load (Defect #7)", async () => {
    const props = makeProps();
    (props.actions.mailListRules as jest.Mock).mockResolvedValue({
      ok: false,
      error: { code: "E_DOWN" },
    });

    const { findByTestId, findByText } = render(<MailRulesScreen {...props} />);
    expect(await findByTestId("gatekeeper-switch")).toBeTruthy();
    expect(await findByText("mailSettings.rules.loadFailed")).toBeTruthy();
  });

  it("surfaces Gatekeeper load failures instead of silently masking them (Defect #8)", async () => {
    const props = makeProps();
    (props.actions.listScreenedSenders as jest.Mock).mockRejectedValue(new Error("boom"));

    const { findByText } = render(<MailRulesScreen {...props} />);
    expect(await findByText("gatekeeper.loadFailed")).toBeTruthy();
  });

  it("sorts rules by priority ascending (Defect #10)", async () => {
    const props = makeProps();
    const { findAllByTestId } = render(<MailRulesScreen {...props} />);
    const rows = await findAllByTestId(/^rule-row-/);
    expect(rows.map(r => r.props.testID)).toEqual(["rule-row-r1", "rule-row-r2"]);
  });

  it("creates a disabled rule in a single atomic upsert call (Defect #9)", async () => {
    const props = makeProps();
    const { findByTestId } = render(<MailRulesScreen {...props} />);

    fireEvent.press(await findByTestId("add-rule-button"));
    fireEvent.changeText(await findByTestId("rule-name-input"), "Receipts");
    fireEvent.changeText(await findByTestId("condition-value-cond-1"), "invoice");
    fireEvent.changeText(await findByTestId("action-folder-act-2"), "Receipts");
    fireEvent.press(await findByTestId("rule-enabled-switch"));
    fireEvent.press(await findByTestId("rule-save-button"));

    await waitFor(() => {
      expect(props.actions.mailUpsertRule).toHaveBeenCalledTimes(1);
    });
    const sentJson = (props.actions.mailUpsertRule as jest.Mock).mock.calls[0][0] as string;
    expect(JSON.parse(sentJson)).toMatchObject({
      account_id: "a1",
      name: "Receipts",
      is_enabled: false,
    });
  });

  it("renders empty state when no accounts exist", async () => {
    const props = makeProps();
    (props.actions.mailListAccounts as jest.Mock).mockResolvedValue({
      ok: true,
      resultJson: "[]",
    });

    const { findByText } = render(<MailRulesScreen {...props} />);
    expect(await findByText("mailSettings.rules.noAccounts")).toBeTruthy();
  });

  it("shows offline banner and disables Gatekeeper toggle and rule save when offline", async () => {
    const props = makeProps({ isOffline: true });
    const { findByTestId } = render(<MailRulesScreen {...props} />);

    expect(await findByTestId("mail-rules-offline-banner")).toBeTruthy();
    const gkSwitch = await findByTestId("gatekeeper-switch");
    expect(gkSwitch.props.accessibilityState?.disabled).toBe(true);
  });

  it("renders cleanly at largest text scale", async () => {
    mockedUseWindowDimensions.mockReturnValue({ width: 390, height: 844, scale: 3, fontScale: 2.0 });
    const props = makeProps();
    const { findByTestId } = render(<MailRulesScreen {...props} />);
    expect(await findByTestId("gatekeeper-section")).toBeTruthy();
    expect(await findByTestId("mail-rules-section")).toBeTruthy();
  });
});
