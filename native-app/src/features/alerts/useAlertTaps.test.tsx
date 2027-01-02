import { act, render } from "@testing-library/react-native";

import { useAlertTaps } from "./useAlertTaps";

let resolveTap: ((tap: { url: string; grant: string } | null) => void) | null = null;
const remove = jest.fn();

jest.mock("@react-navigation/native", () => ({
  StackActions: { popTo: (name: string) => ({ type: "POP_TO", payload: { name } }) },
  useNavigation: () => ({ navigate: jest.fn(), dispatch: jest.fn() }),
}));
jest.mock("../../../modules/ferryx-push", () => ({
  push: {
    takeTap: () =>
      new Promise<{ url: string; grant: string } | null>((resolve) => {
        resolveTap = resolve;
      }),
    addListener: () => ({ remove }),
  },
}));
jest.mock("../account/AccountProvider", () => ({
  useAccount: () => ({ data: { alertHosts: () => [], alerts: () => ({ grant: "" }) } }),
}));
jest.mock("../machines/MachinesProvider", () => ({
  useRosterState: () => ({ machines: [], read: "done" }),
}));

function Harness({ openMail }: { openMail: (url: string) => void }) {
  useAlertTaps(openMail);
  return null;
}

it("ignores a pending tap that resolves after unmount", async () => {
  const openMail = jest.fn();
  const { unmount } = await render(<Harness openMail={openMail} />);
  await unmount();
  await act(async () => {
    resolveTap?.({ url: "ferryx-mail-attention", grant: "" });
    await Promise.resolve();
  });
  expect(openMail).not.toHaveBeenCalled();
});
