import { act, render } from "@testing-library/react-native";
import type { ComponentProps } from "react";

import { deferred, settle } from "../../connection/testing/fakes";
import { ApproveComputerSheet } from "./ApproveComputerSheet";

const mockApprove = jest.fn<Promise<void>, unknown[]>();
const mockDeny = jest.fn<Promise<void>, unknown[]>();
const mockRefused = jest.fn<boolean, unknown[]>(() => false);
const mockJoined = jest.fn<void, [string]>();

jest.mock("../../ui", () => {
  const React = require("react") as typeof import("react");
  const { Pressable, Text: RNText, View } = require("react-native") as typeof import("react-native");
  return {
    Button: ({ testID, label, disabled, onPress }: { testID?: string; label: string; disabled?: boolean; onPress?: () => void }) =>
      React.createElement(Pressable, { testID, disabled, onPress }, React.createElement(RNText, null, label)),
    ErrorNote: ({ message }: { message: string }) => React.createElement(RNText, null, message),
    Row: ({ title, value }: { title: string; value: string }) => React.createElement(RNText, null, `${title}:${value}`),
    RowGroup: ({ children }: { children?: React.ReactNode }) => React.createElement(View, null, children),
    Sheet: ({ children }: { children?: React.ReactNode }) => React.createElement(View, null, children),
    Text: ({ children }: { children?: React.ReactNode }) => React.createElement(RNText, null, children),
    haptic: jest.fn(),
    space: { s: 4, m: 8, l: 16 },
  };
});

jest.mock("../account/AccountProvider", () => ({
  useAccount: () => ({
    service: { approve: mockApprove, deny: mockDeny },
    session: () => ({ token: "tok", origin: "[https://example.test](https://example.test)" }),
    refused: mockRefused,
  }),
}));

jest.mock("./MachinesProvider", () => ({
  useRoster: () => ({ joined: mockJoined }),
}));

type Props = ComponentProps<typeof ApproveComputerSheet>;

function makeProps(): { navigation: Props["navigation"]; route: Props["route"]; popTo: jest.Mock } {
  const popTo = jest.fn();
  const navigation = {
    isFocused: () => true,
    getState: () => ({ routes: [{ name: "Machines" }] }),
    popTo,
    popToTop: jest.fn(),
    goBack: jest.fn(),
  } as unknown as Props["navigation"];
  const route = {
    key: "ApproveComputer-1",
    name: "ApproveComputer",
    params: { code: "ABCD-1234", request: { name: "studio" } },
  } as unknown as Props["route"];
  return { navigation, route, popTo };
}

beforeEach(() => {
  mockApprove.mockReset();
  mockDeny.mockReset();
  mockRefused.mockReset().mockReturnValue(false);
  mockJoined.mockReset();
});

test("rapid taps on Approve and Deny before re-render only send one request", async () => {
  const pending = deferred<void>();
  mockApprove.mockReturnValue(pending.promise);
  mockDeny.mockResolvedValue(undefined);
  const { navigation, route, popTo } = makeProps();
  const { getByTestId } = render(<ApproveComputerSheet navigation={navigation} route={route} />);
  const onApprove = getByTestId("approve").props.onPress as () => void;
  const onDeny = getByTestId("deny").props.onPress as () => void;

  await act(async () => {
    onApprove();
    onDeny();
  });

  expect(mockApprove).toHaveBeenCalledTimes(1);
  expect(mockDeny).not.toHaveBeenCalled();

  await act(async () => {
    pending.resolve(undefined);
    await settle();
  });
  expect(mockJoined).toHaveBeenCalledWith("studio");
  expect(popTo).toHaveBeenCalledWith("Machines");
});
