import { act, create, type ReactTestRenderer } from "react-test-renderer";

import { strings } from "../../../strings";
import { GraphOffer } from "./GraphOffer";

const mockCall = jest.fn<Promise<{ switch_offered: boolean; imap: string; smtp: string }>, [string, string]>();
const mockSignIn = jest.fn<Promise<void>, [string, string]>();
const mockCancelSignIn = jest.fn<Promise<boolean>, []>();

jest.mock("../data", () => ({
  mailError: (error: unknown) => ({ code: error instanceof Error ? error.message : "UNKNOWN", message: "" }),
  useMailStore: () => ({ source: { kind: "phone", call: mockCall } }),
  usePhoneMail: () => ({ phone: { signIn: mockSignIn, cancelSignIn: mockCancelSignIn } }),
}));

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

    let tree: ReactTestRenderer | undefined;
    await act(async () => {
      tree = create(<GraphOffer account="acc-ms" />);
      await Promise.resolve();
    });

    const accept = tree!.root.findByProps({ testID: "graph-accept" });
    await act(async () => {
      (accept.props.onPress as () => void)();
      await Promise.resolve();
    });

    const cancel = tree!.root.findByProps({ label: strings.mail.cancel });
    await act(async () => {
      (cancel.props.onPress as () => void)();
      await Promise.resolve();
    });

    expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
    expect(tree!.root.findByProps({ testID: "graph-accept" })).toBeTruthy();

    act(() => {
      tree?.unmount();
    });
  });

  it("cancels an in-flight Graph sign-in on unmount", async () => {
    mockSignIn.mockReturnValue(new Promise<void>(() => {}));
    mockCancelSignIn.mockResolvedValue(true);

    let tree: ReactTestRenderer | undefined;
    await act(async () => {
      tree = create(<GraphOffer account="acc-ms" />);
      await Promise.resolve();
    });

    const accept = tree!.root.findByProps({ testID: "graph-accept" });
    await act(async () => {
      (accept.props.onPress as () => void)();
      await Promise.resolve();
    });

    act(() => {
      tree?.unmount();
    });

    expect(mockCancelSignIn).toHaveBeenCalledTimes(1);
  });
});
