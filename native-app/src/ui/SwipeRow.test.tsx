import { act, render } from "@testing-library/react-native";
import type { ReactNode } from "react";
import { View } from "react-native";
import type { SwipeableMethods } from "react-native-gesture-handler/ReanimatedSwipeable";

import { type SwipeAction, SwipeRow } from "./SwipeRow";

type MockSwipeableInstance = {
  close: jest.Mock<void, []>;
  reset: jest.Mock<void, []>;
  open: () => void;
};

const mockInstances: MockSwipeableInstance[] = [];

jest.mock("./theme/ThemeProvider", () => ({
  useTheme: () => ({ colors: { control: "#eee", screen: "#fff", danger: "#f00", text: "#000" } }),
}));

jest.mock("./haptics", () => ({
  haptic: jest.fn(),
}));

jest.mock("react-native-gesture-handler/ReanimatedSwipeable", async () => {
  const React = jest.requireActual<typeof import("react")>("react");
  type MockProps = { children?: ReactNode; onSwipeableWillOpen?: () => void };
  return {
    __esModule: true,
    default: React.forwardRef<SwipeableMethods, MockProps>(function MockSwipeable(props, ref) {
      const close = React.useMemo(() => jest.fn<void, []>(), []);
      const reset = React.useMemo(() => jest.fn<void, []>(), []);
      const openRef = React.useRef<(() => void) | undefined>(props.onSwipeableWillOpen);
      openRef.current = props.onSwipeableWillOpen;
      const entry = React.useMemo<MockSwipeableInstance>(() => ({ close, reset, open: () => openRef.current?.() }), [close, reset]);
      React.useEffect(() => {
        mockInstances.push(entry);
      }, [entry]);
      React.useImperativeHandle(ref, () => ({ close, openLeft: jest.fn(), openRight: jest.fn(), reset }), [close, reset]);
      return React.createElement(React.Fragment, null, props.children);
    }),
  };
});

const actions: readonly SwipeAction[] = [{ label: "Close", icon: "check", onPress: jest.fn() }];

beforeEach(() => {
  mockInstances.length = 0;
});

it("resets a recycled row when actions appear after initial mount", async () => {
  const { rerender } = await render(
    <SwipeRow id="a">
      <View />
    </SwipeRow>,
  );
  expect(mockInstances).toHaveLength(0);

  await rerender(
    <SwipeRow id="a" trailing={actions}>
      <View />
    </SwipeRow>,
  );
  expect(mockInstances).toHaveLength(1);
  const first = mockInstances[0];
  await act(async () => first.open());

  await rerender(
    <SwipeRow id="b" trailing={actions}>
      <View />
    </SwipeRow>,
  );
  expect(first.reset).toHaveBeenCalledTimes(1);
});

it("clears the open row reference when actions become empty for the same id", async () => {
  const { rerender } = await render(
    <SwipeRow id="a" trailing={actions}>
      <View />
    </SwipeRow>,
  );
  const first = mockInstances[0];
  await act(async () => first.open());

  await rerender(
    <SwipeRow id="a" trailing={[]}>
      <View />
    </SwipeRow>,
  );
  expect(first.reset).toHaveBeenCalledTimes(1);

  await render(
    <SwipeRow id="b" trailing={actions}>
      <View />
    </SwipeRow>,
  );
  const second = mockInstances[1];
  await act(async () => second.open());
  expect(first.close).not.toHaveBeenCalled();
});
