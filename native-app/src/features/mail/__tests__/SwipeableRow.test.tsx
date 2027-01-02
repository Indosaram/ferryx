import { fireEvent, render } from "@testing-library/react-native";
import { Pressable, Text } from "react-native";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { SwipeableRow } from "../SwipeableRow";

describe("SwipeableRow", () => {
  it("attaches accessibilityActions directly to the focusable child element", async () => {
    const storage = createMemoryThemeStorage();
    const onSwipeLeft = jest.fn();
    const onSwipeRight = jest.fn();

    const { getByTestId } = await render(
      <ThemeProvider storage={storage}>
        <SwipeableRow
          testID="swipe-wrapper"
          onSwipeLeft={onSwipeLeft}
          onSwipeRight={onSwipeRight}
          leftLabel="Archive"
          rightLabel="Mark read"
        >
          <Pressable testID="focusable-row" accessibilityRole="button">
            <Text>Email subject</Text>
          </Pressable>
        </SwipeableRow>
      </ThemeProvider>,
    );

    const wrapper = getByTestId("swipe-wrapper");
    const row = getByTestId("focusable-row");

    expect(wrapper.props.accessibilityActions).toBeUndefined();
    expect(row.props.accessibilityActions).toEqual([
      { name: "swipeLeft", label: "Archive" },
      { name: "swipeRight", label: "Mark read" },
    ]);

    await fireEvent(row, "accessibilityAction", { nativeEvent: { actionName: "swipeLeft" } });
    await fireEvent(row, "accessibilityAction", { nativeEvent: { actionName: "swipeRight" } });
    expect(onSwipeLeft).toHaveBeenCalledTimes(1);
    expect(onSwipeRight).toHaveBeenCalledTimes(1);
  });
});
