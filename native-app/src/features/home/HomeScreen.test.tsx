import { act } from "@testing-library/react-native";
import { Alert } from "react-native";

import { strings } from "../../strings";
import { DRAFT, openPhone, refused, SIGNED_IN } from "../testing/phone";

let mockPlanLimitProps: { onSignOut: () => void } | null = null;
let mockViewOverride: { computer: string | null; setView: jest.Mock } | null = null;

jest.mock("../account/PlanLimitNotice", () => {
  const mockReact = jest.requireActual<typeof import("react")>("react");
  const actual = jest.requireActual<typeof import("../account/PlanLimitNotice")>("../account/PlanLimitNotice");
  return {
    ...actual,
    PlanLimitNotice: (props: Parameters<typeof actual.PlanLimitNotice>[0]) => {
      mockPlanLimitProps = props;
      return mockReact.createElement(actual.PlanLimitNotice, props);
    },
  };
});

jest.mock("./useHomeView", () => {
  const actual = jest.requireActual<typeof import("./useHomeView")>("./useHomeView");
  return {
    ...actual,
    useHomeView: () => {
      const [view, setView] = actual.useHomeView();
      if (!mockViewOverride) return [view, setView] as ReturnType<typeof actual.useHomeView>;
      return [{ ...view, computer: mockViewOverride.computer }, mockViewOverride.setView] as ReturnType<typeof actual.useHomeView>;
    },
  };
});

beforeEach(() => void jest.spyOn(Alert, "alert").mockImplementation(() => undefined));
afterEach(() => {
  mockPlanLimitProps = null;
  mockViewOverride = null;
  jest.restoreAllMocks();
});

test("plan-limit sign out on Home asks before signing out and reports storage failures", async () => {
  const limited = jest.fn(async () => Promise.reject(refused("REMOTE_SUSPENDED", 402, { plan: "free", status: "stopped", stoppedAt: 1_798_000_000 })));
  const phone = await openPhone({ stored: { ...SIGNED_IN, ...DRAFT }, service: { computers: limited } });
  expect(mockPlanLimitProps).not.toBeNull();
  await act(async () => mockPlanLimitProps?.onSignOut());
  expect(Alert.alert).toHaveBeenCalledWith(strings.account.signOutQuestion, strings.account.signOutDetail, expect.any(Array));
  expect(phone.data.session()).not.toBeNull();
  expect(phone.kept.get("ferryx.chatDraft.a")).toBe(DRAFT["ferryx.chatDraft.a"]);
  jest.spyOn(phone.data, "signOut").mockRejectedValueOnce(new Error("no space"));
  const buttons = jest.mocked(Alert.alert).mock.lastCall?.[2] ?? [];
  await act(async () => buttons.find(({ style }) => style === "destructive")?.onPress?.());
  await phone.settled();
  expect(jest.mocked(Alert.alert).mock.lastCall?.[0]).toBe(strings.account.signOutFailed);
});

test("a failed startup keeps the saved computer filter", async () => {
  const setView = jest.fn();
  mockViewOverride = { computer: "account:studio", setView };
  await openPhone({
    stored: SIGNED_IN,
    service: { computers: jest.fn(async () => Promise.reject(new TypeError("Network request failed"))) },
  });
  expect(setView).not.toHaveBeenCalled();
});
