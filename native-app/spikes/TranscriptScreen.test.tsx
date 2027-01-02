import { act, create, type ReactTestRenderer } from "react-test-renderer";

import { TranscriptScreen } from "./TranscriptScreen";
import { type Row } from "./transcript";
import { LIMIT, newestAt, RETAINED, TICKS_PER_ROW } from "./transcriptWindow";

type ScrollEvent = {
  nativeEvent: {
    contentOffset: { y: number };
    contentSize: { height: number };
    layoutMeasurement: { height: number };
  };
};

type MockListProps = {
  data: Row[];
  onScroll?: (event: ScrollEvent) => void;
};

let mockListProps: MockListProps | undefined;

jest.mock("./launch", () => ({
  launchArgument: () => "",
}));

jest.mock("@legendapp/list/react-native", () => ({
  LegendList: (props: MockListProps) => {
    mockListProps = props;
    return null;
  },
}));

test("scrolling back to the end pages newer rows in and resumes streaming when onEndReached does not fire", () => {
  jest.useFakeTimers();
  let renderer: ReactTestRenderer | undefined;
  try {
    act(() => {
      renderer = create(<TranscriptScreen />);
    });

    const scrollTo = (y: number) =>
      act(() => {
        mockListProps!.onScroll!({
          nativeEvent: {
            contentOffset: { y },
            contentSize: { height: 200_000 },
            layoutMeasurement: { height: 800 },
          },
        });
      });

    scrollTo(0);
    act(() => {
      jest.advanceTimersByTime(110_000);
    });

    expect(mockListProps!.data).toHaveLength(LIMIT);
    expect(Number(mockListProps!.data.at(-1)!.id)).toBeLessThan(newestAt(2_200) - 1);

    scrollTo(199_200);

    expect(Number(mockListProps!.data.at(-1)!.id)).toBe(newestAt(2_200));
    expect(mockListProps!.data.length).toBeLessThanOrEqual(RETAINED);

    act(() => {
      jest.advanceTimersByTime(TICKS_PER_ROW * 50);
    });

    expect(Number(mockListProps!.data.at(-1)!.id)).toBe(newestAt(2_200 + TICKS_PER_ROW));
  } finally {
    if (renderer) {
      act(() => {
        renderer!.unmount();
      });
    }
    jest.useRealTimers();
  }
});
