import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { act, create, type ReactTestRenderer } from "react-test-renderer";

import type { MailAccountParams } from "./screens";
import { TourSheet } from "./TourSheet";

const mockSetPreference = jest.fn<Promise<void>, [string, boolean]>();

jest.mock("../../account/AccountProvider", () => ({
  useAccount: () => ({ data: { setPreference: mockSetPreference } }),
}));

describe("TourSheet", () => {
  beforeEach(() => {
    mockSetPreference.mockReset();
    mockSetPreference.mockResolvedValue();
  });

  it("marks mailTourDone on mount before the sheet is dismissed", () => {
    const props = {
      navigation: { goBack: jest.fn() },
      route: { key: "MailTour-1", name: "MailTour", params: undefined },
    } as unknown as NativeStackScreenProps<MailAccountParams, "MailTour">;

    let tree: ReactTestRenderer | undefined;
    act(() => {
      tree = create(<TourSheet {...props} />);
    });

    expect(mockSetPreference).toHaveBeenCalledWith("mailTourDone", true);

    act(() => {
      tree?.unmount();
    });
  });
});
