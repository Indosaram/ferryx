import { act, render } from "@testing-library/react-native";
import { View } from "react-native";

import { type SwipeAction, SwipeRow } from "./SwipeRow";
import { instances } from "./testing/swipeable";

jest.mock("./theme/ThemeProvider", () => ({
  useTheme: () => ({ colors: { control: "#eee", screen: "#fff", danger: "#f00", text: "#000" } }),
}));

jest.mock("./haptics", () => ({
  haptic: jest.fn(),
}));

jest.mock("react-native-gesture-handler/ReanimatedSwipeable", () => require("./testing/swipeable"));

const actions: readonly SwipeAction[] = [{ label: "Close", icon: "check", onPress: jest.fn() }];

beforeEach(() => {
  instances.length = 0;
});

it("resets a recycled row when actions appear after initial mount", async () => {
  const { rerender } = await render(
    <SwipeRow id="a">
      <View />
    </SwipeRow>,
  );
  expect(instances).toHaveLength(0);

  await rerender(
    <SwipeRow id="a" trailing={actions}>
      <View />
    </SwipeRow>,
  );
  expect(instances).toHaveLength(1);
  const first = instances[0]!;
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
  const first = instances[0]!;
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
  const second = instances[1]!;
  await act(async () => second.open());
  expect(first.close).not.toHaveBeenCalled();
});
